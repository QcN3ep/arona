# 任务、线程、调度与受限模式

Arona 将资源所有权与执行单元分离。**任务（Task）** 拥有地址空间、能力句柄表和用户线程链表；**线程（Thread）** 则是可调度的执行单元，拥有独立的内核栈与寄存器上下文。在这两个原语之上，**受限模式（Restricted Mode）** 允许监管任务直接在当前线程上运行访客任务的地址空间与寄存器状态，并可通过 S 态快速过滤器在内核中直接处理高频访客系统调用。

## 任务与资源所有权

`Task`（`kernel/src/task/mod.rs`）是指向资源容器的引用计数句柄（`HeapArc<TaskRecord>`）。每个 `TaskRecord` 持有唯一 `id`、原子 `space_root` 物理地址、`live` 标志、可选的受限模式快速过滤绑定（`fast_page` 与 64 个 `fast_windows` 槽位）、`TaskData` 锁（`state`、`exit_waiters`、`observers`）以及包含以下字段的 `TaskResources`：

- `space: HeapArc<AddressSpace>` — 任务的虚拟地址空间（参见 [内存管理](memory.md)）。
- `handles: HandleTable` — 任务的能力句柄表。
- `threads: Option<Thread>` — 属于该任务的用户线程侵入式单链表。
- `creator: Option<Creator>` — 任务处于 `Created` 状态时记录创建者线程或父任务。

```mermaid
stateDiagram-v2
    [*] --> Created: "Task::new / create_child"
    Created --> Active: "首个线程启动"
    Created --> Dying: "Task::terminate / 父任务终止"
    Active --> Dying: "Task::terminate / 最后一个线程退出"
    Dying --> Dead: "所有线程停止且资源回收完成"
```

### 生命周期与级联终止

任务创建时处于 `TaskState::Created`，当其首个线程启动时进入 `TaskState::Active`（并释放 `creator` 引用），当被显式终止或 `Active` 状态下最后一个线程退出时进入 `TaskState::Dying(status)`。

`TaskRegistry` 按祖先优先顺序链接所有存活任务：子任务紧跟在父任务之后插入。调用 `Task::terminate(status)` 时，内核单遍扫描 `TaskRegistry`，将目标任务以及所有父任务已处于 `Dying` 的后代任务标记为 `Dying(status)`（`live = false`），并对它们的所有线程调用 `scheduler::terminate`。当某个 `Dying` 任务的所有线程都已退出（`resources.threads.is_none()`）时，`reclaim_finished()` 将其从 `TaskRegistry` 摘除，调用 `crate::io::release_space(&resources.space)` 撤销该地址空间中的设备 MMIO 映射；若该地址空间当前正在 CPU 上激活，则切换回当前任务或内核地址空间；随后将 `space_root` 置为 `INACTIVE_SPACE_ROOT`、释放 `TaskResources`（关闭所有剩余句柄），并调用 `thread::finish_task_exit` 转入 `TaskState::Dead(status)` 并唤醒所有等待者及 `WAIT_MANY` / `Port` 观察者。

## 句柄表与事务性能力传递

`HandleTable`（`kernel/src/task/handle.rs`）将 64 位 `Handle` 映射到 `(Object, Rights)` 对。每个槽位记录 32 位 `generation` 与 `SlotState`（`Vacant`、`Reserved`、`Occupied(HandleEntry)`、`Retired`）。`Handle` 将 `(generation << 32) | index` 打包编码，槽位索引从 1 开始（`Handle::CURRENT_THREAD = 0` 保留给当前调用线程）。释放槽位会递增其 `generation`；若达到 `u32::MAX`，槽位将永久转为 `Retired`，避免旧句柄发生别名冲突。

`kernel/src/task/object.rs` 中的 `Object` 与 `ObjectReference` 枚举由 `abi::objects!` 宏统一生成，覆盖全部 17 种 `ObjectType`：

- `Memory`（`HeapArc<FrameAllocation>`）通过 `retain_handle` 与 `release_handle` 独立统计开放句柄引用，与映射/DMA 引用分离。
- `Reply` 与 `Call` 不可复制（`try_clone` 返回 `Denied`；`Reply` 不可通过 `transfer_out` 或 `prepare_transfer` 移出）。
- `Device` 克隆时递增原子授权计数，在最后一个 `Device` 句柄销毁时撤销底层硬件授权。

### 原子预留与回滚

句柄创建和能力传递绝不会留下半发布状态：

- **`ReservedHandles`**：在构造对象（`Task::create_handles`）或从通道出队消息（`receive_deliver`）之前，内核先在目标句柄表中预留所需槽位（`SlotState::Reserved`）。若对象构造、内存拷贝或校验失败，丢弃 `ReservedHandles` 会自动释放预留槽位，`PendingObjects` 也会终止尚未发布的 `Task` 或 `Thread`。
- **`PreparedTransfer`**：跨任务安装句柄（`Task::install_handle`，仅允许目标任务处于 `TaskState::Created` 时调用）会按 `TaskRecord::id` 升序锁定两个 `TaskRecord::resources`，并按指针地址升序锁定两个 `HandleTable`。它校验 `Rights::TRANSFER` 与权限衰减、检查重复源句柄、预留目标槽位，并在 `commit()` 时一次性发布，或在 `Drop` 时回滚释放预留槽位。

## 线程、陷阱与生命周期

`Thread`（`kernel/src/thread/mod.rs`）封装 `HeapArc<ThreadInner>`，分为 `ThreadKind::Kernel { entry, argument }` 与 `ThreadKind::User(Task)` 两类。每个线程拥有 64 KiB 的 `KernelStack` 和架构相关的 `Context`，生命周期状态为 `ThreadState`：`Created` -> `Ready` <-> `Running` <-> `Blocked` -> `Dying(usize)` -> `Dead(usize)`。

### 陷阱分发

与硬件无关的纯陷阱类型定义在 `kernel/src/hardware/trap.rs`：

- `Trap { origin: TrapOrigin, pc: usize, event: TrapEvent }`
- `TrapOutcome`：`Resume`、`Return { status: usize, values: [usize; 2] }`（仅用于 `Syscall`，由架构层写入返回值寄存器并跳转到 `successor`）以及 `Stop`。

`kernel/src/trap.rs::dispatch` 是精简的分发入口：
1. 若 `trap.origin == TrapOrigin::User`，转交 `thread::handle_trap(trap)`。
2. 对于内核态陷阱，`TimerInterrupt` 调用 `scheduler::timer_interrupt()`，`ExternalInterrupt` 调用 `crate::io::dispatch_interrupt()`，其余内核陷阱记录错误并返回 `TrapOutcome::Stop`。

在 `kernel/src/thread/user.rs::handle_trap` 中，用户态陷阱按固定顺序处理：
1. 若当前线程已处于 `ThreadState::Dying(status)`，清理受限模式状态并调用 `scheduler::exit(status)`。
2. 若当前线程正处于受限模式，转交 `handle_restricted`。
3. 否则将 `TrapEvent::Syscall` 分发给 `crate::syscall::dispatch`，将 `TimerInterrupt` 与 `ExternalInterrupt` 分别交给调度器和设备中断分发器；未处理的用户异常记录警告并以 `FAULT_STATUS`（`usize::MAX`）退出线程。
4. 返回用户态前，调用 `scheduler::preempt_if_requested()`、重新检查 `ThreadState::Dying` 并检查 `should_exit_restricted()`。

### 终止与快照

`Thread::terminate(status)` 拒绝内核线程与自终止（返回 `InvalidState`；线程对自身调用 `thread::TERMINATE` 会通过 `scheduler::terminate` 标记为 `Dying` 并在陷阱返回时退出）。若对其他线程调用 `thread::TERMINATE` 时传入非零 `snapshot_address`，调用者必须持有 `READ | WAIT`（`abi::thread::TERMINATE_SNAPSHOT_RIGHTS`）。内核会钉住输出缓冲区、终止目标线程、等待其完成资源清理（`target.wait()`），然后写入 24 字节的 `abi::thread::Snapshot { lifecycle, status, cpu_ns }`。

## 调度器与侵入式队列

Arona 调度器（`kernel/src/thread/scheduler/mod.rs`）是单处理器调度器，以引导栈上的 `DISPATCHER` 上下文作为调度锚点。`ReadyQueue`（`kernel/src/thread/ready.rs`）和 `DeadlineQueue`（`kernel/src/thread/deadline.rs`）共用 `kernel/src/thread/tree.rs` 中的侵入式左倾红黑树（`Tree<O: TreeOps>`）。由于树节点（`children: [Option<Thread>; 2]`、`red: bool`）直接内嵌在 `ThreadData` 中，入队、出队以及取消定时器或就绪线程均无需堆分配。

### 调度策略

`abi::thread::Scheduling` 支持三种调度策略：

| 策略 | `priority` | 排序与时间片规则 |
|---|---|---|
| `Fifo` | `1..=255` | 静态优先级；持续运行直到阻塞、让出或被更高优先级抢占 |
| `RoundRobin` | `1..=255` | 静态优先级；时间片 `ROUND_ROBIN_QUANTUM_NS` = 10 ms |
| `Fair` | `0` | CFS 调度，按 `(255, vruntime, sequence)` 排序；默认权重 `weight = 1024` |

`ReadyQueue` 使用键 `(255 - priority, vruntime_if_fair, sequence)` 排序，因此任何实时线程（`priority > 0`）都严格优先于 `Fair` 线程。CFS 记账（`kernel/src/thread/scheduler/fair.rs`）采用 `LATENCY_NS = 6 ms`、`MIN_GRANULARITY_NS = 750 µs` 和 `WAKEUP_GRANULARITY_NS = 1 ms`，唤醒线程的 `vruntime` 下限钳位至 `min_vruntime - LATENCY_NS / 2`。

### 抢占、定时器编程与直接切换

为避免每次系统调用返回都获取调度器锁，`scheduler::sync_exit_check()` 在存在抢占请求或定时器截止时间时更新原子标志 `EXIT_CHECK_NEEDED`。`arm_timer_at` 将硬件定时器设为以下五者中的最早时刻：
- `deadlines.next_deadline()`（线程睡眠/等待超时），
- `ipc::next_timer_deadline()`（已布防的 `Timer` 对象），
- `preemption_deadline`，
- `quantum_deadline`（CFS 或轮转时间片到期），
- `current.restricted_deadline()`（受限模式 `ENTER` 截止时间）。

阻塞与唤醒基于 `kernel/src/thread/wait.rs` 中的 `Wait` / `Waker` / `Handoff`。`prepare_wait()` 递增线程 `generation` 并安装 `WaitState`，消除释放对象锁与调用 `block()` 之间的唤醒丢失竞态。当线程挂起且存在可运行线程（包括通过 IPC 发送/回复直接移交的 `Handoff` 目标）时，`execute_switch` 激活目标地址空间（若附着于访客则使用 `active_space_task`）并执行直接上下文切换（`ContextTarget::switch_from_current()`）。`scheduler::runnable_integral()` 采样可运行线程数的时间积分并写入 `abi::system::RunnableIntegral` 供 `SystemInfo` 查询。

## 受限模式与 S 态快速过滤器

受限模式（`kernel/src/restricted/mod.rs`）允许监管任务（如 Linux 兼容层）在当前线程上直接执行访客任务，而无需为每次访客陷阱都进行 IPC 往返。

### 地址空间划分与上下文

用于受限模式的访客任务，其地址空间上界必须不超过 `RESTRICTED_END`（`0x30_0000_0000`），该约束由 `Task::create_restricted` 强制检查。监管窗口位于 `SUPERVISOR_BASE..SUPERVISOR_END`（`0x30_0000_0000..0x30_8000_0000`）。

`Restricted` 对象保存访客 `Task` 引用、访客寄存器 `Context`、`active` 标志及 `last_successor`。在监管线程侧，`ThreadData` 维护：
- `restricted_backup: Option<Context>` — 进入受限模式时保存的监管者寄存器上下文。
- `attached_guest: Option<Task>` — 退出受限模式后仍保持附着的访客地址空间，避免连续 `ENTER` 时重复切换页表根。
- `active_restricted: Option<ActiveRestricted>` — 当前活跃会话状态（输出缓冲区地址、监管者页表槽位、截止时间、唤醒端口标志）。
- `wake_port: Option<(PortReference, HeapArc<AtomicBool>)>` — 缓存的 `Observer::RestrictedWake` 注册，非空 `Port` 将触发立即退出。

```mermaid
sequenceDiagram
    participant Sup as 监管线程
    participant K as 内核（受限模式）
    participant Guest as 访客执行

    Sup->>K: Restricted::ENTER(flags, arg1, out, deadline, wake_port)
    K->>K: 保存监管者上下文至 restricted_backup
    K->>Guest: 切换至访客空间并 swap_restricted_enter
    Guest-->>K: 陷阱（系统调用 / 页错误 / 异常）
    alt 命中快速过滤规则（系统调用 + fast_page）
        K->>Guest: 执行规则、写入返回值寄存器并恢复访客
    else 转发陷阱或超时/唤醒端口就绪
        K->>K: 将监管者窗口槽位挂载到访客空间
        K->>Sup: 写入 RestrictedState 并 swap_restricted_exit
    end
```

`Restricted::ENTER` 支持三种进入模式：
- `ENTER_FULL (0)`：可选地从 `arg1` 加载 `General` 寄存器组后进入。
- `ENTER_REPLY (1)`：将 `arg1` 作为系统调用返回值写入 `last_successor` 处并恢复执行。
- `ENTER_RESUME (2)`：不修改寄存器直接恢复访客执行。

退出时，`values[0]` 将退出原因（`EXIT_TRAP = 0` 或 `EXIT_INTERRUPTED = 1`）与 `EXIT_ATTACHED (1 << 8)`（若监管窗口已挂载到访客空间）按位或打包返回；`values[1]` 在陷阱退出时返回 `RestrictedState::SIZE`（56 字节 `TrapInfo` + 264 字节 `General`），在中断退出时返回 `0`。监管者可通过 `Task::DETACH_RESTRICTED` 卸载借用的访客空间并恢复自身地址空间。

### S 态快速过滤器

为避免高频简单系统调用反复退出到监管者，持有 `Rights::MANAGE_RESTRICTED` 的监管者可以绑定：
1. **快速过滤页**（`Task::BIND_FAST_PAGE`）：绑定单个 4 KiB `Memory` 页帧（通过 `FrameAccessReference` 访问）。页头包含 `enabled`、`count`（最多 `FAST_MAX_RULES = 32` 条规则）、`cursor` 和 `file_size`，其后紧跟最多 32 条 6 字长的规则以及位于 `FAST_PAYLOAD_OFFSET`（2048）处的负载区。
2. **快速过滤数据窗口**（`Task::BIND_FAST_WINDOW`）：绑定最多 `FAST_MAX_WINDOWS = 64` 个 `FastWindow` 槽位，每个槽位指向经过能力权限校验的 `Memory` 分配、页偏移、字节长度、基址偏移、可写标志及 `tag`（如文件描述符）。

当访客系统调用进入 `handle_restricted` 时，`try_fast_filter`（`kernel/src/restricted/filter.rs`）扫描启用中的规则，匹配系统调用号及可选条件标志（`FAST_FLAG_MATCH_ARG0`、`FAST_FLAG_EMPTY_CSTR_ARG1`、`FAST_FLAG_MATCH_ARG3`），并在 S 态直接执行以下六种动作之一：

| 动作 | 行为 |
|---|---|
| `FAST_RULE_RETURN_CONST` | 直接返回常量 `param1` |
| `FAST_RULE_WRITE_SINK` | 校验访客可读缓冲区 `(arg1, arg2)` 并返回 `arg2` |
| `FAST_RULE_ZERO_SOURCE` | 将访客缓冲区 `(arg1, arg2)` 清零（上限 `PAGE_SIZE`）并返回 `arg2` |
| `FAST_RULE_COPY_OUT` | 从快速页负载区拷贝最多 512 字节到访客 `arguments[dst_arg]` |
| `FAST_RULE_CURSOR_SEEK` | 按 `SEEK_SET` (0) 或 `SEEK_CUR` (1) 更新 `FAST_HEADER_CURSOR` |
| `FAST_RULE_WINDOW_IO` | 在匹配的 `FastWindow` 与访客内存间拷贝数据，除非设置 `FAST_IO_EXPLICIT_OFFSET` 否则推进游标 |

若任意校验失败或无规则匹配，内核则回退至标准路径并以 `EXIT_TRAP` 退出到监管者。
