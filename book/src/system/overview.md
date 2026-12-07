# System Architecture and Support

Arona separates privileged hardware mechanisms from policy-heavy user-space services. Every layer communicates through explicit, statically typed interfaces.

## System Layering

```text
+-----------------------------------------------------------------------+
|  User-Space Services (components/)                                    |
|  init | devmgr | logger | fs | net (lwip) | linux compat              |
+-----------------------------------------------------------------------+
|  Native Runtime (components/runtime) & Shared ABI (abi)               |
|  Handle wrappers | IPC codecs | Syscall stubs | Allocator             |
+=======================================================================+
|  Privileged Kernel (kernel/src/) — Zero unsafe, Zero #[cfg]           |
|  syscall | task | thread | ipc | memory | io | restricted | boot      |
|  hardware/ (HAL traits, topology HardwareInfo, MemoryAccess, MmioAccess)|
+-----------------------------------------------------------------------+
|  Minimal TCB & Architecture Backend (arch/src/)                       |
|  lib.rs (arona_hardware registry) | boot | execution | paging | trap  |
|  memory | mmio | allocator | builtins | riscv64/ | loongarch64/       |
+-----------------------------------------------------------------------+
```

### Layer Responsibilities

- **`abi` (`abi/`)**: `#![no_std]`, `#![forbid(unsafe_code)]`. Defines `ObjectType`, `Rights`, `Handle`, syscall numbers/methods, register layouts, and IPC/process bootstrap structures shared between kernel and user space.
- **`kernel` (`kernel/`)**: `#![no_std]` with zero `unsafe` and zero conditional compilation in `kernel/src/`. Implements capability-checked syscalls, tasks, threads, scheduling, restricted mode, IPC, physical/virtual memory management, DMA/PCI resource delegation, and top-level boot (`boot/`).
- **`arch` (`arch/`)**: `#![no_std]`, `#![no_main]`. Implements the `kernel::hardware` traits for `riscv64` and `loongarch64`, registers backends via `declare_hardware!` into the `arona_hardware` linker section, provides the global heap adapter (`allocator.rs`) and compiler intrinsics (`builtins.rs`), and links the final kernel ELF.
- **`components/`**: User-space runtime (`components/runtime/`) and system services (`init`, `devmgr`, `logger`, `fs`, `net`, `linux`).

## Workspace Crates

| Crate | Directory | Role |
|---|---|---|
| `arona-abi` | `abi/` | Shared capability types, rights, methods, and wire formats |
| `arona-kernel` | `kernel/` | Target-independent kernel resource mechanisms and HAL traits |
| `arona-arch` | `arch/` | Architecture implementations, bare-metal boot, and kernel ELF |
| `arona-runtime` | `components/runtime/` | Native Rust user-space runtime and syscall wrappers |
| `arona-init` | `components/init/` | Root task: unpacks initramfs, starts and supervises services |
| `arona-devmgr` | `components/devmgr/` | User-space device manager, PCI/platform drivers, IRQ & DMA sessions |
| `arona-logger` | `components/logger/` | User-space log aggregation service |
| `arona-fs` | `components/fs/` | Filesystem service and client library |
| `arona-net` / `arona-lwip` | `components/net/` | Native networking service and lwIP C stack adapter |
| `arona-linux` | `components/linux/` | Linux ELF loader and ABI compatibility via Restricted Mode |
| `arona-testkit` | `testkit/` | Shared kernel/system test and benchmark suites |
| `xtask` | `xtask/` | Host build, packaging, QEMU runner, and book tooling |

## Architecture and Platform Support Matrix

| Feature | `riscv64` (`riscv64gc-unknown-none-elf`) | `loongarch64` (`loongarch64-unknown-none`) |
|---|---|---|
| **Target Platform** | QEMU `virt` | QEMU `virt` |
| **Boot Protocol** | Direct ELF entry with DTB | QEMU UEFI `SystemTable` (FDT + initrd) |
| **Paging Format** | Sv39 / Sv48 (4 KiB base pages, huge-page support) | 4-level page tables (4 KiB base pages) |
| **Interrupt Controller** | PLIC (external) + S-mode timer (`sstc` / SBI) | EIOINTC / PCH-PIC + CSR stable timer |
| **Early Console** | 16550 UART (polling MMIO) | 16550 UART (polling MMIO) |
| **VirtIO / PCI** | ECAM PCIe + VirtIO Block / Net / Entropy | ECAM PCIe + VirtIO Block / Net / Entropy |
| **Restricted Mode** | Supported (Linux x64/native-arch guest execution) | Supported |
| **SMP** | Single-hart bring-up (multi-hart topology parsed) | Single-core bring-up (multi-core topology parsed) |

See [Framekernel Architecture and Minimal TCB](../kernel/architecture.md) for how `arch` and `kernel` interact across the HAL boundary, and [Code Organization](../contributing/code-organization.md) for crate dependency details.
