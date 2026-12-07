# Native Runtime and Programming Model

Native system services in Arona are written in Rust as `no_std` programs that use `alloc`.
`arona-runtime` (imported as `runtime`) bridges ordinary Rust code and the kernel ABI (`arona-abi`): it provides the program entry point, global heap, thread-local storage (TLS), safe thread spawning, and typed Rust wrappers over kernel objects and capabilities.

## Crate Structure and Build Modes

`arona-runtime` is a `#![no_std]` library crate with two build configurations:

| Configuration | Provided Capabilities |
|---|---|
| Default features | Typed `Handle<T>` wrappers, memory/thread/IPC/device/DMA/Restricted Mode/clock/entropy/logger primitives, and `ChildTask` / `SupervisedTask` builders |
| `program` feature (`target_os = "none"`) | Adds `_start` entry point, `ProcessStart` decoding, `dlmalloc` global allocator, TLS, panic/alloc-error handlers, `thread::spawn`, and `runtime::sync` |

System services (`init`, `devmgr`, `logger`, `fs`, `net`, `linux`) enable `runtime/program` through their `baremetal` Cargo feature when building service binaries, while library-only builds (such as client crates or host tests) depend on `runtime` without `program`.

## Startup, Heap, and Threads

When a native program starts, the loader maps its ELF segments, allocates a user stack, and passes a `ProcessStart` record to `_start`.
The runtime decodes `ProcessStart`, initializes the current Task environment and initial thread TLS, and invokes `main`.
A program accesses its own Task handle via `runtime::process::task()` and claims its one-shot bootstrap channel via `runtime::process::bootstrap()`.

When `main` returns, the runtime runs registered TLS destructors and terminates the Task:
- `()` exits with status `0`.
- `usize` exits with that value.
- `Result<T, E: Debug>` exits with `T`'s status on `Ok` and `1` on `Err`.

Panics, global allocation failures, `process::exit`, and `thread::exit` terminate control flow directly without unwinding.

With `program` enabled, `alloc` containers (`Box`, `Vec`, `BTreeMap`, etc.) use a `dlmalloc` global allocator backed by the current Task's `ObjectType::Memory` allocations and virtual mappings; unmapped regions are released back to the kernel when freed.
`runtime::thread::spawn` creates a worker thread with a guarded stack and TLS, returning a `JoinHandle<T>` for joining or detaching, while a background reaper reclaims exited thread resources.

## Typed Handles and Capabilities

Kernel objects are exposed through `Handle<T>` (owning, closes on drop), `BorrowedHandle<'a, T>` (non-owning), and `AnyHandle` (type-erased handle received over IPC, convertible via `downcast::<T>()`).
The type parameter `T` corresponds to `abi::ObjectType`:

- **Execution**: `Task`, `Thread`, `Restricted`
- **Memory & I/O**: `Memory` (`ObjectType::Memory`), `DeviceSet`, `Device`, `DmaDomain`
- **IPC & Timing**: `Channel`, `Reply`, `Call`, `Port`, `Event`, `Timer`
- **System Information**: `Clock`, `SystemInfo`, `Entropy`, `KernelLog`

Every handle carries a kernel-enforced `Rights` bitmask (such as `Rights::DUPLICATE`, `Rights::TRANSFER`, `Rights::CREATE_PORT`, or `Rights::MANAGE_RESTRICTED`).
`try_clone(rights)` duplicates a handle with equal or attenuated rights, ensuring services only delegate the minimum authority required by a peer.

## IPC, Waiting, and Synchronization

The `runtime::ipc` module wraps channels, ports, events, timers, and multi-object waits (`WAIT_MANY`) with `WaitMode::Poll`, `WaitMode::Forever`, and `WaitMode::Until(deadline)`:
- **Channels and Calls**: `Channel::call` performs a synchronous request/reply and returns `CallError` to distinguish pre-submit failures (transferred handles retained by caller) from post-submit failures (handles already committed). `start_call` returns a `Call` handle for asynchronous completion.
- **Ports and Events**: Services with `Rights::CREATE_PORT` bind channels, events, and calls to a `Port` to drive single-threaded or worker-pool event loops without polling.
- **In-Process Synchronization**: `runtime::sync` provides `Mutex`, `Semaphore`, and bounded `Mailbox` primitives built on private kernel `Event` objects.

## Restricted Mode Supervision

To support guest ABIs such as Linux, `runtime::process::SupervisedTask` and `runtime::restricted` wrap `Rights::MANAGE_RESTRICTED` and `Handle<Restricted>` operations (`restrict_bounds`, `create_restricted`, `bind_fast_page`, `bind_fast_window`, and `enter_full` / `enter_resume`).
This allows a user-space monitor to run guest code inside a restricted address range and intercept traps or configure S-mode fast filters without embedding guest ABI logic in the kernel.

For the underlying kernel mechanisms, see [Kernel Architecture](../kernel/architecture.md), [Memory Management](../kernel/memory.md), and [IPC, Waiting, and Time](../kernel/ipc.md).
For how core services use these primitives, see [Core System Services](../services/core.md).
