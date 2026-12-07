# xtask Command Reference

`xtask` is the host build, packaging, verification, and documentation tool for the Arona workspace.
`.cargo/config.toml` defines `cargo xtask` as an alias for `cargo run --package xtask --`.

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

## Kernel and Archive Commands

| Command | Purpose |
|---|---|
| `build` | Compile user-space services, package `initramfs.cpio`, and build the `arch` kernel ELF |
| `run` | Run `build`, then boot the kernel in QEMU |
| `package-init` | Compile user-space services and write the normal boot archive `initramfs.cpio` |
| `package-linux-test` | Build and package the Linux compatibility test archive `initramfs-linux-test.cpio` |
| `package-net-test` | Build and package the native network service test archive `initramfs-net-test.cpio` |

All five commands require a target architecture (`riscv64` or `loongarch64`) and accept the following options:

| Option | Default | Meaning |
|---|---|---|
| `--release` | Disabled (debug) | Build user-space services and the kernel with the release profile |
| `--initramfs embedded\|external` | `embedded` | Embed the initramfs inside the kernel image or pass it separately via QEMU `-initrd` |
| `--rootfs PATH` | None | Append files, directories, and symbolic links from a host directory into the CPIO archive |
| `--net` | Disabled | Attach a modern VirtIO PCI NIC (`virtio-net-pci`, MAC `52:54:00:12:34:56`) with QEMU user networking when running |

Examples:

```sh
cargo xtask build riscv64 --release
cargo xtask run loongarch64 --release --initramfs external --net
cargo xtask package-init riscv64 --rootfs ./rootfs
cargo xtask package-linux-test riscv64 --release
cargo xtask package-net-test loongarch64 --release
```

`package-init` builds the six base components (`init`, `devmgr`, `logger`, `fs`, `linux`, `net`), strips their symbols, and writes them under `bin/` in a `newc` CPIO archive together with `/dev`, `/dev/hugepages`, `/dev/shm`, and any `--rootfs` entries.
`package-linux-test` and `package-net-test` omit `init` and bundle their respective test programs and fixtures instead.

When `run` starts QEMU, it uses `-M virt -m 256M -smp 1 -nographic -monitor none -nic none`, passes `-bios default` on `riscv64`, and attaches `virtio-rng-pci,disable-legacy=on`.
If `--net` is passed, QEMU also receives `-netdev user,id=net0` and the `virtio-net-pci` device.

## Check Commands

```sh
cargo xtask check --host
cargo xtask check --baremetal riscv64
cargo xtask check --baremetal loongarch64
```

`cargo xtask check --host` runs the host verification suite:

1. `cargo fmt --all -- --check`
2. `cargo clippy --locked --workspace --all-targets --features arona-devmgr/host-tests,arona-fs/host-tests -- -D warnings --force-warn clippy::too_many_lines`
3. `cargo test --locked --workspace --features arona-devmgr/host-tests,arona-fs/host-tests`
4. `cargo doc --locked --no-deps` with `RUSTDOCFLAGS="-D warnings"` for `--workspace`, and for `arona-kernel` targeting both `riscv64gc-unknown-none-elf` and `loongarch64-unknown-none`

`cargo xtask check --baremetal <riscv64|loongarch64>` runs `cargo clippy --locked` with `-Zbuild-std=core,alloc,compiler_builtins -Zbuild-std-features=compiler-builtins-mem` and `-D warnings --force-warn clippy::too_many_lines` across:

1. All workspace libraries and binaries excluding `xtask`, with bare-metal features enabled (reusing `ARONA_INITRAMFS` or `target/<triple>/debug/initramfs.cpio` if present, or running `package-init` in debug mode first)
2. The `arona-arch` bare-metal test targets (`paging`, `allocator`, `trap`, `execution`, `timer`, `interrupt`, `kperf`, `perf`)
3. The user-space crate test targets (`arona-runtime`, `arona-devmgr`, `arona-logger`, `arona-fs`, `arona-linux`, `arona-lwip`, `arona-net`) with `arona-runtime/program` and their `baremetal` features

See [Code Checks and Style](../contributing/checks.md) for the lint configuration and source restrictions enforced by these checks.

## Test Commands

```sh
cargo xtask test host [--release] [--filter NAME] [--list]
cargo xtask test <riscv64|loongarch64> [--release] [--filter NAME] [--list] [--timeout SECONDS]
```

- `host` runs `cargo test --locked --workspace --tests --features arona-devmgr/host-tests,arona-fs/host-tests` (`--timeout` is rejected for `host`).
- `riscv64` and `loongarch64` build the `arona-arch` test images (`paging`, `allocator`, `trap`, `execution`, `timer`, `interrupt`, `kperf`), discover non-performance cases, and run each selected case in an isolated QEMU instance.
- `--filter NAME` matches test names containing `NAME`; `--list` prints matching cases without running them.
- `--timeout SECONDS` overrides the per-case QEMU timeout (default: `900` seconds for `--release`, `5400` seconds for debug).
- Results, `results.json`, `serial.log`, and `qemu.log` are written under `target/tests/<triple>/<profile>/`.

See [Testing and Debugging](testing.md) for test organization and fixture details.

## Performance Commands

```sh
cargo xtask perf run <riscv64|loongarch64> [OPTIONS]
cargo xtask perf report DIRECTORY
cargo xtask perf diff BEFORE AFTER
```

`perf run` collects guest instruction dispatches (via a QEMU TCG plugin using plugin API 7) or hotspot profiles:

| Option | Default | Meaning |
|---|---|---|
| `--case` | `kperf` | Select `kperf`, `runtime`, `fs`, `linux`, `calibration`, or `system` |
| `--mode` | `count` | Collect total counts (`count`) or per-instruction hotspot profiles (`profile`) |
| `--filter NAME` | Empty | Filter named cases (`kperf`, `runtime`, `fs`, `linux` without `--artifacts`) |
| `--list` | Disabled | List matching cases without running QEMU |
| `--iterations N` | `1` | Number of iterations inside the `Perf::iter` measurement interval |
| `--release` | Disabled | Build guest targets with `--release` |
| `--artifacts DIRECTORY` | None | Rerun a previously saved run directory without rebuilding the guest |
| `--timeout SECONDS` | `30` | Per-run QEMU timeout in seconds |

When `--case system` is used without `--artifacts`, `perf run` also accepts `--kernel ELF`, `--initramfs CPIO`, `--start SYMBOL`, `--end SYMBOL`, `--success TEXT`, `--workload NAME`, `--units N`, `--image ARCHIVE_PATH=ELF` (repeatable), and `--disk PATH` (repeatable).

- `perf report DIRECTORY` generates offline hotspot reports (`report.md`, `report.json`, `instructions.md`, `report.log`) from a completed `--mode profile` run.
- `perf diff BEFORE AFTER` compares two compatible saved runs and writes `diff.md`, `diff.json`, and `diff.log` into `AFTER`.

## Handbook Commands

```sh
cargo xtask book [build] [OPTIONS]
cargo xtask book serve [--zh] [OPTIONS]
```

- `cargo xtask book` (or `cargo xtask book build`) runs `mdbook build` on both the English book (`book/`, outputting to `target/book/html/`) and the Chinese book (`book/zh/`, outputting to `target/book-zh/html/`), then copies the Chinese HTML output into `target/book/html/zh/`.
- `cargo xtask book serve` runs `mdbook serve` for the English book; pass `--zh` to serve `book/zh/` instead.
- Any additional options (such as `--open`, `--hostname`, or `--port`) are forwarded to `mdbook`.

See [Contributing and Handbook Maintenance](../contributing/guidelines.md) for handbook conventions and tool requirements.

## Toolchain, Environment Variables, and Artifacts

All builds use the Rust toolchain pinned in `rust-toolchain.toml` (`nightly-2025-05-20` with `rustfmt`, `clippy`, `rust-src`, `riscv64gc-unknown-none-elf`, and `loongarch64-unknown-none`) and pass `--locked` to Cargo.
`.cargo/config.toml` configures `-C target-feature=-lsx,-lasx` for `loongarch64-unknown-none` so `std` builds match QEMU's default CPU.

| Environment variable | Purpose |
|---|---|
| `CARGO_TARGET_DIR` | Overrides the Cargo output directory (relative paths are resolved against the workspace root) |
| `ARONA_INITRAMFS` | Path to the CPIO archive embedded by `arona-arch` when `embedded-initramfs` is enabled |
| `CC` | Host C compiler used by `xtask perf` to compile the QEMU TCG plugin |
| `PATH` | Locates `cargo`, `qemu-system-riscv64`, `qemu-system-loongarch64`, `mdbook`, and LLVM tools |

By default, build artifacts are placed under:

| Target | Artifact directory (`PROFILE` = `debug` or `release`) |
|---|---|
| `riscv64` | `target/riscv64gc-unknown-none-elf/PROFILE/` |
| `loongarch64` | `target/loongarch64-unknown-none/PROFILE/` |
