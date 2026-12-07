# 代码组织

Arona 按职责与信任边界将代码库划分为分层明确的 Cargo crate。
自底向上看，`abi` 定义跨边界类型与系统调用约定，`kernel` 在零 `unsafe` 约束下实现与硬件无关的资源机制，`arch` 承担最小硬件可信计算基（TCB）并产出内核 ELF；用户态程序则构建在 `components/runtime` 与 `components/` 系统服务之上。

## 工作区成员

| 目录 | Cargo 包名 | 主要职责 |
|---|---|---|
| `abi/` | `arona-abi` | `#![forbid(unsafe_code)]` 共享类型、句柄、权限、方法号与寄存器/Trap 布局 |
| `kernel/` | `arona-kernel` | 特权级内核资源机制与硬件接口 trait/契约定义 |
| `arch/` | `arona-arch` | 最小 TCB 硬件实现（`riscv64`、`loongarch64`）、启动入口与内核 ELF |
| `testkit/` | `arona-testkit` | 可移植内核集成与性能测试场景 |
| `testkit/core/` | `arona-testkit-core` | 测试/性能描述符、`Perf::iter` 区间与用户态测试运行器 |
| `testkit/macros/` | `arona-testkit-macros` | `#[ktest]` 与 `#[kperf]` 属性宏 |
| `components/runtime/` | `arona-runtime` | 原生 Rust 用户态运行时、分配器与内核调用封装 |
| `components/init/` | `arona-init` | 初始 Task：启动核心服务并监管配置的应用 |
| `components/devmgr/` | `arona-devmgr` | 设备发现、VirtIO/UART/RTC/RNG/电源驱动与设备会话 |
| `components/logger/` | `arona-logger` | 用户态日志服务与客户端库 |
| `components/fs/` | `arona-fs` | 文件系统服务、VFS 命名空间、tmpfs、hugepages、fat32、ext4 与客户端库 |
| `components/linux/` | `arona-linux` | Linux ELF 加载器与受限模式系统调用/VFS/信号兼容服务 |
| `components/net/` | `arona-net` | 原生套接字客户端库与网络服务 |
| `components/net/lwip/` | `arona-lwip` | 维护的 lwIP C 协议栈及其安全 Rust FFI 适配层 |
| `xtask/` | `xtask` | 宿主机编译、CPIO 打包、代码检查、QEMU 测试、性能分析与手册工具 |

部分 crate 使用简短的 Rust 库名（例如 `arona-kernel` 在代码中以 `kernel` 引用，`arona-runtime` 以 `runtime` 引用），而 Cargo 的 `-p` 参数始终使用完整包名。

## 核心分层（`abi/`、`kernel/`、`arch/`）

- **`abi/src/`**：`#![no_std]` 且 `#![forbid(unsafe_code)]`，包含 `device`、`dma`、`handle`、`info`、`ipc`、`logger`、`memory`、`method`、`object`、`process`、`register`、`restricted`、`status`、`system`、`thread` 与 `trap`。`kernel` 与 `runtime` 分别依赖 `abi`。
- **`kernel/src/`**：`#![no_std]`，零 `unsafe`，且零条件编译（`#[cfg]` / `cfg!`）。内部目录划分如下：
  - `boot/`（`dtb/`、`initramfs/`、`memory.rs`、`program.rs`）：DTB 解析、启动信息与初始 Task 加载
  - `hardware/`（`cpu.rs`、`execution.rs`、`info/`、`interrupt.rs`、`memory.rs`、`mmio.rs`、`mmu.rs`、`timer.rs`、`trap.rs`）：由 `arch` 绑定的硬件能力 trait 与描述符
  - `io/`（`dma.rs`、`pci/`、`reference.rs`）：设备资源授权、PCI 配置/空间与 DMA 生命周期
  - `ipc/`（`call.rs`、`channel.rs`、`event.rs`、`port.rs`、`reply.rs`、`timer.rs`、`wait.rs`）：能力 IPC 与多对象等待
  - `logger/`（`buffer.rs`）：内核日志环形缓冲区与输出端
  - `memory/`（`buffer.rs`、`direct_map.rs`、`heap.rs`、`paging.rs`、`phys/`、`stack.rs`、`virt/`、`vmo.rs`）：伙伴物理页分配器、虚拟地址空间与 VMO
  - `restricted/`（`filter.rs`）：受限模式系统调用过滤
  - `syscall/`：原生对象方法权限校验与分发
  - `task/`（`handle.rs`、`ipc.rs`、`memory.rs`、`object.rs`）：Task 生命周期与句柄表
  - `thread/`（`deadline.rs`、`ready.rs`、`scheduler/`、`tree.rs`、`user.rs`、`wait.rs`）：线程、公平调度与用户态执行
  - `random.rs` 与 `trap.rs`：内核熵池与 Trap 分发
- **`arch/src/`**：最小可信计算基（TCB）。跨架构公共硬件封装（`allocator.rs`、`boot.rs`、`builtins.rs`、`execution.rs`、`memory.rs`、`mmio.rs`、`paging.rs`、`trap.rs` 以及 `lib.rs` 中的 `hardware::bind()` / `declare_hardware!` 与 `main.rs`）与 `arch/src/riscv64/`、`arch/src/loongarch64/` 下的架构专用模块（`boot/`、`cpu.rs`、`execution.rs`、`interrupt.rs`、`paging.rs`、`timer.rs`、`trap.rs`、`link.ld`）共同组成内核可执行文件。

设计原则请参阅[框内核架构与最小 TCB](../kernel/architecture.md)与[安全边界与不变量](../kernel/safety.md)。

## 用户态运行时与系统服务（`components/`）

`components/runtime/` 提供裸机入口、堆分配、同步原语以及对 `abi` 系统调用的安全封装。
系统服务 crate（`devmgr`、`logger`、`fs`、`linux`、`net`）采用客户端库与服务二进制分离的模式：其他 crate 链接客户端库发起 IPC 请求，服务二进制在独立 Task 中处理请求。
`components/net/lwip/` 将 C 构建（`build.rs`）、OS 回调与 FFI 指针隔离在安全 Rust 接口之后，且仅由 `net` 服务二进制直接消费。

## 测试、构建配置与手册

- 宿主机集成测试位于各 crate 的 `tests/` 目录，并与 `src/` 结构保持一致。
- 裸机内核测试位于 `arch/tests/` 与 `testkit/src/`。
- 根目录 `Cargo.toml` 统一维护工作区成员、Rust 2024 版本、共享 lint 与 `panic = "abort"` 配置。
- `Cargo.lock` 锁定依赖版本；`rust-toolchain.toml` 固定 nightly 工具链；`.cargo/config.toml` 定义 `cargo xtask` 与 LoongArch 编译标志；`clippy.toml`、`rustfmt.toml` 与 `REUSE.toml` 分别约束 lint、格式化与开源许可。
- 双语手册位于 `book/src/`（英文）与 `book/zh/src/`（中文）。
