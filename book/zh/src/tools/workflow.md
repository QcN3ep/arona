# 开发工作流

本章介绍在 Arona 中进行日常编译、检查、运行与文档编写的标准工作流。

## 日常编译与运行循环

修改内核或用户态服务后，使用 `xtask` 重新构建服务、打包 initramfs、编译内核 ELF 并在 QEMU 中启动：

```sh
cargo xtask build riscv64 --release
cargo xtask run riscv64 --release
```

将 `riscv64` 替换为 `loongarch64` 即可切换到 LoongArch 平台；省略 `--release` 则使用 debug 配置。

一次 `build` 或 `run` 按以下四个步骤执行：

1. 使用 `--locked` 与 `-Zbuild-std` 编译 `init`、`devmgr`、`logger`、`fs`、`linux` 与 `net`，并剥离各服务 ELF 的符号表。
2. 将服务 ELF、`/dev/hugepages`、`/dev/shm` 以及可选的 `--rootfs` 目录内容打包为 `newc` 格式 CPIO 归档（`initramfs.cpio`）。
3. 设置 `ARONA_INITRAMFS` 并构建 `arona-arch`（`arch`），默认内嵌归档，传入 `--initramfs external` 时则生成独立模式内核。
4. 若为 `run`，则启动 `qemu-system-riscv64` 或 `qemu-system-loongarch64` 加载内核（`external` 模式下附加 `-initrd`）。

## 快速本地检查

针对单个 crate 迭代时可直接调用 `cargo check`，提交前再运行完整的 `xtask check` 门禁：

```sh
cargo check --locked -p arona-arch --features baremetal --target riscv64gc-unknown-none-elf
cargo check --locked -p arona-init --features baremetal --target loongarch64-unknown-none
```

推送或合入前请执行：

```sh
cargo xtask check --host
cargo xtask check --baremetal riscv64
cargo xtask check --baremetal loongarch64
```

各项检查的具体内容请参阅[代码检查与规范](../contributing/checks.md)。

## 自定义 Rootfs 与 Initramfs

如需向启动归档中加入额外程序、配置文件（如 `/etc/init.toml`）或符号链接，可使用 `--rootfs`：

```sh
cargo xtask run riscv64 --release --rootfs ./rootfs
```

`xtask` 会相对当前工作目录解析 `--rootfs` 路径，并保留 Unix 文件权限（Linux 兼容加载器会检查可执行权限位）。

若需单独检查或复用归档而不启动 QEMU：

```sh
cargo xtask package-init loongarch64 --release --rootfs ./rootfs
cargo xtask build loongarch64 --release --initramfs external --rootfs ./rootfs
cargo xtask package-linux-test riscv64 --release
cargo xtask package-net-test riscv64 --release
```

## 定位构建产物与隔离缓存

默认情况下，Cargo 与 `xtask` 将产物输出到 `target/<triple>/<debug|release>/`：

- `arch`：内核 ELF
- `init`、`devmgr`、`logger`、`fs`、`linux`、`net`：用户态服务 ELF
- `initramfs.cpio`（以及 `initramfs-linux-test.cpio`、`initramfs-net-test.cpio`）：打包后的归档文件

通过 `CARGO_TARGET_DIR` 可为不同构建任务指定独立缓存目录（相对路径由 `xtask` 基于工作区根目录解析）：

```sh
CARGO_TARGET_DIR=target/work cargo xtask build riscv64 --release
```

## Git 分支与验证流程

开发工作应在非 `main` 分支上进行，并以线性历史合入 `main`：

1. 从 `main` 拉出特性或修复分支。
2. 在同一提交中同步完成功能改动、对应测试与文档更新。
3. 运行 `cargo xtask check --host`、`cargo xtask check --baremetal <arch>` 以及相关的 `cargo xtask test <arch>` 用例。
4. 使用简洁的英文祈使句编写提交信息。

提交格式与审查要求请参阅[贡献与手册维护指南](../contributing/guidelines.md)。

## 手册工作流

本地构建或实时预览双语手册：

```sh
cargo xtask book
cargo xtask book serve --open
cargo xtask book serve --zh --open
```

`cargo xtask book` 会同时构建英文手册（`book/src/` -> `target/book/html/`）与中文手册（`book/zh/src/` -> `target/book/html/zh/`）。
双语同步与发布规范请参阅[贡献与手册维护指南](../contributing/guidelines.md)。
