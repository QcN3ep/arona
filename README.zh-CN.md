# Arona

[README EN](README.md)

[Arona Book (CN)](https://qcn3ep.github.io/arona/zh/) · [The Arona Book (EN)](https://qcn3ep.github.io/arona/)

Arona 是一个使用 Rust 编写的操作系统，面向 64 位 RISC-V（`riscv64`）与 LoongArch（`loongarch64`）架构。

衡量一个通用操作系统的设计，核心绕不开三大指标：**性能、安全性与可扩展性**。传统宏内核凭借共享地址空间与直接函数调用，在性能上长期占据优势，但驱动、文件系统、网络协议栈和各类兼容层全部运行在同一特权级下，使得系统的故障隔离能力与模块化演进空间都受到明显制约。

Arona 试图在这三者之间寻找更优的平衡点，将**框内核（Framekernel）**与**现代微内核**的设计结合在一起：

- **框内核保障内核自身的安全底线**：借鉴 [Asterinas](https://github.com/asterinas/asterinas) 提出的框内核理念，Arona 将所有必须使用 `unsafe`、汇编以及直接操作硬件的代码严格收束在极小的硬件抽象层（`arch/`）中，内核主体（`kernel/`）完全由安全且与架构无关的 Rust 实现，不允许出现任何 `unsafe` 或条件编译，从语言和架构两层将内核的可信计算基（TCB）压到最小。
- **微内核打开系统的安全性与可扩展性上限**：在纯安全内核之上，Arona 只保留内存管理、线程调度、IPC 和硬件资源托管等核心机制，把设备驱动、文件系统、网络协议栈、日志乃至 Linux 兼容层全部放到非特权用户态运行。各服务之间通过细粒度的能力句柄（Capability）隔离权限，既避免了单点故障扩散到整个系统，也让上层能力可以按服务独立演进、按需组合。
- **现代微内核机制补齐性能短板**：微内核并不必然意味着高昂的通信与切换代价。Arona 通过面向能力的轻量 IPC、调度交接（handoff）、内核隔离的受限执行模式（Restricted Mode）、S-mode 快速系统调用过滤以及双架构 vDSO 等现代微内核机制，大幅削减常见路径的上下文切换与跨界开销，使系统在通用场景下能够获得接近宏内核的性能表现。

Arona 致力于探索一套兼顾**性能、安全性与可扩展性**的通用 Rust 操作系统架构。

## 快速开始

构建并在 QEMU 中启动：

```sh
cargo xtask run riscv64 --release
cargo xtask run loongarch64 --release
```

运行 QEMU 集成测试：

```sh
cargo xtask test riscv64 --release
cargo xtask test loongarch64 --release
```

本地构建或预览双语手册（需要安装 `mdbook` 和 `mdbook-admonish`）：

```sh
cargo xtask book
cargo xtask book serve
cargo xtask book serve --zh
```

## 许可证

Arona 采用 [Mozilla Public License 2.0](LICENSES/MPL-2.0.txt) 或 [GNU General Public License version 3.0 or later](LICENSES/GPL-3.0-or-later.txt) 双重许可。
