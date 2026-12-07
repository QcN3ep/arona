# Safety Boundaries

In a framekernel, memory safety and privilege isolation depend on **where** `unsafe` is permitted and **what invariants** safe kernel code must uphold when calling into the HAL.

## Source-Level Restrictions

Workspace lints and repository checks enforce strict boundaries by directory:

| Scope | `unsafe` | `#[cfg]` / `cfg!` | Rationale |
|---|---|---|---|
| `kernel/src/` | Forbidden | Forbidden | Core resource mechanisms must be 100% safe, target-independent Rust |
| `kernel/tests/` | Allowed | Forbidden | Host tests implement mock HAL traits that have `# Safety` preconditions |
| `arch/src/` | Allowed | Allowed | Minimal TCB encapsulating hardware registers, assembly, and raw pointers |
| `abi/`, `testkit/` | Forbidden | Forbidden | Shared wire formats and test cases remain pure safe Rust |
| `components/runtime/` | Allowed | Allowed | Syscall instructions, TLS, and user-space entry stubs |
| `components/net/lwip/` | C adapter only | Platform selection only | Isolates lwIP C FFI behind a safe Rust socket API |
| Other `components/` | Forbidden | Forbidden | System services operate exclusively through safe runtime wrappers |

Workspace `Cargo.toml` lints also set:
- `unsafe_op_in_unsafe_fn = "deny"`
- `clippy::undocumented_unsafe_blocks = "deny"` (every `unsafe` block requires `// SAFETY: ...`)
- `clippy::missing_safety_doc = "deny"` (every `unsafe fn` and `unsafe trait` requires `# Safety`)

## Core Kernel–HAL Invariants

Even though `kernel/src/` contains no `unsafe` blocks, safe kernel code is responsible for satisfying the `# Safety` contracts documented on `kernel::hardware` traits and `MemoryManager` / `AddressSpace`:

### 1. Single-Bind Hardware Slots

Every `Slot<T>` in `kernel/src/hardware/` may be bound at most once (`BindError::AlreadyBound` on duplicates) and must be bound before any kernel subsystem accesses it. `arch::boot::enter()` runs `crate::hardware::bind()` before `kernel::boot_kernel()`.

### 2. Interrupt-Disabled Execution Environment

`Cpu::disable_interrupts` and `InterruptGuard` establish a local interrupt-disabled critical section on the current processor:
- `Cpu` operations never block on locks or allocate memory.
- `TrapControl::install` and `TrapControl::set_stack` must run with interrupts disabled, supplying an exclusive, resident, kernel-writable stack with at least `frame_size + STACK_HEADROOM` bytes.
- `Execution::switch`, `switch_current`, and `restore` require local interrupts disabled, no locks held across the switch, and both `ContextStorage` allocations and kernel stacks to remain alive until the switch completes.

### 3. Trap Reentrancy and Emergency Stack

`arch/src/trap.rs` maintains `EntryState` per processor with an `active` state machine:
- `0`: outside trap entry (normal user or idle/kernel execution).
- `1`: normal trap handling on the thread's kernel stack.
- `2`: emergency handling on `EmergencyStack` (16 KiB); a nested exception while `active == 2` halts immediately rather than corrupting stack state.

Trap handlers must execute in bounded time without unwinding or re-enabling interrupts while `EntryState` is active.

### 4. Lazy FPU Ownership

`arch/src/execution.rs` tracks the current scalar FPU owner in `FPU_OWNER` (storing the stable address of the owning `FloatingState`). Before reading or overwriting registers, switching restricted mode, or retiring a `ContextStorage` (`retire_context`), `Execution` flushes dirty FPU state and clears `FPU_OWNER` so no dangling pointer can ever be dereferenced.

### 5. Physical Access Window and Direct Map W^X

Before the direct map is active—or when accessing frames outside it—`arch/src/paging.rs` maps one physical frame at a time into `PAGE_TABLE_WINDOW` under `MEMORY_ACCESS_LOCK`, unmapping and invalidating the TLB entry via `WindowGuard` on drop.

Once `DirectMap` is active:
- Executable frames must not simultaneously be writable in the direct map.
- `FrameMetadata` tracks active `Mapping`, `Dma`, and `Temporary` references along with `Read`, `Write`, and `Execute` access counts (`DUAL_WX_FRAMES`).
- `MemoryManager::reserve_access` dynamically toggles direct-map writability (`DirectMap::set_writable`) and synchronizes instruction caches (`Mmu::synchronize_frame`) before granting execute access.

### 6. RAII Resource Lifetimes

Physical frames, DMA mappings, and external interrupts use RAII guards so failure paths cannot leak hardware state:
- `OwnedFrames` / `Vmo` keep frames alive until the owner and all `FrameAllocationReference` / `FrameAccessReference` / `ReservedRangeReference` guards drop.
- `InterruptClaim` in `kernel/src/hardware/interrupt.rs` masks and completes an external interrupt automatically on drop if `complete()` was not explicitly called.
- `AddressSpace` and `PageTable` require that all processors switch away from an address space and flush TLB entries before its page tables are dropped.

For the rules governing code reviews and `# Safety` documentation, see [Code Checks and Style](../contributing/checks.md) and [Contributing and Handbook Maintenance](../contributing/guidelines.md).
