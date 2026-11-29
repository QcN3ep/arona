# Native System Calls

When a native program calls `event.signal(mask)`, the runtime places the Event handle, the SIGNAL method, and the bitmask in registers, then traps into the kernel.
The kernel obtains the object from the handle, checks the method permission, performs the operation, and returns the result.
Other native system calls use this same "handle, method, arguments" structure.

`abi` defines the encoding shared by both sides, and the runtime provides Rust wrappers.
The file, log, and device services provide operations on top of this mechanism through their respective IPC protocols.

## Register Convention

Both architectures use the same argument layout:

| Register | Input | Output |
|---|---|---|
| `a7` | Target handle | — |
| `a0` | Object method | Status code, 0 means success |
| `a1` | Argument 1 | Result word 1 |
| `a2` | Argument 2 | Result word 2 |
| `a3` to `a5` | Arguments 3 to 5 | — |

RISC-V uses `ecall`, and LoongArch uses `syscall 0`.
Larger structures are passed via a user address in an argument, and the kernel reads or writes them according to ABI records.
Records use explicit field encodings, and call return values are expressed by `abi::Return`.

## Dispatch Path

1. The architecture Trap entry saves state and converts the handle and arguments into `TrapEvent::Syscall`.
2. The kernel obtains the current thread and its owning Task.
3. It obtains the object type and permissions from the handle, or resolves `CURRENT_THREAD`.
4. It queries `method::required_rights` and checks the method and permissions.
5. It executes the common handle methods, or enters the handler module corresponding to the object type.
6. It returns the status and two result words, and resumes at the address following the syscall.

Native method dispatch is centralized in `kernel/src/syscall/mod.rs`.
Linux program syscalls are forwarded through a TrapPort to the compatibility service, where they are interpreted according to Linux conventions.

## Method Groups

All objects share `INFO`, `CLOSE`, and `DUPLICATE`.
Object-specific methods start at 16 and reuse numbers by type.

| Type | Operations and queries |
|---|---|
| Task | Allocate page frames, map, protect (including batches), reserve, and query addresses, read or write target memory, create Task, create or spawn Thread, Channel, Event, Port, Timer, install handles, set Traps, terminate, and query lifecycle |
| Thread | Start, terminate, yield, multi-object wait, lifecycle and execution queries, user state setup, interrupt, scheduling parameters |
| FrameAllocation | Size, read, and write |
| Channel | Send, receive, synchronous call, start asynchronous call |
| Call, Reply | Receive result, cancel call, send one-shot reply |
| Event, Port, Timer | Merged bit notification, keyed event packet binding and dequeue, set or cancel deadline |
| DeviceSet | Enumerate, describe, read fields, grant device groups |
| Device | Map, unmap, bind interrupt, unbind, acknowledge, revoke, create DMA object |
| DmaDomain | Status, map, unmap, enable, quiesce, and revoke |
| TrapPort | Receive event and general registers, query register groups, resume or reply to a syscall, combine either with the next receive, and drop unresumed traps |
| KernelLog | Read records by cursor, query capacity |
| Clock, SystemInfo | Query monotonic time or global resource measurements |
| Entropy | Generate random bytes |

Method constants and required permissions are centralized in `abi/src/method.rs`.
Concrete input records reside in modules such as `abi/src/memory.rs`, `thread.rs`, and `device.rs`.

## Arguments, User Memory, and Errors

Handlers verify argument ranges, record lengths, object types, and target state.
User memory is checked through the caller's address space and the backing page frame references are retained.
Reading or writing memory across Tasks also checks the memory permissions corresponding to the target Task.

| Error | Common meaning |
|---|---|
| `BadHandle`, `WrongType` | Invalid handle or type mismatch |
| `Denied` | Insufficient permission |
| `InvalidArgument`, `InvalidState` | The argument or object state does not allow the operation |
| `BadAddress` | The user input/output address cannot be accessed as requested |
| `NoMemory` | Resource allocation failed |
| `WouldBlock`, `TimedOut` | Cannot complete now, or the wait expired |
| `Closed`, `PeerClosed`, `ServerGone` | The object or communicating party is closed |
| `BufferTooSmall` | Insufficient output space |
| `Unsupported` | The method or request is not an operation accepted by this interface |
| `Cancelled`, `Busy` | The request was cancelled or the resource is in use |

Internal errors are converted to `abi::Error` at the syscall boundary.
User memory access uses a separate error wrapper that converts invalid user addresses into `BadAddress`.
Operations with commit semantics such as CALL also return phase information; see [IPC and Waiting](ipc.md).

TrapPort `REPLY` takes a delivered syscall token and a scalar return value, with `SET_STATE` rights.
`REPLY_WAIT` also takes a `TrapFrame` output address and deadline, with `READ | SET_STATE` rights.
It returns `[TrapFrame::SIZE, 1]` on success; on failure, the second result word is zero before the reply commits and one afterwards.
A receive timeout or failed output copy after commitment leaves the previous syscall resumed.
`RESUME_WAIT` accepts either one General record or a complete `register::WriteRequest` array, including FLOAT, and applies the groups atomically before receiving.
Both combined methods can hand the CPU directly to the resumed thread when its fair scheduling position precedes the other ready threads.
Finite wait deadlines enter the deadline queue only when the scheduler commits an actual block.
`BUFFER` (22, `READ`) binds one exact-size writable `TrapFrame` range to a port owned by the calling Task and native thread.
An output address of zero in RECEIVE or either combined method uses this retained backing without another page-table walk.
Unmapping or replacing the original virtual range does not revoke the backing; zero address and length explicitly unbind it, and closing the port also releases it.
A different native thread cannot use or remove the binding. Binding again requires explicit unbinding first.
See [Trap Forwarding and Resumption](trap.md#trap-forwarding-and-resumption) for direct waiter delivery and register preservation.

The Linux compatibility service's `IoVectors` keeps single-buffer descriptors inline and uses a 4 KiB stack buffer for small vector imports and synchronous gathered I/O.
Larger snapshots and data retained by asynchronous operations use heap storage.
Scattered copying retains partial-transfer and invalid-address behavior across both paths.

## Memory Batches and Thread Spawning

These Task methods use the normal register convention:

| Method | Number | Rights | Arguments | Result |
|---|---|---|---|---|
| `MAP_BATCH` | 41 | `MAP_MEMORY` | Records address, record count | Completed count, zero |
| `PROTECT_BATCH` | 42 | `MAP_MEMORY` | Records address, record count | Completed count, zero |
| `SPAWN_THREAD` | 43 | `CREATE_THREAD` | Request address, initialization records address and count | Thread handle, thread identity |

A batch accepts zero through 64 entries (`abi::memory::MAX_BATCH`).
An empty batch requires a zero records address.
The kernel copies the entire record array before changing the target address space.
Entries execute in order and stop at the first error, returning its status and the number of preceding entries committed in the first result word.
Those entries remain installed; the failing entry and following entries leave memory unchanged.
Input-copy and count-validation failures report zero completed entries.
Each entry enforces the same handle, allocation, range, permission, and leaf-level checks as the corresponding scalar call.

`abi::memory::MapRequest` is 40 bytes: five little-endian u64 words containing the allocation handle, frame offset, frame count, fixed nonzero virtual address, and encoded `MapMode`.
`abi::memory::ProtectRequest` is 24 bytes: three little-endian u64 words containing the start address, byte length, and `Permissions`.
The Linux runtime uses mapping batches for fork and vfork and protection batches for CoW preparation and mprotect.
It restores committed protection changes on failure before updating its mapping records.

`abi::thread::SpawnThread` is 64 bytes: a 32-byte `UserEntry`, followed by four little-endian u64 words containing the returned handle's rights, encoded scheduling parameters, register-group records address, and register-group count.
Weight must be in `1..=u32::MAX`.
Register groups use the same `abi::register::WriteRequest` encoding and validation as `SET_REGISTERS`; zero groups require a zero address.
The kernel validates the entry, initializes the registers and weight, and starts the thread before returning its handle and identity.
Failure publishes no handle and leaves no runnable or registered thread.
Up to two `SpawnWord` records can initialize little-endian u32 words before execution.
Each 32-byte record contains a foreign Task handle, address, u32 value, and a zero-or-one required flag, all encoded as little-endian u64 words.
Each Task handle requires `WRITE_MEMORY`; writes to the calling Task are denied.
An optional inaccessible address is skipped, while invalid capabilities and all required failures abort creation.
The kernel retains the resolved backing and original bytes, restoring initialization writes when spawning fails.

Thread `TERMINATE` accepts an optional `Snapshot` output address.
The completion form additionally requires `READ | WAIT`, rejects the calling thread, and validates output before requesting termination.
It waits for resource reclamation and final CPU accounting, then writes the final snapshot and returns its size.
Zero output retains request-only behavior; a successful termination request alone does not report completed exit.
The Linux clone path writes requested TID outputs before spawning and restores them if spawning fails.

Linux `mmap` accepts `MAP_NORESERVE` (`0x4000`).
Private ordinary anonymous mappings carrying this flag retain only their virtual memory area until first access, including mappings below the normal eager-allocation threshold.
Fault handling supplies zero-filled pages, and fork retains CoW isolation.
Address-space limits and fixed-address checks still apply.
Shared and huge mappings retain their existing allocation policy; file mappings accept the flag without changing their backing storage policy.

Thread scheduling parameters combine the fair CPU weight, scheduling policy, and static priority.
Fair threads use priority zero. FIFO and round-robin threads use priorities 1 through 255 and precede fair threads.
Higher static priorities preempt lower priorities at user return boundaries. FIFO retains its turn until blocking or yielding; round-robin rotates equal priorities after 10 ms of CPU time.
`SET_POLICY` changes the complete parameters atomically; `SET_SCHEDULING` changes only the weight.
The spawn request carries the parameters before the thread starts. The Linux service maps real-time priorities 1 through 99 onto this interface.
