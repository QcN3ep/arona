# Supported Features

Arona's two runtime platforms share the same set of kernel mechanisms and user-space services.
Architecture code handles machine differences such as boot handoff, page tables, and interrupts, while programs access the system through the same native interface.

## Runtime Platforms

| Platform | Rust target | Firmware handoff | Interrupts and time |
|---|---|---|---|
| QEMU RISC-V 64 `virt` | `riscv64gc-unknown-none-elf` | Default BIOS, hart ID, and DTB | PLIC, time counter, `stimecmp` (`Sstc`), and SBI TIME |
| QEMU LoongArch 64 `virt` | `loongarch64-unknown-none` | `-kernel` system table, DTB, and initrd description | LoongArch external interrupt routing, stable counter, and timer CSRs |

xtask starts an emulated machine with a single processor and 256 MiB of RAM by default.
Both platforms use higher-half kernel addresses, final page tables, user address spaces, and scalar floating-point context save and restore.

## Kernel Mechanisms

| Category | Available capabilities |
|---|---|
| Memory | Page frame allocation, reference keep-alive, address reservation, mapping, permission changes, queries, direct map, kernel heap and stack |
| Execution | Task, user and kernel threads, CFS scheduling, wait and wakeup, exit reclamation, preemption requests, and deadlines |
| Trap | Unified event classification, external interrupt claiming, user state, and TrapPort supervision |
| IPC | Messages, handle transfer, synchronous and asynchronous calls, one-shot replies, Event, Port, Timer, and waiting on multiple objects |
| Capabilities | Typed objects, per-method permissions, handle copy and reduction, cross-Task installation |
| Devices | Device directory, resource groups, user MMIO, interrupt events, PCI enumeration, DMA mapping and start/stop |
| Logging | `log` facade, early Sink, ring records, timestamps, and cursor reads |

## Native Rust Programs

The runtime provides an ordinary `main` entry, `core` and `alloc` runtime environments, a global user heap, TLS, closure threads, and JoinHandle.
Programs invoke kernel objects through the runtime and access devices, files, and logs through service clients.

The system services are all native ELF programs, packaged into the newc archive during the build.
The archive supports being embedded in the kernel ELF and standalone `-initrd` loading.
init starts applications according to `/etc/init.toml` and enforces restart policies.

## Devices and Files

| Category | Implementation |
|---|---|
| UART | NS16550-family MMIO UART, configuration, transmit/receive, and interrupt sessions |
| Block devices | Legacy and modern VirtIO MMIO, modern PCI block, MBR primary partitions, reads and writes, completion confirmation, and flush |
| Native sockets | IPv4 and IPv6 TCP/UDP loopback, readiness subscriptions, recoverable requests, and asynchronous close |
| Ethernet frames | Modern VirtIO PCI net, copied RX/TX, MTU, MAC, and link change waits |
| Random numbers | Firmware-seeded ChaCha20 and modern VirtIO PCI RNG |
| RTC | Goldfish and Loongson LS7A time reads and writes, Linux `/dev/rtc` ioctls |
| Root file tree | Files, directories, and links in the cpio newc archive |
| Temporary files | In-memory tmpfs mounted at `/tmp`, regular files, directories, links, and a size limit |
| Persistent files | 4 KiB block ext4 (extents, directory modification, JBD2 transactions and recovery) and FAT32 |
| Huge page files | `/dev/hugepages` backed by 2 MiB physically contiguous mappings, sparse files, shared file mappings |
| Log files | logger record append, history recovery, tail handling, and fsync |

devmgr matches these devices from the boot hardware description and PCI enumeration results, and creates driver instances after obtaining resource authorization.
For ext4's on-disk layout, transaction handling, and FAT32 support, see the [File Service](../services/fs.md).

## Linux Program Environment

The Linux compatibility service accepts ELF64 `ET_EXEC` and `ET_DYN` binaries, dynamically linked programs with `PT_INTERP`, and `#!` interpreter scripts for the current machine.
It provides call paths for files, directories, pipes, `epoll`, terminals, processes and threads, signals, memory mapping, clocks, interval timers, random numbers, and POSIX message queues with their `/dev/mqueue` view.
For the exact range of calls and input forms, see the [Linux Compatibility Service](../services/linux.md).

Interactive terminals use UART sessions and the compatibility layer's line discipline.
The shell and external commands are packaged from an external root directory, and the init configuration selects the execution path and terminal.
Integration programs in the repository verify these mechanisms, and BusyBox in the development environment can run through the same load path.
