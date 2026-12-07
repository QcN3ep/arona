# Code Organization

Arona separates its codebase into layered crates with strict dependency and trust boundaries.
From the bottom up, `abi` defines shared types and system call conventions, `kernel` implements hardware-independent resource mechanisms without `unsafe`, and `arch` provides the minimal hardware TCB and produces the kernel ELF.
User-space programs build on `components/runtime` and system services in `components/`.

## Workspace Members

| Directory | Cargo Package | Responsibility |
|---|---|---|
| `abi/` | `arona-abi` | `#![forbid(unsafe_code)]` shared types, handles, rights, object methods, and trap/register layouts |
| `kernel/` | `arona-kernel` | Privileged, `unsafe`-free kernel mechanisms and hardware interface traits/contracts |
| `arch/` | `arona-arch` | Minimal TCB hardware implementations (`riscv64`, `loongarch64`), boot entry, and kernel ELF |
| `testkit/` | `arona-testkit` | Portable kernel integration and performance scenarios |
| `testkit/core/` | `arona-testkit-core` | Test/perf descriptors, `Perf::iter` intervals, and user-space test runner |
| `testkit/macros/` | `arona-testkit-macros` | `#[ktest]` and `#[kperf]` attribute macros |
| `components/runtime/` | `arona-runtime` | Native Rust user-space runtime, allocator, and kernel call wrappers |
| `components/init/` | `arona-init` | Initial Task: starts core services and supervises configured applications |
| `components/devmgr/` | `arona-devmgr` | Device discovery, VirtIO/UART/RTC/RNG/power drivers, and device sessions |
| `components/logger/` | `arona-logger` | User-space logging service and client library |
| `components/fs/` | `arona-fs` | Filesystem service, VFS namespace, tmpfs, hugepages, fat32, ext4, and client library |
| `components/linux/` | `arona-linux` | Linux ELF loader, restricted-mode syscall/VFS/signal compatibility service |
| `components/net/` | `arona-net` | Native socket client library and network service |
| `components/net/lwip/` | `arona-lwip` | Vendored lwIP C stack and safe Rust FFI adapter |
| `xtask/` | `xtask` | Host build, CPIO packaging, check, QEMU test, perf, and handbook CLI |

Several crates expose short Rust library names (for example, `arona-kernel` is imported as `kernel`, and `arona-runtime` as `runtime`), while Cargo `-p` flags always take the package name.

## Core Layering (`abi/`, `kernel/`, `arch/`)

- **`abi/src/`**: `#![no_std]` and `#![forbid(unsafe_code)]`. Contains `device`, `dma`, `handle`, `info`, `ipc`, `logger`, `memory`, `method`, `object`, `process`, `register`, `restricted`, `status`, `system`, `thread`, and `trap`. Both `kernel` and `runtime` depend on `abi`.
- **`kernel/src/`**: `#![no_std]`, zero `unsafe`, and zero conditional compilation (`#[cfg]` / `cfg!`). Organized into:
  - `boot/` (`dtb/`, `initramfs/`, `memory.rs`, `program.rs`): DTB parsing, boot info, and initial Task loading
  - `hardware/` (`cpu.rs`, `execution.rs`, `info/`, `interrupt.rs`, `memory.rs`, `mmio.rs`, `mmu.rs`, `timer.rs`, `trap.rs`): hardware capability traits and descriptors bound by `arch`
  - `io/` (`dma.rs`, `pci/`, `reference.rs`): device resource authorization, PCI config/apertures, and DMA lifecycle
  - `ipc/` (`call.rs`, `channel.rs`, `event.rs`, `port.rs`, `reply.rs`, `timer.rs`, `wait.rs`): capability IPC and multi-object waiting
  - `logger/` (`buffer.rs`): kernel log ring buffer and sink
  - `memory/` (`buffer.rs`, `direct_map.rs`, `heap.rs`, `paging.rs`, `phys/`, `stack.rs`, `virt/`, `vmo.rs`): buddy allocator, virtual address spaces, and VMOs
  - `restricted/` (`filter.rs`): restricted-mode syscall filtering
  - `syscall/`: native object method permission checks and dispatch
  - `task/` (`handle.rs`, `ipc.rs`, `memory.rs`, `object.rs`): Task lifecycle and handle tables
  - `thread/` (`deadline.rs`, `ready.rs`, `scheduler/`, `tree.rs`, `user.rs`, `wait.rs`): threads, fair scheduling, and user execution
  - `random.rs` and `trap.rs`: kernel entropy and trap dispatch
- **`arch/src/`**: Minimal Trusted Computing Base (TCB). Common hardware wrappers (`allocator.rs`, `boot.rs`, `builtins.rs`, `execution.rs`, `memory.rs`, `mmio.rs`, `paging.rs`, `trap.rs`, plus `hardware::bind()` / `declare_hardware!` in `lib.rs` and `main.rs`) sit alongside architecture-specific modules in `arch/src/riscv64/` and `arch/src/loongarch64/` (`boot/`, `cpu.rs`, `execution.rs`, `interrupt.rs`, `paging.rs`, `timer.rs`, `trap.rs`, and `link.ld`).

See [Framekernel Architecture and Minimal TCB](../kernel/architecture.md) and [Safety Boundaries](../kernel/safety.md) for the design rationale.

## User-Space Runtime and Services (`components/`)

`components/runtime/` provides the bare-metal entry, heap, synchronization, and safe wrappers over `abi` syscalls.
Service crates (`devmgr`, `logger`, `fs`, `linux`, `net`) follow a client-and-service split: other crates link the client library to issue IPC requests, while the binary runs in its own Task.
`components/net/lwip/` isolates the C build (`build.rs`), OS callbacks, and FFI pointers behind a safe Rust interface used only by the `net` service binary.

## Tests, Build Configuration, and Handbook

- Host integration tests live in each crate's `tests/` directory, mirroring its `src/` structure.
- Bare-metal kernel tests live in `arch/tests/` and `testkit/src/`.
- Root `Cargo.toml` defines workspace members, Rust 2024 edition, shared lints, and `panic = "abort"` profiles.
- `Cargo.lock` pins dependencies; `rust-toolchain.toml` pins the nightly toolchain; `.cargo/config.toml` defines `cargo xtask` and LoongArch flags; `clippy.toml`, `rustfmt.toml`, and `REUSE.toml` govern lints, formatting, and licensing.
- The bilingual handbook lives in `book/src/` (English) and `book/zh/src/` (Chinese).
