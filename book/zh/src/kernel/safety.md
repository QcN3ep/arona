# 安全边界与不变量

在框内核架构中，内存安全与特权隔离取决于两部分：**`unsafe` 允许出现的边界**，以及安全内核代码在调用 HAL 时必须维护的**系统级不变量**。

## 源码级限制

工作区 Lint 与仓库检查按目录强制执行以下边界：

| 作用域 | `unsafe` | `#[cfg]` / `cfg!` | 设计依据 |
|---|---|---|---|
| `kernel/src/` | 禁止 | 禁止 | 核心资源机制必须是 100% 安全、架构无关的 Rust 代码 |
| `kernel/tests/` | 允许 | 禁止 | 宿主机测试需要实现带有 `# Safety` 前置条件的模拟 HAL Trait |
| `arch/src/` | 允许 | 允许 | 封装硬件寄存器、汇编与裸指针的最小 TCB |
| `abi/`、`testkit/` | 禁止 | 禁止 | 共享线格式与测试用例保持纯安全 Rust |
| `components/runtime/` | 允许 | 允许 | 封装系统调用指令、TLS 与用户态入口桩 |
| `components/net/lwip/` | 仅限 C 适配层 | 仅限平台选择 | 将 lwIP 的 C FFI 隔离在安全的 Rust Socket 接口之后 |
| 其他 `components/` | 禁止 | 禁止 | 系统服务完全通过安全的运行时封装与内核交互 |

根 `Cargo.toml` 还启用了以下工作区级 Lint：
- `unsafe_op_in_unsafe_fn = "deny"`
- `clippy::undocumented_unsafe_blocks = "deny"`（每个 `unsafe` 块必须附带 `// SAFETY: ...` 说明）
- `clippy::missing_safety_doc = "deny"`（每个 `unsafe fn` 和 `unsafe trait` 必须编写 `# Safety` 文档）

## 核心内核–HAL 不变量

尽管 `kernel/src/` 不包含任何 `unsafe` 块，安全内核代码仍须满足 `kernel::hardware` Trait 以及 `MemoryManager` / `AddressSpace` 文档中规定的 `# Safety` 契约：

### 1. 硬件槽位单次绑定

`kernel/src/hardware/` 中的每个 `Slot<T>` 最多只能绑定一次（重复绑定返回 `BindError::AlreadyBound`），且必须在任何内核子系统访问前完成绑定。`arch::boot::enter()` 会在调用 `kernel::boot_kernel()` 之前执行 `crate::hardware::bind()`。

### 2. 关中断执行环境

`Cpu::disable_interrupts` 与 `InterruptGuard` 在当前处理器上建立本地关中断临界区：
- `Cpu` 接口的操作既不阻塞在锁上，也不分配内存。
- `TrapControl::install` 与 `TrapControl::set_stack` 必须在关中断下调用，并提供独占、常驻且内核可写的栈空间（至少 `frame_size + STACK_HEADROOM` 字节）。
- `Execution::switch`、`switch_current` 与 `restore` 要求本地中断关闭、切换期间不持有任何锁，且换出与换入双方的 `ContextStorage` 及内核栈在切换完成前保持存活。

### 3. 异常重入保护与应急栈

`arch/src/trap.rs` 为每个处理器维护 `EntryState`，并通过 `active` 状态机防止异常重入破坏栈状态：
- `0`：处于异常入口之外（正常用户态、空闲循环或内核态执行）。
- `1`：正在线程内核栈上执行常规异常处理。
- `2`：正在 `EmergencyStack`（16 KiB）上执行应急处理；若在 `active == 2` 时再次触发异常，系统将直接停机。

异常处理程序必须在有界时间内完成，且在 `EntryState` 激活期间不得栈展开或重新开启中断。

### 4. 惰性 FPU 所有权

`arch/src/execution.rs` 通过 `FPU_OWNER` 记录当前持有标量 FPU 硬件状态的 `FloatingState` 稳定地址。在读取或覆盖寄存器、切换受限模式，或回收 `ContextStorage`（`retire_context`）之前，`Execution` 会刷新脏 FPU 状态并清除 `FPU_OWNER`，杜绝悬垂指针解引用。

### 5. 物理访问窗口与直接映射 W^X

在直接映射激活之前——或访问其覆盖范围之外的物理页帧时——`arch/src/paging.rs` 在 `MEMORY_ACCESS_LOCK` 保护下每次将一个页帧临时映射到 `PAGE_TABLE_WINDOW`，并在 `WindowGuard` 析构时清除映射与对应 TLB 表项。

当 `DirectMap` 激活后：
- 具有可执行权限的页帧不得同时在直接映射中保持可写。
- `FrameMetadata` 追踪每个页帧上的 `Mapping`、`Dma`、`Temporary` 引用以及 `Read`、`Write`、`Execute` 访问计数（`DUAL_WX_FRAMES`）。
- `MemoryManager::reserve_access` 会在授予执行权限前动态调整直接映射写权限（`DirectMap::set_writable`）并同步指令缓存（`Mmu::synchronize_frame`）。

### 6. RAII 资源生命周期

物理页帧、DMA 映射与外部中断均通过 RAII 守卫管理，确保错误路径不会泄漏硬件状态：
- `OwnedFrames` 与 `Vmo` 保证页帧在所有者及所有 `FrameAllocationReference`、`FrameAccessReference`、`ReservedRangeReference` 守卫释放前不会被回收。
- `kernel/src/hardware/interrupt.rs` 中的 `InterruptClaim` 在未显式调用 `complete()` 时，会在析构时自动屏蔽并完成外部中断。
- `AddressSpace` 与 `PageTable` 要求所有处理器在页表释放前切离该地址空间并完成 TLB 刷新。

关于代码审查与 `# Safety` 文档的具体规范，请参阅 [代码检查与规范](../contributing/checks.md) 与 [贡献与手册维护指南](../contributing/guidelines.md)。
