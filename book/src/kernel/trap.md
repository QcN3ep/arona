# Trap and Interrupts

When a program executes a system call, accesses a faulting address, or receives an interrupt, the processor transfers from the current code to the Trap entry.
The entry first saves the interrupted state, architecture code converts the hardware cause into a common `Trap`, and the kernel decides how to continue after handling the event.
This process also connects the kernel with the Linux compatibility service: calls from a supervised program are handed to the service through a TrapPort, and the original thread is resumed when done.

## Entry and State Saving

`hardware::TrapControl` provides the ability to install exception entries and update the privileged stack.
Installation specifies the stack range and the kernel handler function.
When dispatching a user thread, the execution path prepares the corresponding kernel stack and context for that thread.

RISC-V and LoongArch each save general-purpose registers and control state in the Trap frame.
Scalar floating-point state is stored separately in each execution context.
The processor retains an FPU owner across traps and context switches; a user thread that does not own the FPU resumes with floating point disabled.
Its first floating-point instruction traps, saves the previous owner's dirty state, and restores the current context before retrying the instruction.
RISC-V tracks writes through `sstatus.FS`; LoongArch conservatively treats an enabled user FPU as dirty because it has no equivalent dirty bit.
Reading `FLOAT` synchronizes a resident owner's state, and updating `FLOAT` revokes ownership so the next use restores the update.
Ownership is cleared before a context is freed.
On exit, floating point is enabled only for the resident owner, and the LR/SC reservation state is cleared.
The saved frame remains in the Trap handling path, and the common kernel accesses the information in it through unified events and user state.

## Common Events and Handling Results

`Trap` contains `origin`, `pc`, and `event`.
The origin is either Kernel or User; the main events are as follows:

| Event | Attached information |
|---|---|
| `Syscall` | Object handle, six argument words, PC after the call |
| `PageFault` | Faulting address and read, write, or execute type |
| `TimerInterrupt` | Timer interrupt |
| `ExternalInterrupt` | External device interrupt |
| `SoftwareInterrupt`, `OtherInterrupt` | Other interrupt categories |
| `IllegalInstruction` | Instruction word, when available |
| `OtherException` | Exception category and faulting address, when available |

There are three kinds of handling results, `TrapOutcome`:

| Result | Action of the architecture entry |
|---|---|
| `Resume` | Restore the saved execution state |
| `Return` | Write the status code and two result words, and resume at the address following the syscall |
| `Stop` | Stop this handling path |

`Return` is used for system calls.
Exception classification is done by the architecture layer, while call semantics and device resource handling are done by the common kernel.

## Kernel Dispatch

Kernel-origin timer interrupts enter the scheduler's time handling path.
External interrupts enter device interrupt dispatch.
Other kernel exceptions record the origin, PC, and event, then return `Stop`.

User-origin events enter the current thread's handling path.
Native system calls are handed to the object method dispatcher.
Timer and external interrupts use the same common interrupt handling mechanism.
A user exception terminates the faulting thread, while other threads continue to be managed by the Task and the scheduler.
Before resuming user execution, the handling path checks for preemption requests and thread termination state.

## Claiming and Completing External Interrupts

`InterruptController` initializes routing according to `HardwareInfo` and masks inputs during initialization.
RISC-V platforms use the PLIC, and LoongArch platforms use the corresponding external interrupt controller implementation.

An interrupt source is identified by the controller device identity and line together.
`claim` returns an `InterruptClaim`, and a claim is responsible for its own completion.
Normal handling calls `complete`; when a claim object is dropped directly, the input is masked first and then the claim is completed.
A user driver binds a device interrupt to an Event and bitmask.
When the interrupt arrives, the kernel records the pending state and notifies the event.
After the driver handles the device state, it calls ACK, and the device resource layer then unmasks the corresponding input.

Taking UART as an example, after the controller reports an interrupt, the kernel notifies the Event that the driver is waiting on.
devmgr is woken, reads the UART's interrupt cause and received data, and then acknowledges this round of notification.
The processor entry, interrupt controller, and device driver are connected in sequence by this path.

## Trap Forwarding and Resumption

A supervisor creates a TrapPort and binds a target Task to that port.
After binding, system calls, page faults, illegal instructions, and other exceptions form a `TrapInfo`, and the original thread is suspended.
The service receives a `TrapFrame` carrying a port-unique token, `TrapInfo`, and the suspended thread's `GENERAL` register snapshot directly from the port.
When a receiver is already waiting, publication hands the trap directly to that waiter's reserved slot, bypassing the intermediate queue.
The receiver still commits delivery only after copying the frame to user memory; a failed copy or abandoned wait returns a pending trap to the queue.
`READABLE` describes queued events, excluding traps reserved for a receiver.

Each delivered token corresponds to one suspension of a specific thread and carries its trap generation.
Its slot index and reuse generation provide direct lookup; completed slots are recycled without a delivered-token scan or another allocation.
Generation exhaustion retires a slot, and stale tokens cannot address its next occupant.
Additional register groups such as `FLOAT` are read on demand through `INFO` on the TrapPort using `{token, group_id}`, and updates are submitted via `RESUME` or combined with the next receive via `RESUME_WAIT`.
GENERAL and FLOAT use the layouts of the running ISA.
`TrapInfo::active_groups` uses the independent `GENERAL_ACTIVE` and `FLOAT_ACTIVE` flag bits.
GENERAL is always initialized; FLOAT becomes active after the thread first acquires the FPU or receives an explicit FLOAT update.
A supervisor can preserve unused floating state as architectural zeros without fetching it. Explicit FLOAT reads still return initialized zero registers before first use.
The kernel validates the complete update before changing any registers. A failed update preserves the delivered trap so it remains available for retry or cancellation.
The kernel verifies the address and execution conditions of the target state and wakes the corresponding thread.
For a syscall whose only changes are its result and successor PC, `REPLY(token, value)` updates RISC-V `x10` or LoongArch `$r4` and sets the PC to the successor recorded in `TrapInfo`.
It preserves every other general register and floating-point state, without copying or decoding a `GENERAL` record.
`REPLY_WAIT(token, value, output_address, deadline)` combines this reply with the next receive.
Both reply methods require a delivered syscall token; exceptions and interrupt notifications use `RESUME` or `RESUME_WAIT`.
Like `RESUME_WAIT`, `REPLY_WAIT` checks the output range before resuming and returns whether the old token was consumed in the second result word, including on receive failure.
Both combined operations can select the resumed waiting thread directly under the scheduler lock when its fair scheduling position allows, avoiding ready-tree insertion and removal.
Queued traps, expired deadlines, and polling still complete through their normal paths, waking any deferred recipient before returning.
When a delivered trap is dropped through `DROP` or its port closes, the kernel cancels the corresponding suspension and terminates the faulting thread.

One Linux system call can span multiple rounds of the service event loop.
After the compatibility service receives a trap, if it is waiting for a file or device result, it saves the trap together with the pending operation; when the I/O completes, it writes the return value and then resumes the thread.
While the program is suspended, the service continues to handle events from other threads.
The service tracks full register changes so ordinary syscall completion can use `REPLY` or `REPLY_WAIT`, while signal delivery, signal return, and syscall restart retain the appropriate register restoration path.

A thread's `INTERRUPT` operation also uses this mechanism.
A ready thread can be suspended and a notification published; the currently running user thread handles registered interrupt requests in the return path.
The Linux compatibility service uses this channel to take over the supervised program's Linux system calls and signal-related execution.
