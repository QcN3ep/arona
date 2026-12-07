# Native ABI and System Calls

Arona's native user-kernel interface is defined in the `abi` crate (`abi/src/`), which is `#![no_std]` and `#![forbid(unsafe_code)]`.
Every system call is a capability object method invocation: the caller passes a target `Handle`, a `method` number, and up to five 64-bit register arguments, and receives a `Return { status: u64, values: [u64; 2] }`.
All multi-byte structures exchanged through user memory use explicit little-endian `encode` and `decode` layouts.

## Invocation Convention and Central Validation

```text
Syscall Arguments:  (handle, method, arg0, arg1, arg2, arg3, arg4)
Syscall Return:     Return { status: u64, values: [u64; 2] }
```

`kernel/src/syscall/mod.rs::invoke` validates every invocation centrally before dispatching to an object handler:

1. **Handle lookup**: `Handle::CURRENT_THREAD` (`0`) resolves to the calling `Thread` with implicit `self_rights = DUPLICATE | TRANSFER | WAIT | TERMINATE | SET_STATE | READ`. Any other handle is looked up in the caller's `HandleTable`.
2. **Rights check**: `abi::method::required_rights(object.kind(), method, arg0)` returns the required `Rights` (using `arg0` as the `topic` when `method == INFO`). Unknown methods or topics return `Unsupported`; missing rights return `Denied`.
3. **Zero-padding check**: `abi::method::argument_count(object.kind(), method)` returns the exact parameter count `count` (`0..=5`). Any nonzero value in unused argument registers (`arguments[count + 1..]`) returns `InvalidArgument`.

## Universal Methods

Three methods (`0..=2`) apply across objects:

| Method | ID | Required Rights | Arguments | Return `values` |
|---|---|---|---|---|
| `INFO` | `0` | Per-topic (`NONE` for `HANDLE`) | `(topic, query_addr, query_len, out_addr, out_cap)` | Topic-specific registers or `[bytes_written, 0]` |
| `CLOSE` | `1` | `NONE` | `()` | `[0, 0]` (`InvalidArgument` on `CURRENT_THREAD`) |
| `DUPLICATE` | `2` | `DUPLICATE` | `(rights)` | `[new_handle, 0]` |

## Object Types and Rights

`abi::objects!` (`abi/src/object.rs`) defines 17 contiguous `ObjectType` values (`1..=17`), and `abi/src/handle.rs` defines 28 contiguous `Rights` bits (`0..=27`):

| `ObjectType` | ID | Supported `Rights` |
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
<summary>All 28 Rights bits (bits 0..=27)</summary>

`DUPLICATE` (0), `TRANSFER` (1), `WAIT` (2), `SIGNAL` (3), `READ` (4), `WRITE` (5), `MAP` (6), `EXECUTE` (7), `CREATE_THREAD` (8), `TERMINATE` (9), `MAP_MEMORY` (10), `RESOURCE_SPLIT` (11), `DEVICE_CONTROL` (12), `IRQ_ACK` (13), `DMA_MAP` (14), `REVOKE` (15), `START` (16), `FRAME_ALLOCATE` (17), `INSTALL_HANDLE` (18), `MANAGE_RESTRICTED` (19), `READ_MEMORY` (20), `WRITE_MEMORY` (21), `SET_STATE` (22), `CREATE_TASK` (23), `CREATE_CHANNEL` (24), `CREATE_EVENT` (25), `CREATE_PORT` (26), `CREATE_TIMER` (27).

</details>

## Object Methods

Object-specific methods are numbered contiguously starting at `16` (`abi/src/method.rs`):

| Object | Methods (`16+`) |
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

`Clock` and `SystemInfo` expose read-only queries exclusively through `INFO`.
When `Task::CREATE` creates a child task, the requested creation rights (`CREATE_TASK`, `CREATE_THREAD`, `FRAME_ALLOCATE`, `MAP_MEMORY`, `INSTALL_HANDLE`, `CREATE_CHANNEL`, `CREATE_EVENT`, `CREATE_PORT`, `CREATE_TIMER`) cannot exceed the target `Task` handle's own authority.

## `INFO` Topics

`abi::info::HANDLE` (`0`) is universal and returns `[object_type, rights_bits]`.
Object-specific topics start at `16`:

| Object | Topics (`16+`) |
|---|---|
| `Task` | `16 LIFECYCLE` (`WAIT`), `17 ADDRESS_SPACE` (`MAP_MEMORY`) |
| `Thread` | `16 LIFECYCLE` (`READ \| WAIT`), `17 IDENTITY` (`READ`), `18 SCHEDULING` (`READ`), `19 REGISTERS` (`READ`) |
| `Memory` | `16 SIZE` (`NONE`), `17 USAGE` (`READ`) |
| `KernelLog` | `16 CAPACITY` (`READ`) |
| `DmaDomain` | `16 STATE` (`READ`) |
| `Clock` | `16 MONOTONIC` (`READ`), `17 CALIBRATION` (`READ`) |
| `SystemInfo` | `16 MEMORY` (`READ`), `17 RUNNABLE_INTEGRAL` (`READ`) |
| `Restricted` | `16 REGISTERS` (`READ`) |
| `DeviceSet` / `Device` | `16 NEXT_DEVICE`, `17 DEVICE`, `18 NAME`, `19 IDENTITY_NAMESPACE`, `20 IDENTITY`, `21 PROPERTY_NAMESPACE`, `22 PROPERTY_NAME`, `23 PROPERTY_VALUE`, `24 CONFIGURATION` (all `READ`) |

Topics that return values in registers require zero `output_address` and `output_capacity`.
Buffer-returning topics return `[bytes_written, 0]`, or `BufferTooSmall` with `[required_bytes, 0]` without modifying the output buffer.

## Status and Error Codes

`status == 0` indicates success; nonzero `status` values correspond to `abi::Error`:

| Code | Name | Meaning |
|---|---|---|
| `1` | `BadHandle` | Invalid or stale handle |
| `2` | `WrongType` | Handle refers to a different `ObjectType` |
| `3` | `Denied` | Missing required `Rights` or forbidden operation |
| `4` | `InvalidArgument` | Malformed argument, nonzero unused register, or cycle |
| `5` | `NoMemory` | Kernel memory or handle-slot allocation failed |
| `6` | `InvalidState` | Object lifecycle state does not permit the operation |
| `7` | `BadAddress` | Unmapped or inaccessible user buffer |
| `8` | `WouldBlock` | Non-blocking operation cannot complete immediately |
| `9` | `TimedOut` | Absolute deadline expired |
| `10` | `Closed` | Target object or local endpoint is closed |
| `11` | `PeerClosed` | Remote `Channel` endpoint is closed |
| `12` | `EndOfStream` | Remote `Channel` endpoint closed and queue is empty |
| `13` | `BufferTooSmall` | Output buffer or `max_handles` too small (`values[0]` = required) |
| `14` | `ServerGone` | `Reply` handle dropped before replying to `Call` |
| `15` | `Unsupported` | Unknown method, unknown `INFO` topic, or unsupported hardware op |
| `16` | `Busy` | Resource already bound, active, or lock contention |
| `17` | `Cancelled` | `Call` was cancelled via `Call::CANCEL` |

Errors carry `[0, 0]` in `values`, except `BufferTooSmall` (`[required, 0]`), `Task::MAP_BATCH` / `Task::PROTECT_BATCH` (`[completed, 0]`), and `Channel::CALL` (`[0, committed]`).
