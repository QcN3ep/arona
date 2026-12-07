# 系统架构与支持矩阵

Arona 将特权级硬件机制与策略丰富的用户态服务解耦，各层之间通过显式、静态类型的接口通信。

## 系统分层

```text
+-----------------------------------------------------------------------+
|  用户态系统服务 (components/)                                         |
|  init | devmgr | logger | fs | net (lwip) | linux 兼容层              |
+-----------------------------------------------------------------------+
|  原生运行时 (components/runtime) 与共享 ABI (abi)                     |
|  Handle 封装 | IPC 编解码 | 系统调用桩 | 用户态分配器                 |
+=======================================================================+
|  特权级内核 (kernel/src/) — 零 unsafe、零 #[cfg]                      |
|  syscall | task | thread | ipc | memory | io | restricted | boot      |
|  hardware/（HAL Trait、HardwareInfo 拓扑、MemoryAccess、MmioAccess）  |
+-----------------------------------------------------------------------+
|  最小 TCB 与架构后端 (arch/src/)                                      |
|  lib.rs (arona_hardware 注册表) | boot | execution | paging | trap    |
|  memory | mmio | allocator | builtins | riscv64/ | loongarch64/       |
+-----------------------------------------------------------------------+
```

### 各层职责

- **`abi`（`abi/`）**：`#![no_std]`、`#![forbid(unsafe_code)]`。定义内核与用户态共享的 `ObjectType`、`Rights`、`Handle`、系统调用号与方法、寄存器组布局以及进程启动/IPC 交换格式。
- **`kernel`（`kernel/`）**：`#![no_std]`，`kernel/src/` 内零 `unsafe` 且零条件编译。实现带能力检查的系统调用、任务、线程、调度、受限模式、IPC、物理/虚拟内存管理、DMA/PCI 资源委托以及顶层启动引导（`boot/`）。
- **`arch`（`arch/`）**：`#![no_std]`、`#![no_main]`。为 `riscv64` 与 `loongarch64` 实现 `kernel::hardware` 中的硬件接口，通过 `declare_hardware!` 将后端能力注册到 `arona_hardware` 链接段，提供全局堆适配器（`allocator.rs`）和编译器内建内存函数（`builtins.rs`），并链接生成最终的内核 ELF。
- **`components/`**：用户态运行时（`components/runtime/`）与各项系统服务（`init`、`devmgr`、`logger`、`fs`、`net`、`linux`）。

## 工作区 Crate 一览

| Crate | 目录 | 职责 |
|---|---|---|
| `arona-abi` | `abi/` | 共享能力类型、权限掩码、方法编号与线格式 |
| `arona-kernel` | `kernel/` | 架构无关的内核资源机制与 HAL Trait 定义 |
| `arona-arch` | `arch/` | 架构具体实现、裸机启动与内核可执行文件 |
| `arona-runtime` | `components/runtime/` | 原生 Rust 用户态运行时与系统调用封装 |
| `arona-init` | `components/init/` | 根任务：解析 initramfs，启动并监控基础服务 |
| `arona-devmgr` | `components/devmgr/` | 用户态设备管理器、PCI/平台驱动、中断与 DMA 会话 |
| `arona-logger` | `components/logger/` | 用户态日志聚合服务 |
| `arona-fs` | `components/fs/` | 文件系统服务与客户端库 |
| `arona-net` / `arona-lwip` | `components/net/` | 原生网络服务与 lwIP C 协议栈适配层 |
| `arona-linux` | `components/linux/` | 基于受限模式的 Linux ELF 加载器与 ABI 兼容服务 |
| `arona-testkit` | `testkit/` | 共享内核与系统测试/基准测试套件 |
| `xtask` | `xtask/` | 宿主机编译、打包、QEMU 运行与手册构建工具 |

## 架构与平台支持矩阵

| 特性 | `riscv64` (`riscv64gc-unknown-none-elf`) | `loongarch64` (`loongarch64-unknown-none`) |
|---|---|---|
| **目标平台** | QEMU `virt` | QEMU `virt` |
| **引导协议** | 固件直接跳转 ELF 并传入 DTB | QEMU UEFI `SystemTable`（携带 FDT 与 initrd） |
| **分页格式** | Sv39 / Sv48（4 KiB 基础页，支持大页） | 4 级页表（4 KiB 基础页） |
| **中断控制器** | PLIC（外设中断）+ S 模式定时器（`sstc` / SBI） | EIOINTC / PCH-PIC + CSR 稳定定时器 |
| **早期控制台** | 16550 UART（轮询 MMIO） | 16550 UART（轮询 MMIO） |
| **VirtIO / PCI** | ECAM PCIe + VirtIO Block / Net / Entropy | ECAM PCIe + VirtIO Block / Net / Entropy |
| **受限模式** | 支持 | 支持 |
| **多核（SMP）** | 单核启动（已解析多核拓扑信息） | 单核启动（已解析多核拓扑信息） |

关于 `arch` 与 `kernel` 如何跨越 HAL 边界协作，请参阅 [框内核架构与最小 TCB](../kernel/architecture.md)；关于 Crate 间依赖关系，请参阅 [代码组织](../contributing/code-organization.md)。
