# IPC, Waiting, and Time

Arona provides capability-based inter-process communication built around five kernel objects: **Channel** (bounded message and capability queues), **Call** / **Reply** (tracked request-reply transactions), **Event** (64-bit signal masks), **Timer** (deadline-driven event signaling), and **Port** (persistent keyed event aggregation).
All blocking operations share a single monotonic nanosecond timebase and a unified deadline convention.

## Channels and Capability Transfer

`Channel` (`kernel/src/ipc/channel.rs`) is a bidirectional, bounded message pipe created in pairs via `Task::CHANNEL`.
Each direction (`side = 0` and `side = 1`) holds an independent FIFO queue with a fixed capacity of `CAPACITY = 32` messages.

A wire message (`abi::ipc::Message`, `Message::SIZE = 288` bytes) carries:
- `tag: u64` — application-defined message tag.
- `words: [u64; 8]` and `word_count` — up to `MESSAGE_WORDS = 8` 64-bit data words.
- `handles: [Option<HandleDescriptor>; 8]` and `handle_count` — up to `MESSAGE_HANDLES = 8` capability transfers, each specifying `{ handle, kind, rights }`.
- `has_reply: bool` — set by the kernel when a `Call` attaches a `Reply` capability at handle slot 0.

```mermaid
flowchart LR
    A["Endpoint 0<br/>(credits[0])"] -->|"direction[0] (cap 32)"| B["Endpoint 1<br/>(credits[1])"]
    B -->|"direction[1] (cap 32)"| A
```

### Send, Receive, and Cycle Prevention

- **`Channel::SEND`**: Requires `Rights::WRITE`. Before submission, a timeout or failure leaves both the message and all transferred handles owned by the caller. If the peer endpoint has closed (`credits[1 - side] == 0`), `SEND` returns `PeerClosed`.
- **`Channel::RECEIVE`**: Requires `Rights::READ` and a `max_handles` bound. If the front message contains more handles than `max_handles`, `RECEIVE` returns `BufferTooSmall` with `values = [required_handles, 0]` without consuming the message. On success, it reserves target handle slots via `ReservedHandles`, copies out the 288-byte `Message`, publishes the handles, and returns `[288, 0]`. If the peer is closed and the queue is empty, it returns `EndOfStream`.
- **Cyclic transfer rejection**: Before committing a transfer, `ChannelReference::check_transfer` performs a breadth-first search across all `Channel` handles being transferred and any `Channel` handles already queued inside them. If any path reaches the destination `ChannelState`, the transfer fails with `InvalidArgument` (`ChannelError::CyclicTransfer`).
- **Iterative cleanup**: When an endpoint closes, `ChannelState::discard` links the channel onto a global `CLEANUP` list and drains queued `HandleEntry` items iteratively rather than recursively, preventing kernel stack exhaustion on deeply nested channel drops.

## Request-Reply Transactions (`Call` and `Reply`)

To support structured client-server RPC without exposing raw reply channels, Arona pairs `Channel::CALL` and `Channel::START_CALL` with one-shot `Reply` and `Call` objects (`kernel/src/ipc/call.rs`, `kernel/src/ipc/reply.rs`).

| Operation | Behavior |
|---|---|
| `Channel::CALL` | Submits a request with an implicit `Reply` at handle index 0 (leaving up to 7 caller handles) and blocks until replied, timed out, or failed. Returns `[288, 1]` on success. |
| `Channel::START_CALL` | Submits the request non-blockingly and returns a `Call` handle (`ObjectType::Call`). |
| `Call::RECEIVE` | Non-blocking check for the reply on a `Call` handle; returns `[288, 0]` when ready or `WouldBlock` while `Pending`. |
| `Call::CANCEL` | Cancels an outstanding `Pending` call with `Cancelled` and invalidates its `Reply`. |
| `Reply::SEND` | Delivers the reply once, wakes the waiting caller via `Handoff`, and consumes the `Reply` handle. |

On `Channel::CALL` errors other than `BufferTooSmall`, `values[1]` indicates whether the request was committed (`1`) or not (`0`).
Once committed, transferred handles belong to the receiver even if the caller times out.
`Reply` and `Call` cannot be duplicated (`try_clone` returns `Denied`), and `Reply` cannot be transferred over another channel.
If the server drops the `Reply` handle without calling `Reply::SEND`, the pending `Call` fails with `ServerGone`.

## Events and Timers

`Event` (`kernel/src/ipc/event.rs`) holds a 64-bit `pending` signal bitmask.
`Event::SIGNAL` bitwise-ORs a nonzero `signal_mask` into `pending` and notifies all registered observers.
Waiting on an `Event` via `WAIT_MANY` or binding it to a `Port` is edge/consume-oriented: observing matching bits clears only those delivered bits (`pending &= !delivered`).

`EventState` also supports an internal `close_hook: Option<fn(&EventReference)>` invoked when the last `Event` handle closes.
The I/O subsystem uses this hook to mask and detach interrupt routes when a driver closes its IRQ event, keeping `kernel::ipc` decoupled from `kernel::io`.
Closing an `Event` also automatically disarms any `Timer` bound to it.

`Timer` (`kernel/src/ipc/timer.rs`) is created via `Task::TIMER(event_handle, signal_mask, rights)` (requiring `Rights::SIGNAL` on the `Event` and a nonzero `signal_mask`) and moves through `Disarmed`, `Armed(deadline_ns)`, `Fired`, and `Closed`:
- `Timer::ARM(deadline_ns)` rejects `u64::MAX` (`InvalidArgument`). If `deadline_ns` is already in the past, the timer transitions immediately to `Fired` and signals the bound `Event`; otherwise it inserts into the sorted `TIMERS` list and calls `scheduler::refresh_timer()`. Rearming replaces any previous deadline.
- `Timer::CANCEL()` disarms the timer without clearing bits already delivered to the `Event`.

## Multi-Object Waiting (`WAIT_MANY`)

`Thread::WAIT_MANY(items_address, item_count, deadline)` (`kernel/src/ipc/wait.rs`) waits on an array of `abi::ipc::WaitItem { handle, conditions }` (16 bytes each) until at least one source satisfies its requested conditions or the deadline expires.
Returns `[index, ready_bits]`.

| Object Type | Supported Conditions |
|---|---|
| `Channel` | `READABLE (1)`, `WRITABLE (2)`, `PEER_CLOSED (4)` |
| `Call` | `READABLE (1)` |
| `Port` | `READABLE (1)` |
| `Event` | Any nonzero 64-bit mask |
| `Task` | `EXITED (1)` |
| `Thread` | `DEAD (1)` |

An empty wait (`item_count == 0`, requiring `items_address == 0`) polls (`WouldBlock` for `deadline == 0`), sleeps until a finite `deadline` (`TimedOut`), or blocks indefinitely until thread termination (`deadline == u64::MAX`).

`WAIT_MANY` enforces that all items resolve to distinct underlying objects (returning `InvalidArgument` on duplicates) using an open-addressed table for up to 256 items and heapsort beyond that.
To keep large waits preemptible, `checkpoint` yields every `WAIT_BATCH = 128` items during resolution, polling, and observer registration.
When blocking, `notify_selection` uses `selection.waker.wake()` as the atomic commit point so that at most one waking source consumes `Event` bits and records the winning `(index, ready)` result.

## Ports

`Port` (`kernel/src/ipc/port.rs`) provides persistent, keyed event aggregation for event loops (`ObjectType::Port`).
Instead of re-registering an array on every iteration like `WAIT_MANY`, a thread binds sources once and dequeues `abi::ipc::PortPacket { key, signals }` (16 bytes each):

- `Port::BIND(source_handle, key, conditions, options)`: Binds any waitable handle (requiring `Rights::WAIT`; `Port` targets are rejected) under a nonzero `key` for nonzero `conditions`. `options` accepts `0` (persistent) or `PORT_ONCE (1)` (automatically unbinds on first delivery). Rebinding an existing `key` replaces its source and conditions.
- `Port::UNBIND(key)`: Removes the binding and any queued packet for `key` (`InvalidState` if neither exists).
- `Port::QUEUE(key, signals)`: Manually queues or coalesces (`|=`) nonzero `signals` under nonzero `key`, waking one waiter.
- `Port::WAIT(output_address, capacity, deadline)`: Dequeues up to `capacity` (`1..=4096`) packets, blocking up to `deadline` for the first packet, and returns `[packet_count, 0]`.

Coalescing is per-key: if a packet for `key` is already queued, new signals are bitwise-ORed into it without growing the queue.
A `Port` itself is waitable for `READABLE` (non-empty queue) via `WAIT_MANY` or `Restricted::ENTER`'s `wake_port` parameter.

## Time and Deadlines

All deadlines in Arona (`Channel::SEND`, `Channel::RECEIVE`, `Channel::CALL`, `Port::WAIT`, `Thread::WAIT_MANY`, `Restricted::ENTER`, and `Timer::ARM`) use a single monotonic nanosecond timebase (`hardware::timer().now_ns()`):

| Deadline Value | Semantics |
|---|---|
| `0` | Non-blocking poll; returns `WouldBlock` immediately if not ready |
| `u64::MAX` | Wait indefinitely (invalid for `Timer::ARM`) |
| Any other `u64` | Absolute monotonic nanosecond deadline; returns `TimedOut` once `now >= deadline` |

User programs read the monotonic clock through the `Clock` capability (`ObjectType::Clock`) via `INFO`:
- `abi::info::clock::MONOTONIC`: Returns `[monotonic_ns, 0]`.
- `abi::info::clock::CALIBRATION`: Returns `[frequency_hz, base_ticks]` for direct user-space monotonic conversion, or `[0, 0]` when unavailable.
