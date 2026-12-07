# 核心系统服务

Arona 将系统功能组织为相互隔离的用户态 `Task`，它们通过类型化 IPC 通道协作，并仅持有各自职责所需的内核能力。
`init`、`devmgr` 与 `logger` 三个核心服务共同完成用户态环境引导、硬件设备驱动以及系统诊断日志收集。

## 服务引导与监管（`init`）

`arona-init`（`init`）是由内核启动的第一个用户态程序。
内核通过其引导通道交付五个基础句柄：
1. 启动归档镜像（`ObjectType::Memory` 页帧及其字节长度）。
2. `DeviceSet`（硬件设备目录）。
3. `KernelLog`（内核日志环形缓冲区的只读访问权限）。
4. `SystemInfo`（CPU 与系统统计信息）。
5. `Entropy`（内核熵源）。

`init` 将自身的 `/bin/init` ELF 映像解析为加载模板（`program::Loader`），并按依赖顺序依次拉起系统服务：

```
  kernel ──(引导句柄)──▶ init
                           ├──▶ fs      (挂载启动归档、/tmp、/dev/shm、/dev/hugepages)
                           ├──▶ devmgr  (探测 DeviceSet，启动驱动工作线程)
                           ├──▶ [可选] 将首个块设备挂载至 /var
                           ├──▶ logger  (汇总 KernelLog 与用户日志 -> 串口与 /var)
                           ├──▶ net     (lwIP 协议栈，由 RNG 或 Entropy 播种)
                           └──▶ linux   (来宾 ELF 加载器与系统调用监控服务)
```

每个服务都运行在独立的 `Task` 中，仅获得经过裁剪的 `Rights`——例如 `fs` 与 `devmgr` 获得 `Rights::CREATE_PORT`，而 `linux` 获得 `Rights::MANAGE_RESTRICTED`、`Rights::CREATE_TASK` 与 `Rights::CREATE_PORT`。

核心服务就绪后，`init` 读取 `/etc/init.toml`，启动并监管其中配置的程序（`Program` 条目可指定 `executor`、`path`、`args`、`env`、`terminal`、`restart` 策略以及可选的 `mount` 权限），同时按配置处理 `power` 动作（在 `ready` 或 `programs-finished` 时执行 `shutdown` 或 `reboot`）。

## 设备管理（`devmgr`）

`arona-devmgr`（`devmgr`）负责用户态设备发现与硬件驱动。
启动时，它接收具有 `Rights::READ | Rights::RESOURCE_SPLIT` 的 `DeviceSet`，枚举硬件条目（`DeviceDescription`），并在需要 DMA 时连同 `DmaDomain` 一起申领独立的 `Device` 句柄（参见 [I/O 资源能力托管](../kernel/io.md)）。

针对每个受支持的设备，`devmgr` 会派生专用的驱动工作线程：
- **控制台 / 串口**：支持输入/输出会话的 UART 驱动（`devmgr::uart`）。
- **存储**：VirtIO-blk（MMIO 与 PCI）块设备驱动（`devmgr::block`）及 MBR 分区解析（`devmgr::mbr`）。
- **网络**：VirtIO-net 驱动（`devmgr::net`）。
- **平台与熵源**：VirtIO-rng（`devmgr::rng`）、RTC（`devmgr::rtc`）及系统电源/复位控制（`devmgr::power`）。

客户端分两阶段与 `devmgr` 交互：
1. 查询 `devmgr` 控制通道（`devmgr::device`），按 `DriverKind` 枚举已发现设备或打开设备会话。
2. 通过返回的会话通道（`devmgr::block::Session`、`devmgr::uart::Session` 等）直接与对应驱动工作线程通信，并使用共享的 `ObjectType::Memory` 页帧完成批量 I/O。

## 系统日志（`logger`）

`arona-logger`（`logger`）统一处理内核日志与用户态日志。
它对外提供两组接口：
- **`logger::Client` 与 `log::Log` 门面**：原生服务调用 `logger::init` 注册全局 `log::Log` 后端，通过 IPC 格式化并提交 `runtime::logger::Record` 日志记录。
- **`logger::Control`**：供 `init` 启动、刷新并管理日志输出。

在服务内部，`logger` 同时从其 IPC 客户端通道与内核 `KernelLog` 句柄读取日志，格式化后写入 `devmgr` UART 输出会话，在内存中保留 1 MiB 环形缓冲；当 `init` 已在 `/var` 挂载块设备时，还会将日志持久化到通过 `fs` 打开的文件中。

存储与网络服务请参阅 [存储与网络服务](storage-net.md)。
