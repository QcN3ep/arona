# Boot and Hardware Discovery

Arona splits system startup into an **architecture-specific bare-metal bring-up** in `arch/` and a **safe, target-independent kernel bootstrap** in `kernel/src/boot/`.

## Boot Flow Overview

```text
Firmware (_start)
  │  disable interrupts, set physical boot stack, build boot page tables
  ▼
Higher-Half Entry (_start_virtual -> _start_native)
  │  clear BSS, init EarlyConsole (16550 UART) + logger
  │  parse DTB (riscv64) or UEFI SystemTable + FDT/initrd (loongarch64)
  ▼
arch::boot::enter()
  │  crate::hardware::bind()           [bind all declare_hardware! backends]
  │  initramfs::prepare(...)           [reserve initramfs, parse bin/init ELF]
  │  prepare_boot_info(...)            [validate boot CPU, reserve kernel image]
  ▼
kernel::boot_kernel(BootInfo)
  │  1. memory::initialize + kernel AddressSpace + DirectMap
  │  2. random::initialize
  │  3. hardware::trap().install(boot_stack, crate::trap::dispatch)
  │  4. hardware::interrupt_controller().initialize(...)
  │  5. hardware::timer().initialize(...) + logger timestamps
  │  6. scheduler::initialize()
  │  7. io::DeviceSet::initialize(info.hardware)
  │  8. program::start(...)            [load bin/init, pack bootstrap Channel]
  │  9. detach EarlyConsole -> scheduler::run()
```

## Stage 1: Architecture Bring-Up (`arch/src/<arch>/boot/`)

1. **Physical Entry (`_start`)**: Firmware jumps to `_start` with interrupts disabled. Assembly clears trap/interrupt enable bits, loads the physical boot stack (`_boot_stack_phys_top`), clears `tp`, and calls `paging::enter` to build minimal higher-half mappings for the kernel segments, `PAGE_TABLE_WINDOW`, the firmware/DTB aperture (`FIRMWARE_BASE`), and the early UART (`UART_BASE`).
2. **Higher-Half Transition (`_start_virtual` -> `_start_native`)**: Once the MMU is active in the higher half, `_start_virtual` switches to the virtual boot stack (`_boot_stack_top`), drops temporary identity entries if present, and jumps to `_start_native`.
3. **Early Console & BSS**: `_start_native` zeroes `.bss` via `arch::boot::clear_bss()`, initializes the polling 16550 `EarlyConsole`, registers it with `kernel::boot::register_early_console()`, and initializes `logger`.

## Stage 2: Hardware Discovery (`kernel/src/boot/dtb/`)

Firmware data differs slightly by platform, but both converge on `kernel::boot::dtb::Dtb`:

- **`riscv64`**: Firmware passes `(hartid, dtb)` directly. `arch::boot::dtb::from_raw()` validates the DTB header and size (`MAX_DTB_SIZE = 1 MiB`) and constructs a safe `Dtb<'a>` slice wrapper.
- **`loongarch64`**: QEMU passes an EFI-style `SystemTable`. `_start_native` reads the `CPUID` CSR and walks `ConfigurationTable` entries to locate the FDT and optional Linux initrd table.

`Dtb::dump(&mut HardwareInfo)` populates a fixed-capacity `HardwareInfo` structure without heap allocation:
- **`cpus`**: Hardware IDs of all discovered CPUs (`MAX_CPUS = 128`).
- **`timebase_frequency_hz`** and **`random_seed`** (`/chosen/rng-seed`).
- **`memory`**: Sorted, non-overlapping `MemoryRegion` table (`MAX_MEMORY_REGIONS = 256`) with `Available`, `BootReserved`, `Reserved`, and `NoMap` states, incorporating FDT `/memory`, `/reserved-memory`, and the FDT memory reservation block.
- **`devices` & `device_properties`**: Platform and PCI host bridge nodes, MMIO apertures, interrupt lines/routes, MSI ranges, and DMA capability flags (`DmaCapability`).
- **`cpu_interrupts` & `pci`**: CPU interrupt controller output routes (`CpuInterruptRoute`) and PCI INTx/MSI routing tables (`PciInfo`).

## Stage 3: Initramfs, `BootInfo`, and `boot_kernel`

`arch::boot::enter()` executes the final pre-kernel handoff:

1. **Bind Hardware**: Calls `crate::hardware::bind()` so all `Slot<T>` capabilities in `kernel::hardware` are ready.
2. **Locate Initramfs & `init`**: Uses either the compile-time `embedded-initramfs` (`.initramfs` section) or the external physical range from firmware. `kernel::boot::initramfs::prepare()` verifies the archive lies in mappable RAM, reserves it as `MemoryRegionState::BootReserved`, scans the `070701` CPIO archive for `bin/init` (or `./bin/init`), and parses its ELF headers (`Elf::new`).
3. **Prepare `BootInfo`**: `kernel::boot::prepare_boot_info()` verifies `boot_cpu_id` exists in `HardwareInfo::cpus` and reserves `kernel_image.physical` as `MemoryRegionState::Reserved`.
4. **Enter `kernel::boot_kernel(info)`**:
   - **Memory**: Initializes `FrameAllocator`, creates `kernel_address_space()`, maps `text` (`ReadExecute`), `rodata` (`ReadOnly`), `data` (`ReadWrite`), and optional `early_console` (`Device` `ReadWrite`), initializes `DirectMap`, and activates the kernel address space.
   - **Entropy, Trap, Interrupts, Timer, Scheduler**: Seeds `random`, installs `crate::trap::dispatch` on the boot stack, initializes the interrupt controller via `DeviceMapper`, initializes the timer, enables log timestamps, and initializes the scheduler.
   - **Device Set & Root Task (`program::start`)**: Builds `DeviceSet`, creates the root `Task`, loads `init` ELF segments, maps a 16-frame user stack with a guard page, writes `ProcessStart` (`task`, `bootstrap`, `clock`), and sends a bootstrap `Channel` message carrying:
     - Initramfs `Vmo` (`Rights::READ | Rights::MAP | Rights::TRANSFER`) — external initramfs frames are reclaimed into `FramePool::Kernel` after copying.
     - `DeviceSet` handle
     - `KernelLog` handle
     - `SystemInfo` handle
     - `Entropy` handle
   - **Run**: Starts the initial `Thread`, detaches `EarlyConsole` (`LOGGER.remove_sink()`), and enters `scheduler::run()`.
