# xtask 命令参考

`xtask` 是 Arona 工作区内的宿主机构建、打包、验证与文档工具。
`.cargo/config.toml` 将 `cargo xtask` 定义为 `cargo run --package xtask --` 的别名。

```text
cargo xtask <build|run|package-init|package-linux-test|package-net-test> <riscv64|loongarch64> [--release] [--initramfs embedded|external] [--rootfs PATH] [--net]
cargo xtask check <--host|--baremetal <riscv64|loongarch64>>
cargo xtask test <host|riscv64|loongarch64> [--release] [--filter NAME] [--list] [--timeout SECONDS]
cargo xtask perf run <riscv64|loongarch64> [--case kperf|runtime|fs|linux|calibration|system] [--mode count|profile] [--filter NAME] [--list] [--iterations N] [--kernel ELF --initramfs CPIO --start SYMBOL --end SYMBOL --success TEXT --workload NAME --units N] [--image ARCHIVE_PATH=ELF] [--disk PATH] [--release] [--artifacts DIRECTORY] [--timeout SECONDS]
cargo xtask perf report DIRECTORY
cargo xtask perf diff BEFORE AFTER
cargo xtask book [build|serve] [OPTIONS]
cargo xtask help
```

## 内核与镜像打包命令

| 命令 | 作用 |
|---|---|
| `build` | 编译用户态系统服务、打包 `initramfs.cpio` 并构建 `arch` 内核 ELF |
| `run` | 先执行 `build`，随后在 QEMU 中启动内核 |
| `package-init` | 编译系统服务并生成常规启动归档 `initramfs.cpio` |
| `package-linux-test` | 构建并打包 Linux 兼容层集成测试归档 `initramfs-linux-test.cpio` |
| `package-net-test` | 构建并打包原生网络服务测试归档 `initramfs-net-test.cpio` |

以上五个命令均需指定目标架构（`riscv64` 或 `loongarch64`），并支持以下选项：

| 选项 | 默认值 | 含义 |
|---|---|---|
| `--release` | 未启用（debug） | 使用 release 配置编译用户态服务与内核 |
| `--initramfs embedded\|external` | `embedded` | 选择将 initramfs 内嵌至内核镜像，或通过 QEMU `-initrd` 外部传入 |
| `--rootfs PATH` | 无 | 将宿主机指定目录中的文件、目录与符号链接追加写入 CPIO 归档 |
| `--net` | 未启用 | 运行时挂载现代 VirtIO PCI 网卡（`virtio-net-pci`，MAC 为 `52:54:00:12:34:56`）及 QEMU 用户态网络 |

示例：

```sh
cargo xtask build riscv64 --release
cargo xtask run loongarch64 --release --initramfs external --net
cargo xtask package-init riscv64 --rootfs ./rootfs
cargo xtask package-linux-test riscv64 --release
cargo xtask package-net-test loongarch64 --release
```

`package-init` 会编译六个基础组件（`init`、`devmgr`、`logger`、`fs`、`linux`、`net`），剥离符号后写入 `newc` 格式 CPIO 归档的 `bin/` 目录，同时创建 `/dev`、`/dev/hugepages`、`/dev/shm` 并合并 `--rootfs` 内容。
`package-linux-test` 与 `package-net-test` 会跳过 `init`，改为打包各自的测试程序与数据夹具。

`run` 启动 QEMU 时使用 `-M virt -m 256M -smp 1 -nographic -monitor none -nic none`，在 `riscv64` 上传入 `-bios default`，并附加 `virtio-rng-pci,disable-legacy=on`。
若启用 `--net`，QEMU 还会额外附加 `-netdev user,id=net0` 与 `virtio-net-pci` 设备。

## 代码检查命令

```sh
cargo xtask check --host
cargo xtask check --baremetal riscv64
cargo xtask check --baremetal loongarch64
```

`cargo xtask check --host` 执行宿主机验证套件：

1. `cargo fmt --all -- --check`
2. `cargo clippy --locked --workspace --all-targets --features arona-devmgr/host-tests,arona-fs/host-tests -- -D warnings --force-warn clippy::too_many_lines`
3. `cargo test --locked --workspace --features arona-devmgr/host-tests,arona-fs/host-tests`
4. 设置 `RUSTDOCFLAGS="-D warnings"`，对 `--workspace` 以及分别针对 `riscv64gc-unknown-none-elf` 和 `loongarch64-unknown-none` 的 `arona-kernel` 运行 `cargo doc --locked --no-deps`

`cargo xtask check --baremetal <riscv64|loongarch64>` 使用 `-Zbuild-std=core,alloc,compiler_builtins -Zbuild-std-features=compiler-builtins-mem` 与 `-D warnings --force-warn clippy::too_many_lines`，对以下目标运行 `cargo clippy --locked`：

1. 除 `xtask` 外的全工作区库与二进制目标，启用裸机特性（优先复用 `ARONA_INITRAMFS` 或已存在的 `target/<triple>/debug/initramfs.cpio`，否则先执行 debug 模式 `package-init`）
2. `arona-arch` 的裸机测试目标（`paging`、`allocator`、`trap`、`execution`、`timer`、`interrupt`、`kperf`、`perf`）
3. 用户态 crate 的测试目标（`arona-runtime`、`arona-devmgr`、`arona-logger`、`arona-fs`、`arona-linux`、`arona-lwip`、`arona-net`），启用 `arona-runtime/program` 与各自 `baremetal` 特性

有关这些检查强制执行的 lint 配置与源码约束，请参阅[代码检查与规范](../contributing/checks.md)。

## 测试命令

```sh
cargo xtask test host [--release] [--filter NAME] [--list]
cargo xtask test <riscv64|loongarch64> [--release] [--filter NAME] [--list] [--timeout SECONDS]
```

- `host` 运行 `cargo test --locked --workspace --tests --features arona-devmgr/host-tests,arona-fs/host-tests`（`host` 不接受 `--timeout`）。
- `riscv64` 与 `loongarch64` 会构建 `arona-arch` 测试镜像（`paging`、`allocator`、`trap`、`execution`、`timer`、`interrupt`、`kperf`），发现非性能测试用例，并在独立的 QEMU 实例中逐个运行。
- `--filter NAME` 筛选名称包含 `NAME` 的用例；`--list` 仅列出匹配用例而不执行。
- `--timeout SECONDS` 覆盖单个 QEMU 用例的超时时间（默认：`--release` 为 `900` 秒，debug 为 `5400` 秒）。
- 结果、`results.json`、`serial.log` 与 `qemu.log` 保存在 `target/tests/<triple>/<profile>/` 下。

测试组织方式与夹具说明请参阅[测试与调试](testing.md)。

## 性能测量命令

```sh
cargo xtask perf run <riscv64|loongarch64> [OPTIONS]
cargo xtask perf report DIRECTORY
cargo xtask perf diff BEFORE AFTER
```

`perf run` 通过 QEMU TCG 插件（plugin API 7）采集 guest 指令分派计数或热点分布：

| 选项 | 默认值 | 含义 |
|---|---|---|
| `--case` | `kperf` | 选择 `kperf`、`runtime`、`fs`、`linux`、`calibration` 或 `system` |
| `--mode` | `count` | 采集总计数（`count`）或逐指令热点分布（`profile`） |
| `--filter NAME` | 空 | 按名称过滤用例（适用于未使用 `--artifacts` 的 `kperf`/`runtime`/`fs`/`linux`） |
| `--list` | 未启用 | 列出匹配用例而不启动 QEMU |
| `--iterations N` | `1` | `Perf::iter` 测量区间内的迭代次数 |
| `--release` | 未启用 | 使用 `--release` 构建目标程序 |
| `--artifacts DIRECTORY` | 无 | 复用已保存的运行目录重新执行，不重新编译 guest |
| `--timeout SECONDS` | `30` | 单次 QEMU 运行超时秒数 |

在未使用 `--artifacts` 且指定 `--case system` 时，`perf run` 还支持 `--kernel ELF`、`--initramfs CPIO`、`--start SYMBOL`、`--end SYMBOL`、`--success TEXT`、`--workload NAME`、`--units N`、`--image ARCHIVE_PATH=ELF`（可重复）与 `--disk PATH`（可重复）。

- `perf report DIRECTORY` 基于已完成的 `--mode profile` 运行结果离线生成热点报告（`report.md`、`report.json`、`instructions.md`、`report.log`）。
- `perf diff BEFORE AFTER` 对比两次兼容的已保存运行，并将 `diff.md`、`diff.json` 与 `diff.log` 写入 `AFTER` 目录。

## 手册命令

```sh
cargo xtask book [build] [OPTIONS]
cargo xtask book serve [--zh] [OPTIONS]
```

- `cargo xtask book`（或 `cargo xtask book build`）会依次对英文手册（`book/`，输出至 `target/book/html/`）和中文手册（`book/zh/`，输出至 `target/book-zh/html/`）执行 `mdbook build`，并将中文 HTML 产物复制到 `target/book/html/zh/`。
- `cargo xtask book serve` 启动英文手册本地预览服务；传入 `--zh` 则改为预览 `book/zh/`。
- 其余参数（如 `--open`、`--hostname`、`--port`）会原样透传给 `mdbook`。

手册规范与工具要求请参阅[贡献与手册维护指南](../contributing/guidelines.md)。

## 工具链、环境变量与构建产物

所有构建均使用 `rust-toolchain.toml` 固定的工具链（`nightly-2025-05-20`，包含 `rustfmt`、`clippy`、`rust-src`、`riscv64gc-unknown-none-elf` 与 `loongarch64-unknown-none`），并在 Cargo 调用中传入 `--locked`。
`.cargo/config.toml` 为 `loongarch64-unknown-none` 配置了 `-C target-feature=-lsx,-lasx`，使 `std` 构建与 QEMU 默认 CPU 特性保持一致。

| 环境变量 | 作用 |
|---|---|
| `CARGO_TARGET_DIR` | 覆盖 Cargo 输出目录（相对路径由 `xtask` 基于工作区根目录解析） |
| `ARONA_INITRAMFS` | 启用 `embedded-initramfs` 时供 `arona-arch` 嵌入的 CPIO 归档路径 |
| `CC` | `xtask perf` 编译宿主机 QEMU TCG 插件时使用的 C 编译器 |
| `PATH` | 查找 `cargo`、`qemu-system-riscv64`、`qemu-system-loongarch64`、`mdbook` 与 LLVM 工具 |

默认构建产物路径如下（其中 `PROFILE` 为 `debug` 或 `release`）：

| 目标架构 | 产物目录 |
|---|---|
| `riscv64` | `target/riscv64gc-unknown-none-elf/PROFILE/` |
| `loongarch64` | `target/loongarch64-unknown-none/PROFILE/` |
