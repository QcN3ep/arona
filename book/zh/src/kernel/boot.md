# 启动引导与硬件发现

Arona 将系统启动划分为两个阶段：位于 `arch/` 的**架构相关裸机初始化**，以及位于 `kernel/src/boot/` 的**安全、架构无关的内核引导**。

## 启动流程概览

```text
固件入口 (_start)
  │  关闭中断，设置物理启动栈，构建初始页表
  ▼
高半区入口 (_start_virtual -> _start_native)
  │  清零 BSS，初始化 EarlyConsole (16550 UART) 与 logger
  │  解析 DTB (riscv64) 或 UEFI SystemTable + FDT/initrd (loongarch64)
  ▼
arch::boot::enter()
  │  crate::hardware::bind()           [绑定所有 declare_hardware! 后端]
  │  initramfs::prepare(...)           [保留 initramfs，解析 bin/init ELF]
  │  prepare_boot_info(...)            [校验引导 CPU，保留内核镜像物理范围]
  ▼
kernel::boot_kernel(BootInfo)
  │  1. memory::initialize + 内核 AddressSpace + DirectMap
  │  2. random::initialize
  │  3. hardware::trap().install(boot_stack, crate::trap::dispatch)
  │  4. hardware::interrupt_controller().initialize(...)
  │  5. hardware::timer().initialize(...) + 启用日志时间戳
  │  6. scheduler::initialize()
  │  7. io::DeviceSet::initialize(info.hardware)
  │  8. program::start(...)            [加载 bin/init，打包引导 Channel]
  │  9. 分离 EarlyConsole -> scheduler::run()
```

## 第一阶段：架构级初始化（`arch/src/<arch>/boot/`）

1. **物理入口（`_start`）**：固件在关中断状态下跳转至 `_start`。汇编代码清除中断/异常使能位，加载物理启动栈（`_boot_stack_phys_top`），清零 `tp`，并调用 `paging::enter` 为内核各段、`PAGE_TABLE_WINDOW`、固件/DTB 窗口（`FIRMWARE_BASE`）以及早期串口（`UART_BASE`）建立高半区初始页表。
2. **高半区切换（`_start_virtual` -> `_start_native`）**：MMU 启用并进入高半区后，`_start_virtual` 切换至虚拟启动栈（`_boot_stack_top`），清理临时恒等映射，并跳转至 `_start_native`。
3. **早期控制台与 BSS**：`_start_native` 调用 `arch::boot::clear_bss()` 清零 `.bss`，初始化轮询式 16550 `EarlyConsole`，通过 `kernel::boot::register_early_console()` 注册日志输出并初始化 `logger`。

## 第二阶段：硬件发现（`kernel/src/boot/dtb/`）

不同架构的固件传参形式有所差异，但最终都会收敛到 `kernel::boot::dtb::Dtb`：

- **`riscv64`**：固件直接传入 `(hartid, dtb)`。`arch::boot::dtb::from_raw()` 校验 DTB 头部与长度（`MAX_DTB_SIZE = 1 MiB`），构造安全的 `Dtb<'a>` 切片视图。
- **`loongarch64`**：QEMU 传入 EFI 风格的 `SystemTable`。`_start_native` 读取 `CPUID` CSR，并遍历 `ConfigurationTable` 查找 FDT 与可选的 Linux initrd 表项。

`Dtb::dump(&mut HardwareInfo)` 在无堆分配的前提下填充固定容量的 `HardwareInfo` 结构：
- **`cpus`**：所有已发现 CPU 的硬件 ID（上限 `MAX_CPUS = 128`）。
- **`timebase_frequency_hz`** 与 **`random_seed`**（`/chosen/rng-seed`）。
- **`memory`**：按地址升序排列且互不重叠的 `MemoryRegion` 表（上限 `MAX_MEMORY_REGIONS = 256`），整合 FDT `/memory`、`/reserved-memory` 与内存保留块，标记为 `Available`、`BootReserved`、`Reserved` 或 `NoMap`。
- **`devices` 与 `device_properties`**：平台设备与 PCI 主桥节点、MMIO 地址区间、中断线/路由、MSI 向量范围及 DMA 能力属性（`DmaCapability`）。
- **`cpu_interrupts` 与 `pci`**：中断控制器到 CPU 的输出路由（`CpuInterruptRoute`）以及 PCI INTx/MSI 路由表（`PciInfo`）。

## 第三阶段：Initramfs、`BootInfo` 与 `boot_kernel`

`arch::boot::enter()` 完成进入内核前的最后准备工作：

1. **绑定硬件能力**：调用 `crate::hardware::bind()`，使 `kernel::hardware` 中的所有 `Slot<T>` 就绪。
2. **定位 Initramfs 与 `init`**：根据构建配置使用内嵌 `embedded-initramfs`（`.initramfs` 段）或固件提供的外部物理范围。`kernel::boot::initramfs::prepare()` 校验归档位于可映射 RAM 中、将其保留为 `MemoryRegionState::BootReserved`，并在 `070701` CPIO 归档中定位并校验 `bin/init`（或 `./bin/init`）ELF（`Elf::new`）。
3. **准备 `BootInfo`**：`kernel::boot::prepare_boot_info()` 确认 `boot_cpu_id` 存在于 `HardwareInfo::cpus`，并将 `kernel_image.physical` 标记为 `MemoryRegionState::Reserved`。
4. **进入 `kernel::boot_kernel(info)`**：
   - **内存子系统**：初始化 `FrameAllocator`，创建 `kernel_address_space()`，映射 `text`（`ReadExecute`）、`rodata`（`ReadOnly`）、`data`（`ReadWrite`）与可选的 `early_console`（`Device` `ReadWrite`），初始化 `DirectMap` 并激活内核地址空间。
   - **熵池、异常、中断、定时器与调度器**：用固件种子初始化 `random`，在启动栈上安装 `crate::trap::dispatch`，通过 `DeviceMapper` 初始化中断控制器，初始化定时器并开启日志时间戳，最后初始化调度器。
   - **设备集合与根任务（`program::start`）**：构建 `DeviceSet`，创建根 `Task`，加载 `init` ELF 段，映射带保护页的 16 页用户栈，写入 `ProcessStart`（`task`、`bootstrap`、`clock`），并通过引导 `Channel` 发送以下初始能力：
     - Initramfs `Vmo`（`Rights::READ | Rights::MAP | Rights::TRANSFER`）——外部 initramfs 在复制完成后会回收到 `FramePool::Kernel`
     - `DeviceSet` 句柄
     - `KernelLog` 句柄
     - `SystemInfo` 句柄
     - `Entropy` 句柄
   - **启动运行**：启动初始 `Thread`，分离 `EarlyConsole`（`LOGGER.remove_sink()`），进入 `scheduler::run()`。
