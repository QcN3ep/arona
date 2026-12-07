# IPC、等待与时间

Arona 基于能力对象提供进程间通信机制，围绕五个内核原语展开：**Channel**（有界消息与能力队列）、**Call** / **Reply**（受跟踪的请求-应答事务）、**Event**（64 位信号掩码）、**Timer**（基于截止时间的事件触发器）以及 **Port**（持久化的按键聚合事件队列）。所有阻塞操作共享同一单调纳秒时间基准与统一的截止时间语义。

## 通道与能力传递

`Channel`（`kernel/src/ipc/channel.rs`）是由 `Task::CHANNEL` 成对创建的双向有界消息管道。每个方向（`side = 0` 与 `side = 1`）拥有独立的 FIFO 队列，容量上限为 `CAPACITY = 32` 条消息。

线缆格式 `abi::ipc::Message`（`Message::SIZE = 288` 字节）包含：
- `tag: u64` — 应用自定义消息标签。
- `words: [u64; 8]` 与 `word_count` — 最多 `MESSAGE_WORDS = 8` 个 64 位数据字。
- `handles: [Option<HandleDescriptor>; 8]` 与 `handle_count` — 最多 `MESSAGE_HANDLES = 8` 个能力描述符 `{ handle, kind, rights }`。
- `has_reply: bool` — 当 `Call` 在句柄槽位 0 隐式附带 `Reply` 能力时由内核置位。

```mermaid
flowchart LR
    A["端点 0<br/>(credits[0])"] -->|"direction[0] (容量 32)"| B["端点 1<br/>(credits[1])"]
    B -->|"direction[1] (容量 32)"| A
```

### 发送、接收与环路检测

- **`Channel::SEND`**：需要 `Rights::WRITE`。在消息正式提交入队前，超时或失败会将消息和所有待传递句柄完整保留在调用方。若对端已关闭（`credits[1 - side] == 0`），返回 `PeerClosed`。
- **`Channel::RECEIVE`**：需要 `Rights::READ` 以及 `max_handles` 容量上限。若队首消息携带的句柄数超过 `max_handles`，返回 `BufferTooSmall` 与 `values = [required_handles, 0]`，且不消费该消息。成功时通过 `ReservedHandles` 预留目标句柄槽位、拷出 288 字节 `Message`、发布句柄并返回 `[288, 0]`；若对端已关闭且队列为空，返回 `EndOfStream`。
- **禁止循环传递**：提交传递前，`ChannelReference::check_transfer` 对待传递的所有 `Channel` 句柄及其内部排队消息中嵌套的 `Channel` 句柄执行广度优先搜索。若任意路径回到目标 `ChannelState`，则拒绝传递并返回 `InvalidArgument`（`ChannelError::CyclicTransfer`）。
- **迭代式清理**：端点关闭时，`ChannelState::discard` 将通道挂入全局 `CLEANUP` 链表并迭代销毁未接收的 `HandleEntry`，避免深层嵌套通道释放时耗尽内核栈。

## 请求-应答事务（`Call` 与 `Reply`）

为在不暴露原始应答通道的前提下支持结构化客户端-服务端 RPC，Arona 将 `Channel::CALL`、`Channel::START_CALL` 与一次性的 `Reply`、`Call` 对象结合使用（`kernel/src/ipc/call.rs`、`kernel/src/ipc/reply.rs`）。

| 操作 | 行为 |
|---|---|
| `Channel::CALL` | 提交请求并在句柄槽位 0 隐式附带 `Reply`（调用方最多可额外附带 7 个句柄），阻塞至收到应答、超时或失败；成功返回 `[288, 1]` |
| `Channel::START_CALL` | 非阻塞提交请求并返回一个 `Call` 句柄（`ObjectType::Call`） |
| `Call::RECEIVE` | 非阻塞获取 `Call` 句柄上的应答；就绪时返回 `[288, 0]`，仍处于 `Pending` 时返回 `WouldBlock` |
| `Call::CANCEL` | 以 `Cancelled` 取消未决的 `Pending` 调用并使对应 `Reply` 失效 |
| `Reply::SEND` | 一次性发送应答、通过 `Handoff` 唤醒等待中的调用线程并消费 `Reply` 句柄 |

当 `Channel::CALL` 返回除 `BufferTooSmall` 之外的错误时，`values[1]` 指示请求是否已提交（`1` 表示已提交，`0` 表示未提交）。一旦提交，即使调用方超时，随请求传递的句柄也归接收方所有。`Reply` 与 `Call` 均不可复制（`try_clone` 返回 `Denied`），且 `Reply` 不可通过通道再次传递。若服务端未调用 `Reply::SEND` 即丢弃 `Reply` 句柄，未决 `Call` 将以 `ServerGone` 失败。

## 事件与定时器

`Event`（`kernel/src/ipc/event.rs`）维护一个 64 位 `pending` 信号位图。`Event::SIGNAL` 将非零 `signal_mask` 按位或入 `pending` 并通知所有已注册观察者。通过 `WAIT_MANY` 或 `Port` 观察到就绪位后，内核仅清除本次已交付的位（`pending &= !delivered`）。

`EventState` 还支持内部 `close_hook: Option<fn(&EventReference)>`，在最后一个 `Event` 句柄关闭时触发。I/O 子系统利用该钩子在驱动关闭中断事件时屏蔽并卸载中断路由，从而使 `kernel::ipc` 无需反向依赖 `kernel::io`。关闭 `Event` 也会自动撤防所有绑定到该事件的 `Timer`。

`Timer`（`kernel/src/ipc/timer.rs`）通过 `Task::TIMER(event_handle, signal_mask, rights)` 创建（要求 `Event` 具备 `Rights::SIGNAL` 且 `signal_mask` 非零），状态在 `Disarmed`、`Armed(deadline_ns)`、`Fired` 和 `Closed` 之间流转：
- `Timer::ARM(deadline_ns)` 拒绝 `u64::MAX`（返回 `InvalidArgument`）。若 `deadline_ns` 已过期，定时器立即转为 `Fired` 并触发绑定的 `Event`；否则插入有序 `TIMERS` 链表并调用 `scheduler::refresh_timer()`。重新布防会覆盖先前的截止时间。
- `Timer::CANCEL()` 撤防定时器，但不会清除已交付给 `Event` 的信号位。

## 多对象等待（`WAIT_MANY`）

`Thread::WAIT_MANY(items_address, item_count, deadline)`（`kernel/src/ipc/wait.rs`）等待一组 `abi::ipc::WaitItem { handle, conditions }`（每项 16 字节），直到至少一个源满足其请求条件或到达截止时间，返回 `[index, ready_bits]`。

| 对象类型 | 支持的等待条件 |
|---|---|
| `Channel` | `READABLE (1)`、`WRITABLE (2)`、`PEER_CLOSED (4)` |
| `Call` | `READABLE (1)` |
| `Port` | `READABLE (1)` |
| `Event` | 任意非零 64 位掩码 |
| `Task` | `EXITED (1)` |
| `Thread` | `DEAD (1)` |

空等待（`item_count == 0`，且要求 `items_address == 0`）在 `deadline == 0` 时返回 `WouldBlock`，有限截止时间下睡眠至到期并返回 `TimedOut`，`deadline == u64::MAX` 时则阻塞至线程终止。

`WAIT_MANY` 要求所有等待项指向互不相同的底层对象（重复返回 `InvalidArgument`），在 256 项以内使用开放寻址哈希表、超过 256 项时使用堆排序进行去重检查。为保证大批量等待的可抢占性，解析、轮询与注册观察者过程中每隔 `WAIT_BATCH = 128` 项都会执行 `checkpoint` 让出检查。阻塞期间，`notify_selection` 以 `selection.waker.wake()` 作为原子提交点，确保至多只有一个唤醒源消费 `Event` 位并写入获胜的 `(index, ready)` 结果。

## 端口（`Port`）

`Port`（`kernel/src/ipc/port.rs`）为事件循环提供持久化的按键事件聚合队列（`ObjectType::Port`）。与每次调用都需重新传入等待数组的 `WAIT_MANY` 不同，线程只需绑定一次源对象，之后即可循环取出 `abi::ipc::PortPacket { key, signals }`（每项 16 字节）：

- `Port::BIND(source_handle, key, conditions, options)`：将任意可等待句柄（要求 `Rights::WAIT`；拒绝 `Port` 自身）以非零 `key` 和非零 `conditions` 绑定到端口。`options` 支持 `0`（持久绑定）或 `PORT_ONCE (1)`（首次交付后自动解绑）。重复绑定同一 `key` 会替换其源对象与条件。
- `Port::UNBIND(key)`：移除指定 `key` 的绑定及其在队列中的待处理数据包（两者均不存在时返回 `InvalidState`）。
- `Port::QUEUE(key, signals)`：手动将非零 `signals` 按非零 `key` 入队或合并（`|=`），并唤醒一个等待线程。
- `Port::WAIT(output_address, capacity, deadline)`：出队最多 `capacity`（`1..=4096`）个数据包，若队列为空则最多等待至 `deadline`，返回 `[packet_count, 0]`。

信号按 `key` 合并：若队列中已存在相同 `key` 的数据包，新信号会直接按位或合入其中，不会增加队列长度。`Port` 本身也可作为 `READABLE`（队列非空）源被 `WAIT_MANY` 或 `Restricted::ENTER` 的 `wake_port` 监听。

## 时间与截止时间

Arona 中所有带超时的操作（`Channel::SEND`、`Channel::RECEIVE`、`Channel::CALL`、`Port::WAIT`、`Thread::WAIT_MANY`、`Restricted::ENTER` 以及 `Timer::ARM`）统一使用单调纳秒时间基准（`hardware::timer().now_ns()`）：

| 截止时间值 | 语义 |
|---|---|
| `0` | 非阻塞轮询；未就绪时立即返回 `WouldBlock` |
| `u64::MAX` | 无限期等待（`Timer::ARM` 中视为无效参数） |
| 其他 `u64` | 绝对单调纳秒时间戳；当 `now >= deadline` 时返回 `TimedOut` |

用户程序通过 `Clock` 能力（`ObjectType::Clock`）的 `INFO` 方法读取时间：
- `abi::info::clock::MONOTONIC`：返回 `[monotonic_ns, 0]`。
- `abi::info::clock::CALIBRATION`：返回 `[frequency_hz, base_ticks]` 供用户态直接换算单调时间，不可用时返回 `[0, 0]`。
