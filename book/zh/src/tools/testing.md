# 测试与调试

Arona 的测试从各层公开入口验证可观测行为以及失败后的资源状态。
解析与纯数据结构测试在宿主机运行，内核机制在 `arona-arch` QEMU 测试镜像中运行，用户态运行时与系统服务则作为独立组件程序在 QEMU 中验证。

## 宿主机检查与测试

运行完整的宿主机检查套件（格式化、Clippy、宿主机测试与 `rustdoc`）：

```sh
cargo xtask check --host
```

仅运行宿主机集成测试：

```sh
cargo xtask test host
```

`cargo xtask test host` 会执行 `cargo test --locked --workspace --tests --features arona-devmgr/host-tests,arona-fs/host-tests`。
也可以直接运行单个宿主机测试目标，例如：

```sh
cargo test --locked -p arona-arch --test boot
```

宿主机测试覆盖 `abi` 编码与校验、`kernel/tests/` 中的 DTB/日志/系统调用集成场景、`arona-arch` 启动与 initramfs 解析，以及支持宿主机测试的 `devmgr`/`fs` 逻辑。

## 裸机 QEMU 测试

需要真实页表、异常向量、线程切换、定时器、中断控制器或 VirtIO 设备的架构与系统场景位于 `arch/tests/`、`testkit/` 与 `components/*/tests/`。

通过 `xtask` 运行：

```sh
cargo xtask test riscv64 --release
cargo xtask test loongarch64 --release --filter execution::kernel::ipc
cargo xtask test riscv64 --list
```

测试框架工作方式：

- `#[testkit::ktest]` 在 `arona-arch` 的测试目标（`paging`、`allocator`、`trap`、`execution`、`timer`、`interrupt`、`kperf`）中注册安全函数 `fn()`。
- `cargo xtask test` 构建各测试镜像、发现测试用例，并为每个匹配的用例启动全新的 QEMU 实例，避免全局状态跨用例泄漏。
- 故意触发致命异常的用例通过 `#[testkit::ktest("diagnostic", ...)]` 声明预期诊断输出，且该输出必须在用例启动后出现在串口日志中。
- 用户态测试程序（`components/runtime/tests/`、`components/devmgr/tests/`、`components/logger/tests/`、`components/fs/tests/`、`components/linux/tests/`、`components/net/tests/`、`components/net/lwip/`）由 `interrupt` 测试镜像中的命名用例负责拉起。
- `xtask` 将 `serial.log`、`qemu.log` 与 `results.json` 保存在 `target/tests/<triple>/<profile>/` 下。非预期 panic、QEMU 提前退出、缺少预期诊断或超时均会判定失败。

合入变更前，还应为目标架构运行裸机 Clippy 检查：

```sh
cargo xtask check --baremetal riscv64
cargo xtask check --baremetal loongarch64
```

## CI 验证矩阵

`.github/workflows/ci.yml` 使用固定版本的 CI 容器镜像执行四个阶段：

1. **Check**：`cargo xtask check --host`。
2. **Build**（`riscv64` 与 `loongarch64`）：debug 与 release 模式的 `cargo xtask build`、`cargo xtask check --baremetal`、`cargo xtask package-net-test`、`cargo xtask package-linux-test --release`，以及 `arona-lwip`（`loopback`）和 `arona-devmgr`（`net`）测试程序链接检查。
3. **QEMU**（`riscv64` 与 `loongarch64`，`debug` 与 `release`）：运行全量 `cargo xtask test`（release 单用例超时 900 秒，debug 为 5400 秒），并上传 `target/tests/**/*.log` 与 `*.json` 产物。
4. **Book**：`cargo xtask book`。

## 性能用例与指令计数

性能用例在 `fn(&mut testkit::perf::Perf)` 上使用 `#[testkit::kperf]`，测量 `perf.iter(|| ...)` 区间内的 guest 指令分派次数。
内核用例（`--case kperf`）与用户态用例（`--case runtime`、`--case fs`、`--case linux`）共用相同的发现机制、`--filter`、`--iterations` 与 `--mode count|profile` 选项。

```sh
cargo xtask perf run riscv64 --release --list
cargo xtask perf run riscv64 --release --filter ipc:: --iterations 100
cargo xtask perf run riscv64 --release --case calibration --mode profile
```

`perf run`、`perf report`、`perf diff` 及 `--case system` 的完整用法请参阅[xtask 命令参考](xtask.md#性能测量命令)。

## 存储、网络与 Linux 测试夹具

- **Ext4 磁盘镜像**：文件系统与 Linux 场景会挂载 VirtIO 块设备上的 ext4 镜像。兼容镜像需使用 1024/2048/4096 字节块大小、128 或 256 字节 inode、32 位块计数以及日志特性（`has_journal`）。`cargo xtask test` 会自动准备这些夹具。
- **VirtIO 网络帧测试**：`components/devmgr/tests/net/` 通过 QEMU socket 网络后端与 QMP 宿主机对端驱动真实 VirtIO 网卡（`--filter interrupt::net`），无需宿主机 TAP 接口。
- **Linux 块设备测试**：`--filter interrupt::linux` 会挂载 ext4 磁盘与带 MBR 分区的第二块磁盘，执行 `/bin/linux-block` 与终端输入场景。

## 调试与启动日志

使用 `cargo xtask run <riscv64|loongarch64> [--release]` 正常启动系统时：

- `arch` 入口首先打印 CPU 与 DTB 硬件发现信息，随后按初始化顺序打印内存、Trap、中断控制器、定时器与调度器状态。
- `Started init` 表示初始用户态 `init` Task 与线程已启动。
- `System services ready` 表示 `init` 已成功拉起基础系统服务（`devmgr`、`logger`、`fs`、`linux`、`net`）。

当 QEMU 测试失败时，请检查 `target/tests/<triple>/<profile>/` 对应目录中的 `serial.log` 与 `qemu.log`。

## 选择验证范围

根据修改层次选择对应的本地验证范围：

- **共享类型或内核逻辑**：运行 `cargo xtask check --host` 及相关 `cargo xtask test <arch>` 过滤用例。
- **架构或硬件实现**：运行 `cargo xtask check --baremetal <arch>` 及对应的 `arch/tests/` 镜像（`paging`、`allocator`、`trap`、`execution`、`timer`、`interrupt`）。
- **系统服务或运行时**：运行 `cargo xtask check --host`、`cargo xtask check --baremetal <arch>` 及对应的 `--filter interrupt::...` QEMU 用例。
- **手册修改**：运行 `cargo xtask book`（或 `cargo xtask book serve`）。
