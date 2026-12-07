# Tasks, Threads, Scheduling, and Restricted Mode

Arona separates resource ownership from execution.
A **Task** owns an address space, a capability handle table, and a list of user threads; a **Thread** is the schedulable unit of execution with its own kernel stack and register context.
On top of these two primitives, **Restricted Mode** lets a supervisor task execute a guest task's address space and register state directly on the calling thread, with an optional S-mode fast filter for high-frequency guest system calls.

## Tasks and Resource Ownership

`Task` (`kernel/src/task/mod.rs`) is a reference-counted handle (`HeapArc<TaskRecord>`) to a resource container.
Each `TaskRecord` holds a unique `id`, an atomic `space_root` physical address, a `live` flag, optional Restricted Mode fast-filter bindings (`fast_page` and 64 `fast_windows` slots), a `TaskData` lock (`state`, `exit_waiters`, `observers`), and a `TaskResources` box containing:

- `space: HeapArc<AddressSpace>` — the task's virtual address space (see [Memory Management](memory.md)).
- `handles: HandleTable` — the task's capability table.
- `threads: Option<Thread>` — intrusive singly-linked list of user threads belonging to this task.
- `creator: Option<Creator>` — the creating `Thread` or parent `Task` while the task is still in `Created`.

```mermaid
stateDiagram-v2
    [*] --> Created: "Task::new / create_child"
    Created --> Active: "First thread starts"
    Created --> Dying: "Task::terminate / parent dies"
    Active --> Dying: "Task::terminate / last thread exits"
    Dying --> Dead: "All threads stopped & resources reclaimed"
```

### Lifecycle and Cascading Termination

A task starts in `TaskState::Created`, transitions to `TaskState::Active` when its first thread starts (releasing its `creator` reference), and enters `TaskState::Dying(status)` when terminated or when its last remaining thread exits while `Active`.

`TaskRegistry` links all live tasks in ancestor-first order: child tasks are inserted immediately after their parent.
When `Task::terminate(status)` runs, a single pass over `TaskRegistry` marks the target task and every descendant whose parent is `Dying` as `Dying(status)` (`live = false`) and calls `scheduler::terminate` on all of their threads.
Once every thread of a `Dying` task has exited (`resources.threads.is_none()`), `reclaim_finished()` detaches the task from `TaskRegistry`, calls `crate::io::release_space(&resources.space)` to tear down any device MMIO mappings in that address space, switches away if the dying address space is currently active on the CPU, sets `space_root` to `INACTIVE_SPACE_ROOT`, drops `TaskResources` (closing all remaining handles), and invokes `thread::finish_task_exit` to transition to `TaskState::Dead(status)` and wake any exit waiters or `WAIT_MANY` / `Port` observers.

## Handle Table and Transactional Capability Transfer

`HandleTable` (`kernel/src/task/handle.rs`) maps 64-bit `Handle` values to `(Object, Rights)` pairs.
Each slot stores a 32-bit `generation` and a `SlotState` (`Vacant`, `Reserved`, `Occupied(HandleEntry)`, `Retired`).
A `Handle` packs `(generation << 32) | index` with a 1-based slot index (`Handle::CURRENT_THREAD = 0` is reserved for the calling thread).
Releasing a slot increments its generation; if `generation` reaches `u32::MAX`, the slot transitions to `Retired` so stale handles are never aliased.

`Object` and `ObjectReference` (`kernel/src/task/object.rs`) are generated from `abi::objects!` across all 17 `ObjectType` variants:

- `Memory` (`HeapArc<FrameAllocation>`) tracks open handle references separately from mapping/DMA references via `retain_handle` and `release_handle`.
- `Reply` and `Call` are single-use/non-duplicable (`try_clone` returns `Denied`; `Reply` cannot be transferred out of its owner via `transfer_out` or `prepare_transfer`).
- `Device` clones by incrementing an atomic grant credit count and revokes the underlying hardware grant when the last `Device` handle is dropped.

### Atomic Reservation and Rollback

Handle creation and capability transfer never leave partially published state:

- **`ReservedHandles`**: Before constructing objects (`Task::create_handles`) or dequeuing a channel message (`receive_deliver`), the kernel reserves the exact number of target slots (`SlotState::Reserved`). If object construction, memory copy, or validation fails, dropping `ReservedHandles` releases the reserved slots, and `PendingObjects` terminates any un-published `Task` or `Thread` objects.
- **`PreparedTransfer`**: Cross-task handle installation (`Task::install_handle`, permitted only while the target task is in `TaskState::Created`) acquires both `TaskRecord::resources` locks in ascending `TaskRecord::id` order and both `HandleTable` locks in ascending pointer address order. It validates `Rights::TRANSFER` and rights attenuation, checks for duplicate source handles, reserves target slots, and either publishes all entries on `commit()` or releases the reserved slots on `Drop`.

## Threads, Traps, and Lifecycle

`Thread` (`kernel/src/thread/mod.rs`) wraps `HeapArc<ThreadInner>` and is either `ThreadKind::Kernel { entry, argument }` or `ThreadKind::User(Task)`.
Each thread owns a 64 KiB `KernelStack` and an architecture-specific `Context`, and progresses through `ThreadState`: `Created` -> `Ready` <-> `Running` <-> `Blocked` -> `Dying(usize)` -> `Dead(usize)`.

### Trap Dispatch

Pure hardware-independent trap types live in `kernel/src/hardware/trap.rs`:

- `Trap { origin: TrapOrigin, pc: usize, event: TrapEvent }`
- `TrapOutcome`: `Resume`, `Return { status: usize, values: [usize; 2] }` (used only for `Syscall`, where the architecture layer writes return registers and advances to `successor`), and `Stop`.

`kernel/src/trap.rs::dispatch` is a thin entry point:
1. If `trap.origin == TrapOrigin::User`, it delegates to `thread::handle_trap(trap)`.
2. For kernel traps, `TimerInterrupt` calls `scheduler::timer_interrupt()` and `ExternalInterrupt` calls `crate::io::dispatch_interrupt()`. Any other kernel trap logs an error and returns `TrapOutcome::Stop`.

Inside `kernel/src/thread/user.rs::handle_trap`, user traps follow a fixed sequence:
1. If the current thread is already `ThreadState::Dying(status)`, clean up any active Restricted Mode state and call `scheduler::exit(status)`.
2. If the thread is currently executing in Restricted Mode, delegate to `handle_restricted`.
3. Otherwise, dispatch `TrapEvent::Syscall` to `crate::syscall::dispatch`, `TimerInterrupt` to `scheduler::timer_interrupt`, and `ExternalInterrupt` to `crate::trap::external_interrupt`. Unhandled user exceptions log a warning and exit the thread with `FAULT_STATUS` (`usize::MAX`).
4. Before returning to user mode, call `scheduler::preempt_if_requested()`, re-check `ThreadState::Dying`, and check `should_exit_restricted()`.

### Termination and Snapshots

`Thread::terminate(status)` rejects kernel threads and self-termination with `InvalidState` (a thread terminating itself via `thread::TERMINATE` schedules `scheduler::terminate`, which marks it `Dying` so it exits on trap return).
When `thread::TERMINATE` is called on another thread with a nonzero `snapshot_address`, the caller must hold `READ | WAIT` (`abi::thread::TERMINATE_SNAPSHOT_RIGHTS`). The kernel pins the output buffer, terminates the target, waits for full resource cleanup (`target.wait()`), and writes a 24-byte `abi::thread::Snapshot { lifecycle, status, cpu_ns }`.

## Scheduling and Intrusive Queues

Arona's scheduler (`kernel/src/thread/scheduler/mod.rs`) is a single-processor scheduler anchored by a `DISPATCHER` context on the boot stack.
Both `ReadyQueue` (`kernel/src/thread/ready.rs`) and `DeadlineQueue` (`kernel/src/thread/deadline.rs`) share an intrusive Left-Leaning Red-Black tree implementation (`kernel/src/thread/tree.rs`, `Tree<O: TreeOps>`).
Because tree nodes (`children: [Option<Thread>; 2]`, `red: bool`) are embedded directly inside `ThreadData`, enqueuing, dequeuing, and cancelling timers or ready threads require zero heap allocations.

### Scheduling Policies

`abi::thread::Scheduling` supports three policies:

| Policy | `priority` | Ordering / Quantum |
|---|---|---|
| `Fifo` | `1..=255` | Static priority; runs until blocked, yielded, or preempted by higher priority |
| `RoundRobin` | `1..=255` | Static priority; `ROUND_ROBIN_QUANTUM_NS` = 10 ms |
| `Fair` | `0` | CFS ordered by `(255, vruntime, sequence)`; default `weight = 1024` |

`ReadyQueue` orders all runnable threads by key `(255 - priority, vruntime_if_fair, sequence)`, so any real-time thread (`priority > 0`) strictly precedes all `Fair` threads.
CFS accounting (`kernel/src/thread/scheduler/fair.rs`) uses `LATENCY_NS = 6 ms`, `MIN_GRANULARITY_NS = 750 µs`, and `WAKEUP_GRANULARITY_NS = 1 ms`, clamping woken threads' `vruntime` to at least `min_vruntime - LATENCY_NS / 2`.

### Preemption, Timers, and Direct Switching

To avoid acquiring the scheduler lock on every system call return, `scheduler::sync_exit_check()` updates the `EXIT_CHECK_NEEDED` atomic flag whenever `preemption_requested` is set or a timer deadline is armed.
`arm_timer_at` programs the hardware timer to the earliest of:
- `deadlines.next_deadline()` (thread sleep / wait deadlines),
- `ipc::next_timer_deadline()` (armed `Timer` objects),
- `preemption_deadline`,
- `quantum_deadline` (CFS or Round-Robin slice expiration),
- `current.restricted_deadline()` (active Restricted Mode `ENTER` deadline).

Waiting and waking use the `Wait` / `Waker` / `Handoff` primitives in `kernel/src/thread/wait.rs`.
`prepare_wait()` increments the thread's `generation` and installs `WaitState`, preventing lost wakeups between releasing an object lock and calling `block()`.
When a thread suspends (`suspend_inner`) and another thread is runnable (including a `Handoff` target woken by an IPC send or reply), `execute_switch` activates the target's address space (`active_space_task` if attached to a guest) and performs a direct `ContextTarget::switch_from_current()`.
`scheduler::runnable_integral()` samples the time-weighted integral of runnable threads into `abi::system::RunnableIntegral` for the `SystemInfo` object.

## Restricted Mode and S-Mode Fast Filter

Restricted Mode (`kernel/src/restricted/mod.rs`) enables a supervisor task (such as a Linux compatibility runtime) to run a guest task directly on its own thread without IPC round-trips for every guest trap.

### Address Space Partitioning and Contexts

Guest tasks intended for Restricted Mode must have address space bounds ending at or below `RESTRICTED_END` (`0x30_0000_0000`), enforced by `Task::create_restricted`.
The supervisor window occupies `SUPERVISOR_BASE..SUPERVISOR_END` (`0x30_0000_0000..0x30_8000_0000`).

A `Restricted` object holds a guest `Task` reference, a `Context` for the guest's registers, an `active` flag, and `last_successor`.
On the supervisor thread, `ThreadData` tracks:
- `restricted_backup: Option<Context>` — saved supervisor register state while in Restricted Mode.
- `attached_guest: Option<Task>` — the guest task whose address space remains attached to the thread after exit, avoiding redundant page-table root switches across consecutive `ENTER` calls.
- `active_restricted: Option<ActiveRestricted>` — active session state (output address, supervisor slots, deadline, wake port flag).
- `wake_port: Option<(PortReference, HeapArc<AtomicBool>)>` — cached `Observer::RestrictedWake` registration so a non-empty `Port` triggers an immediate exit.

```mermaid
sequenceDiagram
    participant Sup as Supervisor Thread
    participant K as Kernel (Restricted)
    participant Guest as Guest Execution

    Sup->>K: Restricted::ENTER(flags, arg1, out, deadline, wake_port)
    K->>K: Save supervisor context to restricted_backup
    K->>Guest: Switch space to guest & swap_restricted_enter
    Guest-->>K: Trap (Syscall / PageFault / Exception)
    alt Fast-filter match (Syscall + fast_page)
        K->>Guest: Apply rule, write return register, resume guest
    else Forwarded trap or deadline/wake_port
        K->>K: Attach supervisor slots to guest space
        K->>Sup: Write RestrictedState & swap_restricted_exit
    end
```

`Restricted::ENTER` supports three entry modes:
- `ENTER_FULL (0)`: optionally loads `General` registers from `arg1` before entering.
- `ENTER_REPLY (1)`: writes `arg1` as the syscall return value at `last_successor` and resumes.
- `ENTER_RESUME (2)`: resumes guest execution without modifying registers.

On exit, `values[0]` packs the exit reason (`EXIT_TRAP = 0` or `EXIT_INTERRUPTED = 1`) ORed with `EXIT_ATTACHED (1 << 8)` if the supervisor window was attached into the guest space.
`values[1]` reports `RestrictedState::SIZE` (56-byte `TrapInfo` + 264-byte `General`) on trap exits, or `0` on interrupted exits.
The supervisor calls `Task::DETACH_RESTRICTED` to detach a borrowed guest space and restore its own address space.

### S-Mode Fast Filter

To avoid supervisor exits for common, self-contained guest syscalls, a supervisor with `Rights::MANAGE_RESTRICTED` can bind:
1. **A fast-filter page** (`Task::BIND_FAST_PAGE`) — a single 4 KiB `Memory` frame mapped into the kernel via `FrameAccessReference`. Its header holds `enabled`, `count` (up to `FAST_MAX_RULES = 32`), `cursor`, and `file_size`, followed by up to 32 6-word rules and a payload region starting at `FAST_PAYLOAD_OFFSET` (2048).
2. **Fast-filter data windows** (`Task::BIND_FAST_WINDOW`) — up to `FAST_MAX_WINDOWS = 64` `FastWindow` slots, each referencing a capability-checked `Memory` allocation, page offset, byte length, base file offset, writability, and `tag` (e.g., file descriptor).

When a guest syscall hits `handle_restricted`, `try_fast_filter` (`kernel/src/restricted/filter.rs`) scans the active rules for a matching syscall number and optional match flags (`FAST_FLAG_MATCH_ARG0`, `FAST_FLAG_EMPTY_CSTR_ARG1`, `FAST_FLAG_MATCH_ARG3`) and evaluates one of six actions directly in S-mode:

| Action | Behavior |
|---|---|
| `FAST_RULE_RETURN_CONST` | Returns a constant value `param1` |
| `FAST_RULE_WRITE_SINK` | Validates readable guest buffer `(arg1, arg2)` and returns `arg2` |
| `FAST_RULE_ZERO_SOURCE` | Zero-fills guest buffer `(arg1, arg2)` (up to `PAGE_SIZE`) and returns `arg2` |
| `FAST_RULE_COPY_OUT` | Copies up to 512 bytes from the fast page payload to guest `arguments[dst_arg]` |
| `FAST_RULE_CURSOR_SEEK` | Updates `FAST_HEADER_CURSOR` for `SEEK_SET` (0) or `SEEK_CUR` (1) |
| `FAST_RULE_WINDOW_IO` | Copies data between a matching `FastWindow` and guest memory, advancing the cursor unless `FAST_IO_EXPLICIT_OFFSET` is set |

If any check fails or no rule matches, the kernel falls through and exits to the supervisor with `EXIT_TRAP`.
