# 原生运行时与编程模型

Arona 的原生系统服务是使用 `alloc` 的 Rust `no_std` 程序。
`arona-runtime`（以 `runtime` crate 名引入）是连接普通 Rust 代码与内核 ABI（`arona-abi`）的桥梁：它提供程序入口、全局堆、线程局部存储（TLS）、安全线程创建，以及内核对象与能力（Capability）的类型化 Rust 封装。

## Crate 结构与构建模式

`arona-runtime` 是一个 `#![no_std]` 库 crate，提供两种构建配置：

| 配置 | 提供内容 |
|---|---|
| 默认特性 | 类型化 `Handle<T>` 封装、内存/线程/IPC/设备/DMA/受限模式/时钟/熵池/日志原语，以及 `ChildTask` / `SupervisedTask` 构建器 |
| `program` 特性（`target_os = "none"`） | 额外提供 `_start` 入口、`ProcessStart` 解码、`dlmalloc` 全局分配器、TLS、panic/分配失败处理、`thread::spawn` 与 `runtime::sync` |

系统服务（`init`、`devmgr`、`logger`、`fs`、`net`、`linux`）在构建二进制可执行文件时通过自身的 `baremetal` Cargo 特性启用 `runtime/program`；而客户端库或宿主机测试等仅作库使用的构建则只依赖默认特性的 `runtime`。

## 启动、堆与线程

原生程序启动时，加载器映射其 ELF 段、分配用户栈，并将 `ProcessStart` 记录传递给 `_start`。
运行时解码 `ProcessStart`，初始化当前 Task 环境与初始线程的 TLS，随后调用 `main`。
程序可通过 `runtime::process::task()` 获取自身 Task 句柄，并通过 `runtime::process::bootstrap()` 取出一次性引导通道。

当 `main` 返回时，运行时先执行已注册的 TLS 析构函数，再终止 Task：
- `()` 以状态码 `0` 退出。
- `usize` 以该返回值退出。
- `Result<T, E: Debug>` 在 `Ok` 时沿用 `T` 的退出状态，在 `Err` 时以 `1` 退出。

Panic、全局分配失败以及 `process::exit` / `thread::exit` 会直接终止控制流，不进行栈展开。

启用 `program` 后，`alloc` 容器（如 `Box`、`Vec`、`BTreeMap`）使用基于 `dlmalloc` 的全局分配器，由当前 Task 的 `ObjectType::Memory` 分配与虚拟映射提供后备；释放完整区域时映射会退还给内核。
`runtime::thread::spawn` 创建带有保护页栈和 TLS 的工作线程，并返回用于等待或分离的 `JoinHandle<T>`，后台回收器（reaper）负责清理已退出线程的资源。

## 类型化句柄与能力

内核对象通过 `Handle<T>`（拥有所有权，drop 时关闭）、`BorrowedHandle<'a, T>`（借用，不负责关闭）和 `AnyHandle`（经 IPC 接收的类型擦除句柄，可通过 `downcast::<T>()` 转换）暴露给 Rust 代码。
类型参数 `T` 对应 `abi::ObjectType`：

- **执行**：`Task`、`Thread`、`Restricted`
- **内存与 I/O**：`Memory`（`ObjectType::Memory`）、`DeviceSet`、`Device`、`DmaDomain`
- **IPC 与定时**：`Channel`、`Reply`、`Call`、`Port`、`Event`、`Timer`
- **系统信息**：`Clock`、`SystemInfo`、`Entropy`、`KernelLog`

每个句柄都携带由内核在每次调用时强制校验的 `Rights` 权限掩码（例如 `Rights::DUPLICATE`、`Rights::TRANSFER`、`Rights::CREATE_PORT`、`Rights::MANAGE_RESTRICTED`）。
`try_clone(rights)` 以相等或缩减后的权限复制句柄，确保服务仅向对端委托完成任务所需的最小权限。

## IPC、等待与同步

`runtime::ipc` 模块封装了通道、端口、事件、定时器与多对象等待（`WAIT_MANY`），支持 `WaitMode::Poll`、`WaitMode::Forever` 与 `WaitMode::Until(deadline)`：
- **通道与调用**：`Channel::call` 执行同步请求/应答，并通过 `CallError` 区分提交前失败（转移的句柄仍归调用方所有）与提交后失败（句柄已提交给内核）。`start_call` 返回用于异步等待完成的 `Call` 句柄。
- **端口与事件**：拥有 `Rights::CREATE_PORT` 的服务可将通道、事件与调用绑定到 `Port`，从而在无轮询的情况下驱动单线程或工作线程池事件循环。
- **进程内同步**：`runtime::sync` 提供基于私有内核 `Event` 实现的 `Mutex`、`Semaphore` 与有界 `Mailbox`。

## 受限模式监控支持

为支持 Linux 等来宾 ABI，`runtime::process::SupervisedTask` 与 `runtime::restricted` 封装了 `Rights::MANAGE_RESTRICTED` 与 `Handle<Restricted>` 相关操作（`restrict_bounds`、`create_restricted`、`bind_fast_page`、`bind_fast_window` 以及 `enter_full` / `enter_resume`）。
这使得用户态监控服务能够在受限地址范围内运行来宾代码，并在不将来宾 ABI 逻辑放入内核的前提下截获陷入或配置 S-mode 快速过滤器。

底层内核机制请参阅 [框内核架构与最小 TCB](../kernel/architecture.md)、[内存管理](../kernel/memory.md) 与 [IPC、等待与时间](../kernel/ipc.md)。
核心服务如何使用这些原语请参阅 [核心系统服务](../services/core.md)。
