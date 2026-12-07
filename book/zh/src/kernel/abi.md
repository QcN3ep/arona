# 原生 ABI 与系统调用

Arona 的原生用户态-内核接口定义在 `abi` crate（`abi/src/`）中，该 crate 启用 `#![no_std]` 与 `#![forbid(unsafe_code)]`。所有系统调用均采用统一的能力对象方法调用形式：调用方传入目标 `Handle`、`method` 编号以及最多五个 64 位寄存器参数，内核返回 `Return { status: u64, values: [u64; 2] }`。所有经由用户内存传递的多字节结构体均采用显式小端序 `encode` / `decode` 编码。

## 调用约定与集中校验

```text
系统调用参数:  (handle, method, arg0, arg1, arg2, arg3, arg4)
系统调用返回:  Return { status: u64, values: [u64; 2] }
```

`kernel/src/syscall/mod.rs::invoke` 在分发到具体对象处理函数前执行集中校验：

1. **句柄解析**：`Handle::CURRENT_THREAD`（`0`）解析为当前调用 `Thread`，隐式持有 `self_rights = DUPLICATE | TRANSFER | WAIT | TERMINATE | SET_STATE | READ`；其余句柄在调用任务的 `HandleTable` 中查找。
2. **权限检查**：`abi::method::required_rights(object.kind(), method, arg0)` 返回所需 `Rights`（当 `method == INFO` 时以 `arg0` 作为 `topic`）。未知方法或主题返回 `Unsupported`，缺少权限返回 `Denied`。
3. **未使用寄存器清零检查**：`abi::method::argument_count(object.kind(), method)` 返回该方法的有效参数个数 `count`（`0..=5`）。若未使用的参数寄存器（`arguments[count + 1..]`）存在任何非零值，则返回 `InvalidArgument`。

## 通用方法

所有对象共享以下三个通用方法（`0..=2`）：

| 方法 | 编号 | 所需权限 | 参数 | 返回 `values` |
|---|---|---|---|---|
| `INFO` | `0` | 按主题而定（`HANDLE` 为 `NONE`） | `(topic, query_addr, query_len, out_addr, out_cap)` | 主题指定寄存器值或 `[bytes_written, 0]` |
| `CLOSE` | `1` | `NONE` | `()` | `[0, 0]`（对 `CURRENT_THREAD` 返回 `InvalidArgument`） |
| `DUPLICATE` | `2` | `DUPLICATE` | `(rights)` | `[new_handle, 0]` |

## 对象类型与权限位

`abi::objects!`（`abi/src/object.rs`）定义了 17 个连续的 `ObjectType`（`1..=17`），`abi/src/handle.rs` 定义了 28 个连续的 `Rights` 权限位（`0..=27`）：

| `ObjectType` | 编号 | 允许的 `Rights` |
|---|---|---|
| `Task` | `1` | `DUPLICATE`, `TRANSFER`, `WAIT`, `CREATE_THREAD`, `TERMINATE`, `MAP_MEMORY`, `INSTALL_HANDLE`, `READ_MEMORY`, `WRITE_MEMORY`, `MANAGE_RESTRICTED`, `FRAME_ALLOCATE`, `CREATE_TASK`, `CREATE_CHANNEL`, `CREATE_EVENT`, `CREATE_PORT`, `CREATE_TIMER` |
| `Thread` | `2` | `DUPLICATE`, `TRANSFER`, `WAIT`, `READ`, `TERMINATE`, `START`, `SET_STATE` |
| `Memory` | `3` | `DUPLICATE`, `TRANSFER`, `READ`, `WRITE`, `MAP`, `EXECUTE`, `DMA_MAP` |
| `Channel` | `4` | `DUPLICATE`, `TRANSFER`, `WAIT`, `READ`, `WRITE` |
| `Event` | `5` | `DUPLICATE`, `TRANSFER`, `WAIT`, `SIGNAL` |
| `Timer` | `6` | `DUPLICATE`, `TRANSFER`, `WRITE` |
| `Reply` | `7` | `TRANSFER`, `WRITE` |
| `DeviceSet` | `8` | `DUPLICATE`, `TRANSFER`, `READ`, `RESOURCE_SPLIT` |
| `Device` | `9` | `DUPLICATE`, `TRANSFER`, `READ`, `MAP`, `DEVICE_CONTROL`, `IRQ_ACK`, `REVOKE` |
| `KernelLog` | `10` | `DUPLICATE`, `TRANSFER`, `READ` |
| `DmaDomain` | `11` | `DUPLICATE`, `TRANSFER`, `READ`, `DMA_MAP`, `DEVICE_CONTROL`, `REVOKE` |
| `Port` | `12` | `DUPLICATE`, `TRANSFER`, `WAIT`, `READ`, `WRITE` |
| `Call` | `13` | `WAIT`, `READ`, `WRITE` |
| `Clock` | `14` | `DUPLICATE`, `TRANSFER`, `READ` |
| `SystemInfo` | `15` | `DUPLICATE`, `TRANSFER`, `READ` |
| `Entropy` | `16` | `DUPLICATE`, `TRANSFER`, `READ` |
| `Restricted` | `17` | `DUPLICATE`, `TRANSFER`, `READ`, `SET_STATE` |

<details>
<summary>全部 28 个权限位（bit 0..=27）</summary>

`DUPLICATE` (0), `TRANSFER` (1), `WAIT` (2), `SIGNAL` (3), `READ` (4), `WRITE` (5), `MAP` (6), `EXECUTE` (7), `CREATE_THREAD` (8), `TERMINATE` (9), `MAP_MEMORY` (10), `RESOURCE_SPLIT` (11), `DEVICE_CONTROL` (12), `IRQ_ACK` (13), `DMA_MAP` (14), `REVOKE` (15), `START` (16), `FRAME_ALLOCATE` (17), `INSTALL_HANDLE` (18), `MANAGE_RESTRICTED` (19), `READ_MEMORY` (20), `WRITE_MEMORY` (21), `SET_STATE` (22), `CREATE_TASK` (23), `CREATE_CHANNEL` (24), `CREATE_EVENT` (25), `CREATE_PORT` (26), `CREATE_TIMER` (27)。

</details>

## 对象专属方法

各对象的专属方法编号从 `16` 开始连续排列（`abi/src/method.rs`）：

| 对象 | 方法（`16+`） |
|---|---|
| `Task` | `16 ALLOCATE`, `17 MAP`, `18 UNMAP`, `19 PROTECT`, `20 RESERVE`, `21 UNRESERVE`, `22 CREATE`, `23 CREATE_THREAD`, `24 INSTALL`, `25 TERMINATE`, `26 CHANNEL`, `27 EVENT`, `28 TIMER`, `29 PORT`, `30 READ_MEMORY`, `31 WRITE_MEMORY`, `32 ATOMIC_COMPARE_EXCHANGE`, `33 MAP_BATCH`, `34 PROTECT_BATCH`, `35 CLONE_FRAMES`, `36 RESTRICT_BOUNDS`, `37 CREATE_RESTRICTED`, `38 BIND_FAST_PAGE`, `39 DETACH_RESTRICTED`, `40 BIND_FAST_WINDOW` |
| `Thread` | `16 START`, `17 TERMINATE`, `18 YIELD`, `19 WAIT_MANY`, `20 SET_REGISTERS`, `21 SET_SCHEDULING`, `22 SET_POLICY` |
| `Memory` | `16 READ`, `17 WRITE` |
| `Restricted` | `16 ENTER`, `17 SET_REGISTERS` |
| `Channel` | `16 SEND`, `17 RECEIVE`, `18 CALL`, `19 START_CALL` |
| `Call` | `16 RECEIVE`, `17 CANCEL` |
| `Reply` | `16 SEND` |
| `Event` | `16 SIGNAL` |
| `Port` | `16 BIND`, `17 UNBIND`, `18 QUEUE`, `19 WAIT` |
| `Timer` | `16 ARM`, `17 CANCEL` |
| `KernelLog` | `16 READ` |
| `Entropy` | `16 GENERATE` |
| `DeviceSet` | `16 CLAIM_GROUP` |
| `Device` | `16 MAP`, `17 UNMAP`, `18 BIND`, `19 UNBIND`, `20 ACK`, `21 REVOKE`, `22 CREATE_DMA` |
| `DmaDomain` | `16 MAP`, `17 UNMAP`, `18 RESUME`, `19 QUIESCE`, `20 REVOKE` |

`Clock` 与 `SystemInfo` 仅通过 `INFO` 提供只读查询。通过 `Task::CREATE` 创建子任务时，请求的创建权限（`CREATE_TASK`、`CREATE_THREAD`、`FRAME_ALLOCATE`、`MAP_MEMORY`、`INSTALL_HANDLE`、`CREATE_CHANNEL`、`CREATE_EVENT`、`CREATE_PORT`、`CREATE_TIMER`）不得超过目标 `Task` 句柄自身的权限范围。

## `INFO` 查询主题

`abi::info::HANDLE`（`0`）为通用主题，返回 `[object_type, rights_bits]`。各对象专属主题从 `16` 开始：

| 对象 | 主题（`16+`） |
|---|---|
| `Task` | `16 LIFECYCLE` (`WAIT`), `17 ADDRESS_SPACE` (`MAP_MEMORY`) |
| `Thread` | `16 LIFECYCLE` (`READ \| WAIT`), `17 IDENTITY` (`READ`), `18 SCHEDULING` (`READ`), `19 REGISTERS` (`READ`) |
| `Memory` | `16 SIZE` (`NONE`), `17 USAGE` (`READ`) |
| `KernelLog` | `16 CAPACITY` (`READ`) |
| `DmaDomain` | `16 STATE` (`READ`) |
| `Clock` | `16 MONOTONIC` (`READ`), `17 CALIBRATION` (`READ`) |
| `SystemInfo` | `16 MEMORY` (`READ`), `17 RUNNABLE_INTEGRAL` (`READ`) |
| `Restricted` | `16 REGISTERS` (`READ`) |
| `DeviceSet` / `Device` | `16 NEXT_DEVICE`, `17 DEVICE`, `18 NAME`, `19 IDENTITY_NAMESPACE`, `20 IDENTITY`, `21 PROPERTY_NAMESPACE`, `22 PROPERTY_NAME`, `23 PROPERTY_VALUE`, `24 CONFIGURATION`（均需 `READ`） |

通过寄存器返回结果的主题要求 `output_address` 与 `output_capacity` 均为零；返回缓冲区的主题成功时返回 `[bytes_written, 0]`，容量不足时返回 `BufferTooSmall` 与 `[required_bytes, 0]` 且不修改输出缓冲区。

## 状态码与错误码

`status == 0` 表示成功；非零 `status` 对应 `abi::Error`：

| 状态码 | 名称 | 含义 |
|---|---|---|
| `1` | `BadHandle` | 无效或已过期的句柄 |
| `2` | `WrongType` | 句柄指向的 `ObjectType` 不匹配 |
| `3` | `Denied` | 缺少所需 `Rights` 或操作被禁止 |
| `4` | `InvalidArgument` | 参数非法、未使用的寄存器非零或存在循环传递 |
| `5` | `NoMemory` | 内核内存或句柄槽位分配失败 |
| `6` | `InvalidState` | 对象当前生命周期状态不允许该操作 |
| `7` | `BadAddress` | 用户缓冲区未映射或不可访问 |
| `8` | `WouldBlock` | 非阻塞操作无法立即完成 |
| `9` | `TimedOut` | 绝对截止时间已到 |
| `10` | `Closed` | 目标对象或本地端点已关闭 |
| `11` | `PeerClosed` | `Channel` 对端已关闭 |
| `12` | `EndOfStream` | `Channel` 对端已关闭且队列为空 |
| `13` | `BufferTooSmall` | 输出缓冲区或 `max_handles` 不足（`values[0]` 为所需大小） |
| `14` | `ServerGone` | `Reply` 句柄在回复 `Call` 前被丢弃 |
| `15` | `Unsupported` | 未知方法、未知 `INFO` 主题或硬件不支持 |
| `16` | `Busy` | 资源已被绑定、处于活跃状态或锁竞争 |
| `17` | `Cancelled` | `Call` 已被 `Call::CANCEL` 取消 |

错误通常返回 `values = [0, 0]`，仅 `BufferTooSmall`（`[required, 0]`）、`Task::MAP_BATCH` / `Task::PROTECT_BATCH`（`[completed, 0]`）以及 `Channel::CALL`（`[0, committed]`）携带附加返回值。
