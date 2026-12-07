# 框内核架构与最小 TCB

Arona 参考了 [Asterinas](https://github.com/asterinas/asterinas) 提出的**框内核（Framekernel）**架构：所有 `unsafe` 代码与目标架构相关的硬件指令均被隔离在体积极小、可审计的可信计算基（`arch`）中；特权级内核（`kernel`）则完全使用安全、架构无关的 Rust 实现资源管理、调度、IPC 与能力检查。

## `arch` 与 `kernel` 的隔离

```text
+-------------------------------------------------------------------+
|  arona-kernel (kernel/src/)                                       |
|  - 零 unsafe 代码                                                  |
|  - 零 #[cfg] / cfg! 条件编译                                       |
|  - 在 kernel/src/hardware/ 中定义 HAL Trait                       |
|  - 实现 memory、task、thread、ipc、io、restricted、syscall        |
+-------------------------------------------------------------------+
                 ^  实现 HAL Trait 并通过 declare_hardware!
                 |  注册到 arona_hardware 链接段
+-------------------------------------------------------------------+
|  arona-arch (arch/src/)                                           |
|  - 最小化非安全 TCB + #[cfg(target_arch)]                         |
|  - 公共后端：execution.rs、paging.rs、memory.rs、mmio.rs          |
|  - ISA 后端：riscv64/ 与 loongarch64/                            |
|  - 入口 (_start)、链接脚本、全局分配器、编译器内建函数             |
+-------------------------------------------------------------------+
```

不同于传统宏内核将 `unsafe` 与 `#[cfg]` 分散在各个子系统中的做法，Arona 严格执行跨 Crate 边界约束：

- **`kernel/src/`** 内包含**零 `unsafe`** 代码块和**零 `#[cfg]` / `cfg!`** 条件编译。它在 `riscv64`、`loongarch64` 以及宿主机测试目标上以完全一致的源码编译。
- **`arch/src/`** 依赖 `kernel`（`arona-kernel`），实现 `kernel::hardware` 定义的硬件能力 Trait，并链接生成最终的裸机内核 ELF。

## 内核模块布局（`kernel/src/`）

| 模块 | 职责 |
|---|---|
| `hardware/` | HAL Trait（`Cpu`、`Execution`、`InterruptController`、`MemoryAccess`、`MmioAccess`、`Mmu`、`Timer`、`TrapControl`）、`Slot<T>` 绑定槽以及 `hardware/info/` 拓扑类型（`HardwareInfo`） |
| `boot/` | 纯安全顶层引导：`dtb/`（FDT 解析）、`initramfs/`（CPIO 与 ELF 加载）、内核内存/异常/定时器/调度器初始化及 `init` 任务创建 |
| `memory/` | 物理伙伴分配器与页帧元数据（`phys/`）、虚拟地址空间与映射（`virt/`）、`Vmo`、直接映射、页表、内核堆、内核栈及 `MemoryBuffer` |
| `task/` | `Task` 生命周期、`Object` 枚举、句柄表（`HandleEntry`）与 `Rights` 权限检查 |
| `thread/` | `Thread` 状态、公平调度器（`scheduler/`）、等待队列、截止时间与用户态执行 |
| `restricted/` | 受限模式（Restricted Mode）客体状态与系统调用过滤 |
| `ipc/` | `Channel`、同步 `Call` / `Reply`、`Event`、`Port`、`Timer` 及多对象等待 |
| `io/` | `DeviceSet`、PCI 目录/地址窗口/中断（`pci/`）、`DmaDomain` 与设备引用 |
| `syscall/` | 原生对象方法分发与能力权限校验 |
| `trap.rs` | 架构无关的异常与中断分发 |
| `logger/` | 内核日志环形缓冲区、`Sink` Trait 与 `KernelLog` 对象 |
| `random.rs` | 内核密码学随机数生成器（CSPRNG）与 `Entropy` 熵源 |

## 最小 TCB 布局（`arch/src/`）

`arch/src/` 通过泛型后端（由精简的 ISA Trait 参数化）消除跨架构的重复非安全代码：

| 文件 / 目录 | 作用 |
|---|---|
| `main.rs` | `#![no_main]` 可执行文件入口与转发至 `boot::panic` 的 `#[panic_handler]` |
| `lib.rs` | 硬件绑定注册表（`arona_hardware` 链接段、`hardware::bind()`、`declare_hardware!` 宏） |
| `allocator.rs` | `#[global_allocator]`，将 Rust `alloc` 请求路由至 `kernel::memory::MemoryManager` |
| `builtins.rs` | 裸机环境下所需的 `memcpy`、`memmove`、`memset`、`memcmp`、`bcmp` |
| `boot.rs` | 物理 DTB 指针封装（`dtb::from_raw`）、`EarlyConsole`、`clear_bss()`、`kernel_image()` 与 `enter()` |
| `memory.rs` | 实现 `kernel::hardware::memory::MemoryAccess` 的 `ArchMemoryAccess` |
| `mmio.rs` | 实现 `kernel::hardware::mmio::MmioAccess` 的 `ArchMmio` 及轮询式 16550 `Uart` 驱动 |
| `paging.rs` | 基于 `Format` Trait 实现 `Mmu` 的 `MmuBackend<F>`、`AsidState` 与 `PAGE_TABLE_WINDOW` 物理访问窗口 |
| `trap.rs` | 供汇编异常入口共享的 `EntryState`、`EmergencyStack` 与 `EntryReason` |
| `execution.rs` | 基于 `ExecutionArch` Trait 实现 `Execution` 的 `ExecutionBackend<A>`、`SavedContext<F, C>` 与 `FPU_OWNER`（零 `#[cfg(target_arch)]`） |
| `riscv64/` | RISC-V 64 ISA 实现（`boot/`、`cpu.rs`、`execution.rs`、`interrupt.rs`、`paging.rs`、`timer.rs`、`trap.rs`、`link.ld`） |
| `loongarch64/` | LoongArch 64 ISA 实现（`boot/`、`cpu.rs`、`execution.rs`、`interrupt.rs`、`paging.rs`、`timer.rs`、`trap.rs`、`link.ld`） |

## 硬件能力绑定机制

`kernel` 从不直接调用 `arch` 中的符号。相反，`kernel/src/hardware/` 为每项硬件能力定义了基于 `spin::Once` 的一次性绑定槽（`Slot<T>`）：

| 硬件能力 | `kernel::hardware` 中的 Trait | 访问函数 |
|---|---|---|
| CPU 控制与中断开关 | `cpu::Cpu` | `hardware::cpu()` |
| MMU 与页表操作 | `mmu::Mmu` | `hardware::mmu()` |
| 直接映射内存访问 | `memory::MemoryAccess` | `hardware::memory()` |
| MMIO 寄存器访问 | `mmio::MmioAccess` | `hardware::mmio::access()` |
| 上下文切换与寄存器组 | `execution::Execution` | `hardware::execution()` |
| 异常入口与内核栈 | `trap::TrapControl` | `hardware::trap()` |
| 中断控制器 | `interrupt::InterruptController` | `hardware::interrupt_controller()` |
| 单调时钟与定时器 | `timer::Timer` | `hardware::timer()` |

在 `arch` 中，各后端通过 `declare_hardware!` 宏注册自身，该宏会将绑定函数指针放入 `arona_hardware` 链接段：

```rust
crate::declare_hardware!(
    static MEMORY_ACCESS: ArchMemoryAccess = ArchMemoryAccess => kernel::hardware::memory::bind
);
```

在早期启动阶段，`arch::boot::enter()` 调用 `crate::hardware::bind()`，遍历 `__start_arona_hardware..__stop_arona_hardware` 完成所有 `Slot` 的绑定，随后再移交控制权给 `kernel::boot_kernel()`。由于 `kernel` 仅依赖这些 Trait 接口，`kernel/tests/` 中的宿主机集成测试可以直接绑定模拟硬件后端，在宿主机上完整测试内核子系统。
