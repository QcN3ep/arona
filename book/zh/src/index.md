# Arona 手册

Arona 是一个使用 Rust 编写的基于能力（Capability-based）的操作系统，面向 64 位 RISC-V（`riscv64`）和 LoongArch（`loongarch64`）架构。系统借鉴了 [Asterinas](https://github.com/asterinas/asterinas) 提出的**框内核（Framekernel）**架构：体积极小、按架构隔离的可信计算基（`arch`）封装全部 `unsafe` 硬件操作；特权级内核（`kernel`）则完全使用安全、与目标架构无关的 Rust 实现内存、执行、IPC 与 I/O 资源管理（遵循零 `unsafe` 与零 `#[cfg]` / `cfg!` 约束）。

用户态系统服务构建在原生能力 ABI（`abi`）与运行时（`components/runtime`）之上，提供设备管理、日志、文件系统、网络协议栈以及 Linux 兼容层。

## 手册导览

| 部分 | 内容重点 | 章节链接 |
|---|---|---|
| **概览与快速开始** | 工具链配置、QEMU 启动、系统分层与硬件支持矩阵 | [快速开始](system/getting-started.md)、[系统架构与支持矩阵](system/overview.md) |
| **架构与内核** | 框内核 TCB、安全边界、启动引导、内存、调度、IPC、ABI、I/O 与日志 | [框内核架构与最小 TCB](kernel/architecture.md)、[安全边界与不变量](kernel/safety.md)、[启动引导与硬件发现](kernel/boot.md)、[内存管理](kernel/memory.md)、[任务、线程、调度与受限模式](kernel/execution.md)、[IPC、等待与时间](kernel/ipc.md)、[原生 ABI 与系统调用](kernel/abi.md)、[I/O 资源能力托管](kernel/io.md)、[内核日志与熵池](kernel/logging.md) |
| **用户态运行时与系统服务** | 原生运行时、`init`、`devmgr`、`fs`、`net` 与 Linux 兼容层 | [原生运行时与编程模型](runtime/overview.md)、[核心系统服务](services/core.md)、[存储与网络服务](services/storage-net.md)、[Linux 兼容层](services/linux.md) |
| **开发工具与验证** | `xtask` 工具命令、QEMU/宿主机测试与日常开发流 | [xtask 命令参考](tools/xtask.md)、[测试与调试](tools/testing.md)、[开发工作流](tools/workflow.md) |
| **参与贡献** | Crate 职责划分、静态检查与贡献规范 | [代码组织](contributing/code-organization.md)、[代码检查与规范](contributing/checks.md)、[贡献与手册维护指南](contributing/guidelines.md) |

## 核心设计原则

- **最小化非安全 TCB**：仅 `arch/`（以及 `kernel/tests/` 和运行时/C 适配层等受限边界）允许使用 `unsafe` 与条件编译。每一处 `unsafe` 块都必须附带明确的 `// SAFETY:` 论证。
- **零 `unsafe`、零 `cfg` 内核**：`kernel/src/` 在宿主机测试与裸机目标上使用完全一致的源码编译，仅通过 `kernel/src/hardware/` 中的硬件抽象 Trait 与底层交互。
- **显式能力委托**：任务通过带有细粒度 `Rights` 掩码的不透明 `Handle` 持有资源。内存（`ObjectType::Memory`）、I/O（`DeviceSet`、`Device`、`DmaDomain`）、IPC（`Channel`、`Port`、`Event`、`Timer`）及执行对象（`Task`、`Thread`、`Restricted`）均受能力检查约束。
- **可复现验证**：宿主机集成测试、QEMU 全系统集成测试、`rustfmt`、`clippy` 与手册构建均统一由 `cargo` 与 `cargo xtask` 驱动。
