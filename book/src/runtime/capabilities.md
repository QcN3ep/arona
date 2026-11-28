# Using Kernel Capabilities

The runtime holds kernel objects and resources with Rust types.
An allocation handle can be handed to the mapping interface, an MMIO mapping can be handed to a device driver, and destruction ties cleanup such as closing handles and unmapping back into the object's lifetime.
The kernel checks permissions and state at each of these operations.

## Owning, Borrowing, and Checking Handles

`Handle<T>` owns a handle and calls CLOSE on destruction.
`BorrowedHandle<'a, T>` borrows an existing handle, and its lifetime is tied to the original owner.
`info` returns the object type and rights, and `try_clone(rights)` requests a new handle with reduced or identical rights.

An `AnyHandle` received from IPC also owns a handle.
A program can check `kind()` and then convert it to a concrete type through `downcast::<T>()`; if the type does not match, the original AnyHandle is returned.
Object type numbers remain integers in the generic container, so it can release a handle even when it has no typed wrapper for that object.
The converted handle retains the original rights.

```rust
use runtime::{AnyHandle, DeviceSet, Error, Handle};

fn read_device_catalog(
    handle: AnyHandle,
) -> Result<Handle<DeviceSet>, Error> {
    handle.downcast().map_err(|_| runtime::Error::Protocol)
}
```

This code expects to receive a device catalog and, on a successful match, obtains `Handle<DeviceSet>`.
When the type does not match, `downcast` returns the original handle; the example releases it along the error path and returns `Protocol`.

## Page Frames and Mapping

Task's `allocate` returns a FrameAllocation handle.
`read` and `write` access the allocation contents byte by byte, while `map` places it into an address space by page frame range.
The following writes a string into a one-page allocation, establishes a mapping, and then reads back the same backing data:

```rust
use runtime::{Rights, memory::Permissions};

fn mapped_bytes() -> Result<(), runtime::Error> {
    let task = runtime::process::task();
    let mut frames =
        task.allocate(1, Rights::READ_WRITE | Rights::MAP)?;
    frames.write(0, b"Arona")?;
    let mut mapping =
        task.map(&frames, 0, 1, None, Permissions::ReadWrite)?;
    let _range =
        mapping.range().ok_or(runtime::Error::Protocol)?;
    let mut bytes = [0; 5];
    frames.read(0, &mut bytes)?;
    mapping.unmap()?;
    Ok(())
}
```

`map` and `map_huge` use the same native MAP method. The latter selects leaf level one in the mapping mode.
Leaf level one uses `HUGE_PAGE_SIZE`. A mapping must satisfy that level's alignment and physical contiguity requirements.
Address bounds, `query`, and `query_next` use the ADDRESS_SPACE information topic.
Each result separates its range, permissions, and leaf level.

`Mapping` holds a borrow of the target Task and the virtual range.
Explicit `unmap` returns the result of unmapping, and destruction also attempts to unmap.
`protect` modifies mapping permissions, and `Reservation` holds a reserved range and performs UNRESERVE on release.
After the FrameAllocation handle is closed, an already-valid kernel mapping reference continues to keep the backing memory alive.
The end of the mapping and the release of allocation ownership together determine the final reclamation time.

## Threads and Task Control

The Task handle provides creating child Tasks, installing handles, termination, waiting, and address space operations.
`install` consumes the transferred Handle; on failure it returns the error together with the original Handle.

The Thread handle provides operations such as start, state, terminate, wait, and id.
`terminate_with_snapshot` waits for completed native cleanup and returns final status and CPU time in the same call, requiring `TERMINATE | READ | WAIT`.
`snapshot` reads lifecycle, exit status, and CPU nanoseconds together through `LIFECYCLE`, requiring `READ | WAIT`.
The `state`, `cpu_time_ns`, and `wait` convenience methods use this same snapshot and require both rights.
`weight` reads a thread's relative CPU share, and `set_weight` changes it.
The runtime reads monotonic time through its granted Clock. It sleeps with an empty wait and yields through the current Thread.
See [Program Runtime Environment](environment.md) for stack and result management of closure threads.

## Devices, MMIO, and DMA

DeviceSet supports enumeration, reading descriptions, and granting device groups.
Device's `map_mmio` returns `Mmio`, which provides register access with offset and width checks.
`InterruptBinding` holds borrows of a device and an Event, provides acknowledge and unbind, and handles unbinding on destruction.

`DmaMapping` and `DmaBuffer` hold the DMA range, bus address, and backing resources.
Programs read and write buffers through these wrappers, synchronize before and after submitting to a queue, and deactivate, unmap, and revoke according to object state.
The VirtIO driver in devmgr uses this layer to establish device queues and data buffers.

## Trap and Kernel Log

`trap_port` creates a trap receiving and resumption endpoint, and `bind_trap` binds a supervised Task.
Receiving from a `TrapPort` yields a `Trap` holding `TrapInfo`, the inline general-register snapshot, and a port token; floating-point registers are queried on demand when `TrapInfo::active_groups` reports `FLOAT_ACTIVE`.
`general_state` returns only the inline general registers; `state` and `load_floating` preserve initialized floating registers and leave never-used floating state absent.
Resumption methods (`resume`, `resume_registers`, `resume_and_wait`, requiring `SET_STATE`) take `&mut Trap` and retain the pending trap on failure; dropping an unresumed `Trap` cancels it on the port.
`resume_and_wait` carries supplied floating-point state through the same combined native exchange.
`trap::Receiver` duplicates a port with `READ | SET_STATE`, owns stable heap output storage, and binds it once for repeated receives and combined exchanges.
It requires `DUPLICATE` on the source handle and remains on its registering thread.
Returned traps own independent snapshots. Dropping the receiver unbinds its storage before freeing it; an unexpected unbind failure retains that storage.

KernelLog's `read` accepts a cursor and an output slice and returns an optional borrowed record.
The record text borrows the output slice; after the reader has processed this record, it reuses this storage and obtains the next record with a new cursor.

SystemInfo reports physical memory totals through its own handle. A Task handle grants neither global statistics nor random bytes.

## Random Bytes

`Handle<Entropy>::random` fills a buffer from the kernel ChaCha20 generator.
The firmware must supply at least 32 seed bytes through DTB `rng-seed`.
Without that seed, the call returns `InvalidState`, and services can use a devmgr RNG session.

## Error Handling

`runtime::Error::Kernel` contains the ABI error code, while `Error::Protocol` indicates that handoff or kernel-returned data does not conform to the wrapper's conventions.
Error returns also preserve resource ownership.
For example, a failed `install` returns the original Handle, and a failed `Trap::resume` leaves the `Trap` pending on `&mut self`, so the caller can continue processing the objects it holds.
