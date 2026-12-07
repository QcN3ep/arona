# The Arona Book

Arona is a capability-based operating system written in Rust, targeting 64-bit RISC-V (`riscv64`) and LoongArch (`loongarch64`). Following the **framekernel** architecture introduced by [Asterinas](https://github.com/asterinas/asterinas), a small, architecture-isolated Trusted Computing Base (`arch`) encapsulates all `unsafe` hardware operations, while the privileged kernel (`kernel`) implements memory, execution, IPC, and I/O resource management in 100% safe, target-independent Rust (with zero `unsafe` and zero `#[cfg]` / `cfg!`).

User-space services run on top of a native capability ABI (`abi`) and runtime (`components/runtime`), providing device management, logging, filesystems, networking, and a Linux compatibility layer.

## How This Book Is Organized

| Section | Focus | Key Chapters |
|---|---|---|
| **Overview & Quick Start** | Toolchain setup, QEMU boot, system layers, and hardware support | [Getting Started](system/getting-started.md), [System Architecture and Support](system/overview.md) |
| **Architecture & Kernel** | Framekernel TCB, safety invariants, boot, memory, execution, IPC, ABI, I/O, and logging | [Framekernel Architecture and Minimal TCB](kernel/architecture.md), [Safety Boundaries](kernel/safety.md), [Boot and Hardware Discovery](kernel/boot.md), [Memory Management](kernel/memory.md), [Tasks, Threads, Scheduling, and Restricted Mode](kernel/execution.md), [IPC, Waiting, and Time](kernel/ipc.md), [Native ABI and System Calls](kernel/abi.md), [I/O Resource Delegation](kernel/io.md), [Kernel Logging and Entropy](kernel/logging.md) |
| **Runtime & System Services** | Native user-space runtime, `init`, `devmgr`, `fs`, `net`, and Linux compatibility | [Native Runtime and Programming Model](runtime/overview.md), [Core System Services](services/core.md), [Storage and Networking Services](services/storage-net.md), [Linux Compatibility Layer](services/linux.md) |
| **Tooling & Verification** | `xtask` CLI, QEMU/host test suites, and day-to-day workflows | [xtask Command Reference](tools/xtask.md), [Testing and Debugging](tools/testing.md), [Development Workflow](tools/workflow.md) |
| **Contributing** | Crate layout, static checks, and contribution rules | [Code Organization](contributing/code-organization.md), [Code Checks and Style](contributing/checks.md), [Contributing and Handbook Maintenance](contributing/guidelines.md) |

## Design Principles

- **Minimal Unsafe TCB**: Only `arch/` (plus `kernel/tests/` and specific runtime/C-adapter boundaries) uses `unsafe` or target conditionals. Every `unsafe` block carries an explicit `// SAFETY:` justification.
- **Zero-`unsafe`, Zero-`cfg` Kernel**: `kernel/src/` compiles identically for host tests and bare-metal targets, interacting with hardware exclusively through capability traits in `kernel/src/hardware/`.
- **Explicit Capability Delegation**: Tasks hold opaque `Handle`s with fine-grained `Rights`. Memory (`ObjectType::Memory`), I/O (`DeviceSet`, `Device`, `DmaDomain`), IPC (`Channel`, `Port`, `Event`, `Timer`), and execution (`Task`, `Thread`, `Restricted`) are all governed by capability checks.
- **Reproducible Verification**: Host unit/integration tests, QEMU full-system integration tests, `rustfmt`, `clippy`, and handbook builds are unified under `cargo` and `cargo xtask`.
