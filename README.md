# Arona

[简体中文](README.zh-CN.md)

[The Arona Book (EN)](https://qcn3ep.github.io/arona/) · [Arona Book (CN)](https://qcn3ep.github.io/arona/zh/)

Arona is a Rust operating system targeting 64-bit RISC-V (`riscv64`) and LoongArch (`loongarch64`).

Operating system design constantly balances three fundamental goals: **performance, security, and extensibility**. Traditional monolithic kernels excel at performance by keeping everything in a single privileged address space, but placing drivers, filesystems, network stacks, and compatibility layers together under one trust boundary limits both fault isolation and modular evolution.

Arona combines the **framekernel** model with a **modern microkernel** architecture to strike a stronger balance across all three dimensions:

- **Framekernel for kernel-level safety**: Inspired by [Asterinas](https://github.com/asterinas/asterinas), Arona confines all `unsafe` Rust, assembly, and direct hardware access to a minimal hardware layer (`arch/`). The kernel core (`kernel/`) is written entirely in safe, architecture-independent Rust—with zero `unsafe` and zero conditional compilation—keeping the memory-safety Trusted Computing Base (TCB) as small and auditable as possible.
- **Microkernel for system-wide security and extensibility**: The kernel itself focuses strictly on core mechanisms—memory management, thread scheduling, IPC, and hardware resource delegation—while device drivers, filesystems, networking, logging, and Linux compatibility run as unprivileged user-space services isolated by fine-grained capabilities. Faults stay contained, and services can evolve or be composed independently.
- **Modern microkernel techniques for competitive performance**: Moving services out of the kernel does not have to mean sacrificing performance. With lightweight capability IPC, scheduling handoff, kernel-enforced Restricted Mode, S-mode fast syscall filtering, and a dual-architecture vDSO, Arona cuts down context-switch and cross-boundary overhead on common paths to achieve performance comparable to monolithic kernels in general-purpose workloads.

Arona strives to build a general-purpose Rust operating system that balances **performance, security, and extensibility**.

## Quick Start

Build and boot in QEMU:

```sh
cargo xtask run riscv64 --release
cargo xtask run loongarch64 --release
```

Run QEMU integration tests:

```sh
cargo xtask test riscv64 --release
cargo xtask test loongarch64 --release
```

Build or preview the bilingual handbook locally (requires `mdbook` and `mdbook-admonish`):

```sh
cargo xtask book
cargo xtask book serve
cargo xtask book serve --zh
```

## License

Arona is dual-licensed under the [Mozilla Public License 2.0](LICENSES/MPL-2.0.txt) or the [GNU General Public License version 3.0 or later](LICENSES/GPL-3.0-or-later.txt), at your option.
