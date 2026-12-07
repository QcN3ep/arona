# Framekernel Architecture and Minimal TCB

Arona follows the **framekernel** model introduced by [Asterinas](https://github.com/asterinas/asterinas): all `unsafe` code and target-specific hardware instructions are confined to a small, auditable Trusted Computing Base (`arch`), while the privileged kernel (`kernel`) implements resource management, scheduling, IPC, and capability enforcement in 100% safe, architecture-independent Rust.

## Separation of `arch` and `kernel`

```text
+-------------------------------------------------------------------+
|  arona-kernel (kernel/src/)                                       |
|  - Zero unsafe code                                               |
|  - Zero #[cfg] / cfg! conditional compilation                     |
|  - Defines HAL traits in kernel/src/hardware/                     |
|  - Implements memory, task, thread, ipc, io, restricted, syscall  |
+-------------------------------------------------------------------+
                 ^  implements HAL traits & binds via
                 |  declare_hardware! (arona_hardware section)
+-------------------------------------------------------------------+
|  arona-arch (arch/src/)                                           |
|  - Minimal unsafe TCB + #[cfg(target_arch)]                       |
|  - Common backends: execution.rs, paging.rs, memory.rs, mmio.rs   |
|  - ISA backends: riscv64/ and loongarch64/                        |
|  - Entry point (_start), linker scripts, allocator, builtins      |
+-------------------------------------------------------------------+
```

Unlike a traditional monolithic kernel where `unsafe` and `#[cfg]` are scattered across subsystems, Arona enforces strict crate boundaries:

- **`kernel/src/`** contains **zero `unsafe`** blocks and **zero `#[cfg]` / `cfg!`** attributes. It compiles identically for `riscv64`, `loongarch64`, and the host test target.
- **`arch/src/`** depends on `kernel` (`arona-kernel`), implements the hardware capability traits defined in `kernel::hardware`, and produces the final bare-metal kernel ELF.

## Kernel Module Layout (`kernel/src/`)

| Module | Responsibility |
|---|---|
| `hardware/` | HAL traits (`Cpu`, `Execution`, `InterruptController`, `MemoryAccess`, `MmioAccess`, `Mmu`, `Timer`, `TrapControl`), `Slot<T>` binding slots, and `hardware/info/` topology types (`HardwareInfo`) |
| `boot/` | Pure top-level bootstrap: `dtb/` (FDT parsing), `initramfs/` (CPIO & ELF loading), kernel memory/trap/timer/scheduler bring-up, and `init` task creation |
| `memory/` | Physical buddy allocator & frame metadata (`phys/`), virtual address spaces & mappings (`virt/`), `Vmo`, direct map, paging, kernel heap, stacks, and `MemoryBuffer` |
| `task/` | `Task` lifecycle, `Object` enum, handle table (`HandleEntry`), and `Rights` enforcement |
| `thread/` | `Thread` state, fair scheduler (`scheduler/`), wait queues, deadlines, and user execution |
| `restricted/` | Restricted mode guest state and syscall filtering |
| `ipc/` | `Channel`, synchronous `Call` / `Reply`, `Event`, `Port`, `Timer`, and multi-object waiting |
| `io/` | `DeviceSet`, PCI catalog/apertures/interrupts (`pci/`), `DmaDomain`, and device references |
| `syscall/` | Native object method dispatch and capability validation |
| `trap.rs` | Architecture-neutral trap and exception dispatch |
| `logger/` | Kernel log ring buffer, `Sink` trait, and `KernelLog` object |
| `random.rs` | Kernel CSPRNG and `Entropy` source |

## Minimal TCB Layout (`arch/src/`)

`arch/src/` minimizes duplicated unsafe code by factoring cross-architecture logic into generic backends parameterized by small ISA traits:

| File / Directory | Role |
|---|---|
| `main.rs` | `#![no_main]` entry crate root and `#[panic_handler]` forwarding to `boot::panic` |
| `lib.rs` | Hardware binding registry (`arona_hardware` link section, `hardware::bind()`, `declare_hardware!`) |
| `allocator.rs` | `#[global_allocator]` routing Rust `alloc` requests to `kernel::memory::MemoryManager` |
| `builtins.rs` | Bare-metal `memcpy`, `memmove`, `memset`, `memcmp`, and `bcmp` intrinsics |
| `boot.rs` | Physical DTB wrapper (`dtb::from_raw`), `EarlyConsole`, `clear_bss()`, `kernel_image()`, and `enter()` |
| `memory.rs` | `ArchMemoryAccess` implementing `kernel::hardware::memory::MemoryAccess` |
| `mmio.rs` | `ArchMmio` implementing `kernel::hardware::mmio::MmioAccess`, plus polling 16550 `Uart` |
| `paging.rs` | `MmuBackend<F: Format>` implementing `Mmu`, `AsidState`, and `PAGE_TABLE_WINDOW` access |
| `trap.rs` | `EntryState`, `EmergencyStack`, and `EntryReason` shared by trap entry assembly |
| `execution.rs` | `ExecutionBackend<A: ExecutionArch>` implementing `Execution`, `SavedContext<F, C>`, and `FPU_OWNER` (zero `#[cfg(target_arch)]`) |
| `riscv64/` | RISC-V 64 ISA implementation (`boot/`, `cpu.rs`, `execution.rs`, `interrupt.rs`, `paging.rs`, `timer.rs`, `trap.rs`, `link.ld`) |
| `loongarch64/` | LoongArch 64 ISA implementation (`boot/`, `cpu.rs`, `execution.rs`, `interrupt.rs`, `paging.rs`, `timer.rs`, `trap.rs`, `link.ld`) |

## Hardware Capability Binding

`kernel` never calls into `arch` symbols directly. Instead, `kernel/src/hardware/` defines static one-time binding slots (`Slot<T>` backed by `spin::Once`):

| Capability | Trait in `kernel::hardware` | Accessor |
|---|---|---|
| CPU control & interrupts | `cpu::Cpu` | `hardware::cpu()` |
| MMU & page tables | `mmu::Mmu` | `hardware::mmu()` |
| Direct-mapped memory access | `memory::MemoryAccess` | `hardware::memory()` |
| MMIO register access | `mmio::MmioAccess` | `hardware::mmio::access()` |
| Context switch & registers | `execution::Execution` | `hardware::execution()` |
| Trap entry & stack | `trap::TrapControl` | `hardware::trap()` |
| Interrupt controller | `interrupt::InterruptController` | `hardware::interrupt_controller()` |
| Monotonic & deadline timer | `timer::Timer` | `hardware::timer()` |

In `arch`, each backend registers itself using `declare_hardware!`, which emits a function pointer into the `arona_hardware` linker section:

```rust
crate::declare_hardware!(
    static MEMORY_ACCESS: ArchMemoryAccess = ArchMemoryAccess => kernel::hardware::memory::bind
);
```

During early boot, `arch::boot::enter()` calls `crate::hardware::bind()`, iterating over `__start_arona_hardware..__stop_arona_hardware` to populate every `Slot` before transferring control to `kernel::boot_kernel()`. Because `kernel` depends only on these trait interfaces, host integration tests in `kernel/tests/` can bind mock hardware backends and test kernel subsystems directly on the host.
