# 存储与网络服务

Arona 的存储与网络能力由彼此隔离的用户态服务——`fs` 与 `net`——基于 `arona-runtime` 与 `devmgr` 设备会话实现。

## 文件服务（`fs`）

`arona-fs`（`fs`）在单个由 `Port` 驱动的事件循环（`Rights::CREATE_PORT`）中管理系统的文件命名空间、挂载表与存储后端。

### 命名空间与后端

`fs` 将多种存储后端统一在单一路径命名空间（`fs::namespace`）之下：
- **启动归档（`archive`）**：由 `init` 移交的启动 `ObjectType::Memory` 页帧支持的只读初始文件系统。
- **内存文件系统**：`tmpfs`（挂载于 `/tmp` 与 `/dev/shm`）以及 `hugepages`（挂载于 `/dev/hugepages`，采用 2 MiB 对齐的 `Memory` 后备）。
- **磁盘文件系统**：`ext4`（支持 extent、日志、崩溃恢复与校验和）与 `fat32`，通过 `devmgr::block::Session`（`block::Disk`）与内部块缓存运行。

### 能力隔离的挂载与会话

对 `fs` 的访问按通道角色进行严格划分：
- **`fs::Control`**：由 `init` 独占持有，用于系统管理级挂载（`MountOwner::Service`，如 `/tmp`、`/dev/shm`、`/dev/hugepages` 与 `/var`）以及创建新的客户端连接。
- **`fs::MountControl`**：通过 `Control::mount_control` 创建并委托给 `linux`，使来宾程序发起的挂载（`MountOwner::User`）按所有者独立追踪，且无法替换或修改只读的启动归档。
- **`fs::Client`、`fs::File`、`fs::Directory`**：面向路径解析（`Walk`）、元数据查询、目录枚举与文件 I/O 的会话通道。

### 基于页帧的数据传输

`fs` 不在 IPC 消息字中内联拷贝大块文件载荷，而是与客户端交换 `ObjectType::Memory` 句柄与共享的 `RecordPool` 窗口。
这使得原生服务与 Linux 兼容层的页缓存、`mmap` 实现能够直接共享或映射文件后备页帧。

## 网络服务（`net`）

`arona-net`（`net`）将 TCP/IP 协议栈隔离在独立的 `Task` 中，使协议状态与设备驱动、应用程序进程解耦。

### 架构与协议栈集成

`net` 在安全的 Rust 服务封装（`net` 自身启用 `#![forbid(unsafe_code)]`）之下集成了 `lwip`（`components/net/lwip`，即 `arona-lwip`）。
启动时，`init` 使用 `devmgr::rng` 硬件会话或内核 `Entropy` 句柄为协议栈提供随机种子。
`net` 当前运行本地回环接口（`127.0.0.1` 与 `::1`）；挂载外部 `devmgr::net` 以太网会话属于后续规划。

### 客户端与套接字模型

`net` 对外提供：
- **`net::Control`**：供 `init` 挂载新的 `net::Client` 会话，并供 `linux`（用于 `/proc/net/*`）查询网络接口与活动套接字的实时 `Table` 快照。
- **`net::Client` 与 `net::Socket`**：提供 IPv4/IPv6 TCP 与 UDP 套接字的创建、绑定、监听、连接、数据报/流式 I/O、套接字选项以及 `PendingReadiness` 就绪订阅。

每个 `net::Socket` 在同一时刻仅允许一个在途异步操作；若调用超时，该在途操作会被保留，后续可通过 `Socket::complete` 继续完成而无需重复执行 I/O。

Linux 兼容层如何使用 `fs` 与 `net` 请参阅 [Linux 兼容层](linux.md)。
