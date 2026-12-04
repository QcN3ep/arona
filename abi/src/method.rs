// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Object call numbers, parameter counts, and handle rights.
//!
//! Methods execute synchronously. Only Channel SEND/RECEIVE/CALL, TrapPort
//! RECEIVE/RESUME_WAIT/REPLY_WAIT, Port WAIT, WAIT_MANY, and Thread TERMINATE with
//! a completion output may block. A deadline is
//! absolute monotonic nanoseconds: zero polls and u64::MAX waits indefinitely. Waiting thread
//! termination abandons the call. Unknown methods return Unsupported. Invalid
//! inputs return InvalidArgument, missing rights return Denied, and invalid
//! lifecycle states return InvalidState. Errors carry zero values except
//! BufferTooSmall, batch completion counts, and CALL/RESUME_WAIT/REPLY_WAIT submission flags.

use crate::{ObjectType, Rights};

macro_rules! methods {
    ($name:ident { $($(#[$meta:meta])* $method:ident = $number:literal => $right:ident ($($argument:ident),*);)* }) => {
        pub mod $name {
            use crate::Rights;
            $(
                $(#[$meta])*
                #[doc = concat!("Required handle rights: `", stringify!($right), "`.")]
                #[doc = concat!("Arguments: `", stringify!($($argument),*), "`. Unused registers must be zero.")]
                pub const $method: u64 = $number;
            )*
            pub(super) const fn required(method: u64) -> Option<Rights> {
                match method { $($method => Some(Rights::$right),)* _ => None }
            }
            pub(super) const fn argument_count(method: u64) -> Option<usize> {
                match method { $($method => Some((&[$(stringify!($argument)),*] as &[&str]).len()),)* _ => None }
            }
        }
    };
}
methods!(task {
    /// Returns a new allocation handle. Zero alignment allows scattered frames.
    /// Nonzero alignment requests contiguous frames. Failure retains no frames or handle.
    ALLOCATE = 16 => FRAME_ALLOCATE (frame_count, handle_rights, alignment);
    /// Maps an allocation range into the target Task.
    /// MapMode encodes access in bits 0..3 and the leaf level in bits 8..15.
    /// Levels zero and one select base pages and HUGE_PAGE_SIZE respectively.
    /// Other levels return InvalidArgument. Requested leaves require their own
    /// alignment and physical contiguity and never fall back to smaller pages.
    /// The allocation additionally requires MAP and the requested access rights.
    /// Success returns `[start, length]`; failure leaves the address space unchanged.
    MAP = 17 => MAP_MEMORY (allocation, frame_offset, frame_count, requested_address, mode);
    /// Removes the selected mapping range and releases its mapping references.
    /// Unmapped or invalid ranges fail without changing the remaining address space.
    UNMAP = 18 => MAP_MEMORY (start, length);
    /// Changes access permissions for the selected range.
    /// Device mappings retain their grant and accept their complete mapped range.
    /// Partial device ranges return Unsupported; access above the grant returns Denied.
    PROTECT = 19 => MAP_MEMORY (start, length, permissions);
    /// Reserves an aligned address range in the target Task.
    RESERVE = 20 => MAP_MEMORY (length, alignment, requested_address);
    /// Releases a reserved range. Existing mappings are not removed.
    UNRESERVE = 21 => MAP_MEMORY (start, length);
    /// Returns a new child Task handle. Requested creation rights cannot exceed
    /// the authority of the target handle. Failure publishes no child.
    CREATE = 24 => CREATE_TASK (handle_rights);
    /// Reads a 32-byte UserEntry and returns an unstarted Thread handle.
    /// The entry requires executable code and a writable aligned stack. Failure
    /// publishes no handle or registered thread. New threads have weight 1024.
    CREATE_THREAD = 25 => CREATE_THREAD (entry_address, handle_rights);
    /// Moves the source capability into the target Task with attenuated rights.
    /// Success returns the target handle. Failure leaves the source owned by the caller.
    INSTALL = 26 => INSTALL_HANDLE (source_handle, rights);
    /// Requests termination with exit_status. Resources are reclaimed after threads
    /// stop. WAIT_MANY and LIFECYCLE expose the completed exit.
    TERMINATE = 27 => TERMINATE (exit_status);
    /// Returns both ends of a new Channel. Failure publishes neither handle.
    CHANNEL = 29 => CREATE_CHANNEL (first_rights, second_rights);
    /// Returns an initially unsignaled Event handle. Failure publishes no handle.
    EVENT = 30 => CREATE_EVENT (handle_rights);
    /// Returns a disarmed Timer bound to the Event, which additionally requires
    /// SIGNAL. The mask must be nonzero. The Timer retains the Event reference.
    TIMER = 31 => CREATE_TIMER (event_handle, signal_mask, handle_rights);
    /// Returns an empty event Port handle. Failure publishes no handle.
    PORT = 36 => CREATE_EVENT (handle_rights);
    /// Copies bytes from the target Task to the caller and returns the copied length.
    /// Address and access failures return BadAddress. No capability is transferred.
    READ_MEMORY = 32 => READ_MEMORY (remote_address, local_address, length);
    /// Copies bytes from the caller to another Task and returns the copied length.
    /// Writing the calling Task is Denied. Address and access failures return BadAddress.
    WRITE_MEMORY = 33 => WRITE_MEMORY (remote_address, local_address, length);
    /// Returns an empty TrapPort owned by the target Task. A supervised Task
    /// cannot own a port. Failure publishes no handle.
    TRAP_PORT = 34 => SET_TRAP (handle_rights);
    /// Binds a created Task to a different Task's port before it owns ports or starts.
    /// Binding is single-use. Forwarded user events suspend the source thread.
    /// Failed delivery or a dropped trap terminates the source thread.
    /// Closing the last port owner terminates all Tasks still bound to it.
    SET_TRAP = 35 => SET_TRAP (port_handle);
    /// Compares and exchanges one aligned writable u32, returning [previous, exchanged].
    /// The calling Task is Denied. Expected and desired must fit in u32. A mismatch is successful with exchanged=0.
    ATOMIC_COMPARE_EXCHANGE = 40 => WRITE_MEMORY (address, expected, desired);
    /// Applies up to memory::MAX_BATCH fixed-address MapRequest records in order.
    /// Returns [completed, 0], including on error; earlier entries remain committed.
    /// The entire input is copied before any mapping changes.
    MAP_BATCH = 41 => MAP_MEMORY (requests_address, request_count);
    /// Applies up to memory::MAX_BATCH ProtectRequest records in order.
    /// Returns [completed, 0], including on error; earlier entries remain committed.
    /// The entire input is copied before any permission changes.
    PROTECT_BATCH = 42 => MAP_MEMORY (requests_address, request_count);
    /// Creates, initializes registers and scheduling, and starts a thread from
    /// one thread::SpawnThread record. Returns [handle, thread_id]. Failure
    /// publishes no handle, thread, or initialization writes. Up to
    /// thread::MAX_SPAWN_WORDS SpawnWord records initialize foreign Tasks before
    /// execution; each Task capability requires WRITE_MEMORY. Optional bad
    /// addresses are skipped; capability errors always fail.
    SPAWN_THREAD = 43 => CREATE_THREAD (request_address, words_address, words_count);
    /// Returns a new cloned allocation handle from a source allocation.
    /// The source requires READ rights. Zero alignment allows scattered frames.
    /// Nonzero alignment requests contiguous frames. Failure retains no frames or handle.
    CLONE_FRAMES = 44 => FRAME_ALLOCATE (source_allocation, source_offset, frame_count, handle_rights, alignment);
    /// Narrows the Task's address-space bounds before any mappings exist.
    RESTRICT_BOUNDS = 45 => MAP_MEMORY (start, end);
    /// Creates a Restricted execution context bound to the target Task.
    CREATE_RESTRICTED = 46 => CREATE_THREAD (handle_rights);
    /// Binds or unbinds (handle 0) a single-frame fast-filter page on the target Task.
    BIND_FAST_PAGE = 47 => SET_TRAP (allocation_handle);
    /// Detaches any borrowed guest address space from the calling thread and restores the caller's Task space.
    DETACH_RESTRICTED = 48 => SET_TRAP ();
    /// Binds or unbinds (allocation_handle == 0) a fast-filter data window slot on the target Task.
    /// slot_and_flags: bits 0..8 = slot (0..16, or 255 to unbind all when handle == 0), bit 8 = writable.
    BIND_FAST_WINDOW = 49 => SET_TRAP (slot_and_flags, allocation_handle, first_page, byte_len, base_offset);
});
methods!(memory {
    /// Copies bytes from the allocation to caller memory without changing ownership.
    READ = 17 => READ (offset, buffer_address, length);
    /// Copies caller bytes into the allocation without changing ownership.
    WRITE = 18 => WRITE (offset, buffer_address, length);
});

methods!(thread {
    /// Makes an unstarted thread runnable. Repeated starts return InvalidState.
    START = 17 => START ();
    /// Requests termination. A nonzero snapshot_address additionally requires
    /// thread::TERMINATE_SNAPSHOT_RIGHTS and waits for completed resource cleanup,
    /// then writes thread::Snapshot and returns its size. That form rejects the
    /// calling thread and validates output before requesting termination.
    /// Zero output preserves request-only behavior. Final status remains queryable.
    TERMINATE = 18 => TERMINATE (exit_status, snapshot_address);
    /// Yields the calling thread to other runnable threads. Other targets return Denied.
    YIELD = 21 => NONE ();
    /// Waits on distinct sources until one is ready or the deadline expires.
    /// Each target requires WAIT. Events consume selected signal bits; other
    /// sources remain ready until their contents or lifecycle change.
    /// Port and TrapPort are readable while their queues are nonempty. Empty waits
    /// require a zero items address: polling returns WouldBlock, finite deadlines
    /// return TimedOut, and an infinite wait lasts until termination.
    /// Count must not exceed the caller's handle count plus CURRENT_THREAD.
    WAIT_MANY = 24 => NONE (items_address, item_count, deadline);
    /// Writes register groups before START.
    /// Entries are register::WriteRequest records. The batch is applied atomically.
    SET_REGISTERS = 25 => SET_STATE (groups_address, groups_count);
    /// Suspends a supervised runnable thread and delivers Interrupted. A running
    /// thread receives it at the user return boundary. An unbound thread returns InvalidState.
    INTERRUPT = 26 => INTERRUPT ();
    /// Sets the relative CPU weight, accepting 1..=u32::MAX.
    /// The default weight is 1024. Failure preserves the previous weight.
    SET_SCHEDULING = 32 => SET_STATE (weight);
    /// Applies one encoded thread::Scheduling value atomically.
    SET_POLICY = 33 => SET_STATE (scheduling);
});

methods!(trap_port {
    /// Receives one TrapFrame, waiting up to deadline, and returns its byte size.
    /// Zero output_address selects the calling thread's retained buffer.
    /// Polling or timing out leaves queued events intact.
    RECEIVE = 16 => READ (output_address, deadline);
    /// Updates registers and resumes the delivered trap identified by token.
    /// A nonzero general_address writes one General record with zero group arguments;
    /// otherwise groups_address and groups_count supply register::WriteRequest records.
    /// Failure preserves the delivered trap.
    RESUME = 17 => SET_STATE (token, general_address, groups_address, groups_count);
    /// Resumes token and receives the next TrapFrame, returning `[TrapFrame::SIZE, 1]`.
    /// With zero groups_count, registers_address is an optional General record;
    /// otherwise it addresses register::WriteRequest records, applied atomically.
    /// Zero output_address selects the calling thread's retained buffer.
    /// Errors report whether token was resumed in the second return value.
    RESUME_WAIT = 18 => READ_SET_STATE (token, registers_address, output_address, deadline, groups_count);
    /// Cancels an unresumed delivered trap identified by token and terminates its thread.
    DROP = 19 => READ (token);
    /// Sets only a delivered syscall's return register and PC to its recorded successor,
    /// then resumes its thread. Other registers are preserved. Failure preserves token.
    REPLY = 20 => SET_STATE (token, value);
    /// Replies to a delivered syscall and waits for the next TrapFrame, returning
    /// `[TrapFrame::SIZE, 1]`. Zero output_address selects the retained buffer.
    /// Errors report whether token was consumed in the second return value.
    REPLY_WAIT = 21 => READ_SET_STATE (token, value, output_address, deadline);
    /// Binds resolved writable backing for one TrapFrame to the registering thread.
    /// Only the owning Task can bind. Backing remains retained across virtual unmap
    /// or replacement, until explicit unbind or port closure. An existing binding
    /// must be removed first. Zero address and length unbind idempotently.
    BUFFER = 22 => READ (address, length);
});

methods!(restricted {
    /// Enters Restricted Mode on the target Task using this execution state.
    /// Returns `[exit_flags, written_bytes]`.
    ENTER = 16 => READ_SET_STATE (flags, arg1, output_address, deadline, wake_port);
    /// Writes register groups atomically into this Restricted execution context.
    SET_REGISTERS = 17 => SET_STATE (groups_address, groups_count);
});
methods!(channel {
    /// Submits a message and transfers its capabilities when writable. Before
    /// submission, timeout or failure leaves the message and handles with the caller.
    SEND = 16 => WRITE (message_address, deadline);
    /// Receives a message and publishes up to max_handles capabilities. BufferTooSmall
    /// reports the needed handle count without consuming the message. Success returns [288, 0].
    RECEIVE = 17 => READ (output_address, max_handles, deadline);
    /// Submits a request and waits for its reply on the calling thread. Success returns
    /// [288, 1]. Errors other than BufferTooSmall report submission in the second value.
    /// After submission the transferred handles belong to the receiver, including on timeout.
    CALL = 18 => READ_WRITE (message_address, output_address, deadline);
    /// Submits a request and returns a Call handle for cancellation and waiting.
    /// Failure publishes no Call and leaves transferred capabilities with the caller.
    START_CALL = 19 => READ_WRITE (message_address);
    /// Replies on reply_handle (when nonzero) and receives the next message from this channel.
    /// Returns `[288, replied]` on success. Errors report reply submission in the second value;
    /// BufferTooSmall reports the needed handle count in the first value.
    REPLY_RECEIVE = 22 => READ_WRITE (reply_handle, reply_address, output_address, max_handles, deadline);
});
methods!(call {
    /// Copies an available reply and publishes its handles. WouldBlock leaves the Call
    /// pending. Success consumes the reply, and another receive returns InvalidState.
    RECEIVE = 16 => READ (output_address);
    /// Cancels an outstanding Call and invalidates its Reply. Completed calls return
    /// InvalidState. Cancellation does not recover capabilities already submitted.
    CANCEL = 17 => WRITE (); });
methods!(reply {
    /// Sends the reply and transfers its capabilities once. Success consumes the Reply.
    /// Failure before submission leaves the handles owned by the caller.
    SEND = 16 => WRITE (message_address); });
methods!(event {
    /// Sets nonzero signal bits and wakes matching waiters. WAIT_MANY and Port
    /// bindings consume observed bits. A closed Event returns Closed.
    SIGNAL = 16 => SIGNAL (signal_mask); });
methods!(port {
    /// Binds source_handle (requiring WAIT; Port targets are rejected) under
    /// nonzero key for nonzero valid conditions. Options accepts zero (persistent)
    /// or PORT_ONCE (auto-unbind on delivery). Rebinding an existing key replaces
    /// its source and conditions.
    BIND = 16 => WRITE (source_handle, key, conditions, options);
    /// Removes the binding and any queued packet for nonzero key, returning
    /// InvalidState when neither exists.
    UNBIND = 17 => WRITE (key);
    /// Queues or coalesces nonzero signals under nonzero key, waking one waiter.
    QUEUE = 18 => WRITE (key, signals);
    /// Dequeues up to capacity (1..=4096) PortPacket records, waiting up to
    /// deadline for the first packet, and returns `[packet_count, 0]`.
    WAIT = 19 => READ (output_address, capacity, deadline);
});
methods!(timer {
    /// Arms one notification at an absolute deadline; a past deadline signals
    /// immediately. u64::MAX is invalid. Rearming replaces the existing deadline.
    ARM = 16 => WRITE (deadline);
    /// Disarms the timer without clearing Event bits already delivered.
    CANCEL = 17 => WRITE (); });
methods!(kernel_log {
    /// Copies a complete log record from sequence and returns [bytes_written, 0].
    /// BufferTooSmall reports the next record size. Reading does not consume log records.
    READ = 16 => READ (sequence, output_address, capacity); });
methods!(entropy {
    /// Fills the output buffer from the seeded generator.
    /// Unseeded state returns InvalidState. Earlier bytes may be written if
    /// generation fails after a chunk has completed.
    GENERATE = 16 => READ (output_address, length);
});
methods!(device_set {
    /// Claims one resource group and returns its Device capability. Failure
    /// leaves ownership unchanged. Device queries are limited to this group.
    CLAIM_GROUP = 19 => RESOURCE_SPLIT (group_id, handle_rights);
});
methods!(device {
    /// Maps an authorized MMIO resource into the calling Task and returns [start, length].
    /// The mapping retains the grant and is invalidated when the grant is revoked.
    MAP = 16 => MAP (device_id, resource_index);
    /// Releases the authorized mapping identified by its start address.
    UNMAP = 17 => MAP (start);
    /// Binds an enumerated interrupt to a nonzero Event mask. The Event additionally
    /// requires SIGNAL. Busy reports an already bound source. Failure leaves no enabled route.
    BIND = 18 => DEVICE_CONTROL (device_id, interrupt_index, event_handle, signal_mask);
    /// Masks and removes the authorized interrupt binding and releases its Event.
    UNBIND = 19 => DEVICE_CONTROL (device_id, interrupt_index);
    /// Re-enables a pending authorized interrupt after the driver services it.
    ACK = 20 => IRQ_ACK (device_id, interrupt_index);
    /// Revokes device mappings, interrupt routes, and associated DMA authority.
    REVOKE = 21 => REVOKE ();
    /// Returns a quiesced DMA domain for an authorized device. Failure publishes no handle.
    CREATE_DMA = 22 => DEVICE_CONTROL (device_id, handle_rights);
});
methods!(dma {
    /// Pins a contiguous allocation range for the given direction and returns [bus, length].
    /// The allocation additionally requires DMA_MAP and direction-dependent access rights.
    MAP = 17 => DMA_MAP (allocation, frame_offset, frame_count, direction);
    /// Releases the mapping identified by its bus address. The domain must be Quiesced.
    UNMAP = 18 => DMA_MAP (bus_address);
    /// Moves a Quiesced domain to Active after its mappings are installed.
    RESUME = 19 => DEVICE_CONTROL ();
    /// Records the trusted driver declaration that DMA has stopped and in-flight
    /// requests are complete. The driver must satisfy this condition before calling.
    QUIESCE = 20 => DEVICE_CONTROL ();
    /// Revokes a Quiesced domain and releases its mappings. Active domains cannot
    /// be revoked without stopping DMA. Dropping an active domain stops the system.
    REVOKE = 21 => REVOKE ();
});

/// Queries `[topic, query_address, query_length, output_address, output_capacity]`.
///
/// Each topic declares its rights and fixed query and output forms. Topics with
/// register results require zero output address and capacity. Buffer results
/// return `[bytes_written, 0]`; insufficient capacity returns `BufferTooSmall`
/// with `[required_bytes, 0]` without changing the output or the object.
/// Unknown topics return `Unsupported`; malformed queries return
/// `InvalidArgument`, and missing topic rights return `Denied`.
/// Queries do not block or change the object's lifecycle.
pub const INFO: u64 = 0;
/// Closes the handle without requiring rights and returns zero values.
/// The last owned capability releases its object. CURRENT_THREAD cannot be closed.
pub const CLOSE: u64 = 1;
/// Creates a handle with the requested rights, requiring DUPLICATE.
/// Rights cannot exceed the source handle's rights. Failure publishes no handle.
/// Success returns `[new_handle, 0]` and preserves the source handle.
pub const DUPLICATE: u64 = 2;

pub const fn required_rights(kind: ObjectType, method: u64, topic: u64) -> Option<Rights> {
    match method {
        INFO => crate::info::required_rights(kind, topic),
        CLOSE => Some(Rights::NONE),
        DUPLICATE => Some(Rights::DUPLICATE),
        _ => match kind {
            ObjectType::Task => task::required(method),
            ObjectType::Thread => thread::required(method),
            ObjectType::FrameAllocation => memory::required(method),
            ObjectType::Channel => channel::required(method),
            ObjectType::Reply => reply::required(method),
            ObjectType::Call => call::required(method),
            ObjectType::Event => event::required(method),
            ObjectType::Timer => timer::required(method),
            ObjectType::DeviceSet => device_set::required(method),
            ObjectType::Device => device::required(method),
            ObjectType::KernelLog => kernel_log::required(method),
            ObjectType::DmaDomain => dma::required(method),
            ObjectType::TrapPort => trap_port::required(method),
            ObjectType::Restricted => restricted::required(method),
            ObjectType::Port => port::required(method),
            ObjectType::Entropy => entropy::required(method),
            ObjectType::Clock | ObjectType::SystemInfo => None,
        },
    }
}

/// Number of used parameter registers for a defined method.
pub const fn argument_count(kind: ObjectType, method: u64) -> Option<usize> {
    match method {
        INFO => Some(5),
        CLOSE => Some(0),
        DUPLICATE => Some(1),
        _ => match kind {
            ObjectType::Task => task::argument_count(method),
            ObjectType::Thread => thread::argument_count(method),
            ObjectType::FrameAllocation => memory::argument_count(method),
            ObjectType::Channel => channel::argument_count(method),
            ObjectType::Call => call::argument_count(method),
            ObjectType::Reply => reply::argument_count(method),
            ObjectType::Event => event::argument_count(method),
            ObjectType::Timer => timer::argument_count(method),
            ObjectType::KernelLog => kernel_log::argument_count(method),
            ObjectType::TrapPort => trap_port::argument_count(method),
            ObjectType::Restricted => restricted::argument_count(method),
            ObjectType::Port => port::argument_count(method),
            ObjectType::DeviceSet => device_set::argument_count(method),
            ObjectType::Device => device::argument_count(method),
            ObjectType::DmaDomain => dma::argument_count(method),
            ObjectType::Entropy => entropy::argument_count(method),
            ObjectType::Clock | ObjectType::SystemInfo => None,
        },
    }
}
