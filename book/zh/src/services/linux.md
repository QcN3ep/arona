# Linux 兼容层

`arona-linux`（`linux`）使未经修改的 RISC-V 与 LoongArch Linux ELF 二进制程序（包括动态链接可执行文件与 `#!` 脚本）能够在 Arona 上运行，而无需向内核引入 Linux ABI 语义。
它作为用户态兼容监控服务工作：负责加载来宾二进制、维护 Linux 进程/文件/内存状态，并将 Linux 系统调用转换为原生的 `fs`、`net`、`devmgr` 与内核操作。

## 执行模型：受限模式与快速过滤器

`linux` 借助内核的受限模式（Restricted Mode，`kernel/src/restricted/`）监管来宾进程，而非在内核态运行 Linux 系统调用处理逻辑：
1. 针对每个来宾进程，`linux` 使用 `Rights::MANAGE_RESTRICTED` 创建 `SupervisedTask`，并将其用户地址范围限制在 `0x1_0000..RESTRICTED_END`（`restrict_bounds`）。
2. 每个来宾线程关联一个 `Handle<Restricted>` 对象。
3. `linux` 服务运行一个由 `Port` 驱动的事件循环与内联调度器（包含 `KEY_CONTROL`、用于采样负载均值的 `KEY_SAMPLER`、`KEY_DEADLINE`，以及面向 `fs`、`net`、`devmgr` 和定时器的 `Events`），并通过 `enter_full` / `enter_resume` 进入来宾线程执行，单次时间片上限为 5 ms。

当来宾线程执行 `ecall`/`syscall` 或发生异常时，内核退出受限模式，并将控制权连同 `RestrictedState` 直接交还给 `linux`。
`linux` 检查寄存器后分发对应的 Linux 系统调用，随即恢复来宾运行，或将线程挂起为待完成操作（pending operation）以继续服务其他来宾与 I/O 事件。

为避免高频路径往返 `linux` 服务，`linux` 配置了两项内核辅助加速机制：
- **S-mode 快速过滤器（`fast_filter.rs`）**：每进程快速过滤页（`bind_fast_page`、`bind_fast_window`）使 `kernel/src/restricted/filter.rs` 能够直接在 S-mode 处理常量查询（如 `getpid`、`getuid`）、缓存的 `fstat`、`/dev/zero` 读取、`/dev/null` 写入以及缓存的文件窗口读写与定位。
- **双架构 vDSO（`vdso/`）**：为每个来宾映射包含实时时钟数据页的 ELF64 vDSO 映像，支持在用户态快速查询时间。

## 程序加载与地址空间

`linux` 加载 ELF64 `ET_EXEC` 与 `ET_DYN`（PIE）映像，解析 `PT_INTERP` 动态链接器并处理 `#!` 脚本解释器，随后在带有保护页的初始栈上构造 `argc`、`argv`、`envp` 与辅助向量（`AT_RANDOM`、vDSO 基址等）。

每个进程的 `AddressSpace`（`memory/`）追踪虚拟内存区域（VMA）与 `ObjectType::Memory` 页帧跨度：
- **匿名内存与堆**：按需分配页帧的 `brk` 与 `mmap`、`madvise(MADV_DONTNEED)`、`mprotect` 与 `mremap`。
- **写时复制 `fork`**：父子进程间的私有页帧跨度降级为只读，在发生写缺页时按页复制。
- **文件映射与大页映射**：基于 `fs` 的文件后备 `mmap`（64 KiB 预读窗口与共享页缓存）、`msync`，以及 2 MiB `MAP_HUGETLB` / `/dev/hugepages` 映射。
- **System V 共享内存（`shm.rs`）**：支持 `shmget`、`shmat`、`shmdt` 与 `shmctl`。

## VFS、描述符与网络

`linux` VFS（`vfs/`）将 `fs` 目录锚点与服务内虚拟文件系统结合在一起：
- **`/dev`**：`null`、`zero`、`random`/`urandom`（由 `devmgr::rng` 或内核 `Entropy` 提供）、`console`/`tty`（由 `devmgr::uart` 终端会话提供）、`/dev/vd*` 块设备与 MBR 分区（通过 `devmgr::block`），以及 `/dev/mqueue`。
- **`/proc` 与 `/sys`**：在打开时生成进程状态、`/proc/mounts`、`/proc/net/*`（从 `net::Control` 查询）、发行版本元数据与在线 CPU 列表快照。

打开文件描述符表（`FileTable`）在 `dup`、`fcntl` 与 `fork` 之间引用共享的打开文件描述：
- **存储与挂载**：字节/向量 I/O、`fsync`、`sendfile`、`statx`、`mount`/`umount2`（同时受 root 凭据与 `/etc/init.toml` 中按程序授予的 `mount = true` 权限约束，通过 `init` 委托的 `fs::MountControl` 通道执行）。
- **事件与 IPC 描述符**：管道、`eventfd`、`timerfd`、`signalfd`、POSIX 消息队列（`mqueue.rs`）以及 `epoll`（水平触发、边缘触发、`EPOLLONESHOT` 与嵌套轮询）。
- **套接字**：通过 `net` 提供 IPv4/IPv6 TCP 与 UDP（回环），并在服务内实现 `AF_UNIX` `socketpair`（`SOCK_STREAM` 与 `SOCK_DGRAM`）。

## 进程、线程与信号

`linux` 维护统一的 PID/TID/PGID/SID 命名空间（`process/namespace.rs`），实现 `clone`/`fork`/`vfork`/`execve`/`wait4`、futex（`process/futex.rs`）、调度/亲和性，以及完整的 POSIX 信号投递、掩码与信号栈帧（`process/signal/`）。

`init` 如何配置并启动 Linux 程序请参阅 [核心系统服务](core.md)。
