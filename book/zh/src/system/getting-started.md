# 快速开始

本章介绍如何配置开发环境、构建 Arona、在 QEMU 中启动系统，以及运行宿主机与全系统测试套件。

## 环境准备

1. **Rust 工具链**：仓库根目录的 `rust-toolchain.toml` 锁定了 `nightly-2025-05-20`，并包含 `rustfmt`、`clippy`、`rust-src` 以及 `riscv64gc-unknown-none-elf`、`loongarch64-unknown-none` 两个裸机目标。在仓库内执行 `cargo` 时，rustup 会自动安装对应组件。
2. **QEMU 模拟器**：安装 `qemu-system-riscv64` 和 `qemu-system-loongarch64`，用于对应架构的启动与系统测试。
3. **C 交叉编译器（用于 `components/net/lwip`）**：构建 lwIP 网络服务时需要可用的交叉编译工具链（如 `riscv64-linux-gnu-gcc` 或支持对应目标的 `clang`）。
4. **文档工具（可选）**：运行 `cargo xtask book` 构建本手册时需要 `mdbook` 与 `mdbook-admonish`。

## 构建并在 QEMU 中运行

在仓库根目录使用 `cargo xtask`。构建和运行命令均支持 `riscv64` 和 `loongarch64`，添加 `--release` 可启用发布模式优化：

```sh
# 构建用户态服务、initramfs 与内核 ELF
cargo xtask build riscv64 --release
cargo xtask build loongarch64 --release

# 构建并在 QEMU 中启动
cargo xtask run riscv64 --release
cargo xtask run loongarch64 --release
```

省略 `--release` 即为调试构建。在 QEMU `virt` 平台上，`riscv64` 由固件直接携带设备树（DTB）跳转至 `_start`；`loongarch64` 则通过 QEMU 的 UEFI 风格 `SystemTable` 传递 FDT 与可选的 initrd 配置表。

## 运行验证套件

在提交修改前，建议依次运行格式检查、静态检查、宿主机测试与 QEMU 集成测试：

```sh
# 1. 代码格式化检查
cargo fmt --all -- --check

# 2. 工作区 Clippy 检查（禁止警告）
cargo clippy --locked --workspace --all-targets -- \
  -D warnings --force-warn clippy::too_many_lines

# 3. 宿主机集成测试
cargo test --locked --workspace --tests

# 4. QEMU 全系统集成测试
cargo xtask test riscv64 --release
cargo xtask test loongarch64 --release

# 5. 构建中英文手册
cargo xtask book
```

关于 `check`、`perf`、打包测试镜像等更多子命令，请参阅 [xtask 命令参考](../tools/xtask.md) 与 [测试与调试](../tools/testing.md)。
