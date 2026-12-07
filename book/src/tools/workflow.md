# Development Workflow

This chapter describes the day-to-day workflow for building, checking, running, and documenting changes in Arona.

## Daily Build and Run Loop

After modifying the kernel or a user-space service, use `xtask` to rebuild the services, package the initramfs, compile the kernel ELF, and boot in QEMU:

```sh
cargo xtask build riscv64 --release
cargo xtask run riscv64 --release
```

Replace `riscv64` with `loongarch64` to target LoongArch, or omit `--release` for a debug build.

A `build` or `run` invocation executes in four steps:

1. Compiles `init`, `devmgr`, `logger`, `fs`, `linux`, and `net` with `--locked` and `-Zbuild-std`, stripping symbols from each service ELF.
2. Packages the service ELFs, `/dev/hugepages`, `/dev/shm`, and any `--rootfs` files into a `newc` CPIO archive (`initramfs.cpio`).
3. Builds `arona-arch` (`arch`) with `ARONA_INITRAMFS` pointing to the archive (embedded by default, or standalone with `--initramfs external`).
4. For `run`, launches `qemu-system-riscv64` or `qemu-system-loongarch64` with the built kernel (and `-initrd` if `--initramfs external`).

## Fast Local Checks

While iterating on a single crate, run `cargo check` directly, then run the full `xtask check` gates before committing:

```sh
cargo check --locked -p arona-arch --features baremetal --target riscv64gc-unknown-none-elf
cargo check --locked -p arona-init --features baremetal --target loongarch64-unknown-none
```

Before pushing or merging, run:

```sh
cargo xtask check --host
cargo xtask check --baremetal riscv64
cargo xtask check --baremetal loongarch64
```

See [Code Checks and Style](../contributing/checks.md) for what each check validates.

## Customizing Rootfs and Initramfs

To include extra binaries, configuration files (such as `/etc/init.toml`), or symbolic links in the boot archive, pass `--rootfs`:

```sh
cargo xtask run riscv64 --release --rootfs ./rootfs
```

`xtask` resolves `--rootfs` relative to your current working directory and preserves Unix file permissions (including executable bits required by the Linux compatibility loader).

To inspect or reuse archives without booting QEMU:

```sh
cargo xtask package-init loongarch64 --release --rootfs ./rootfs
cargo xtask build loongarch64 --release --initramfs external --rootfs ./rootfs
cargo xtask package-linux-test riscv64 --release
cargo xtask package-net-test riscv64 --release
```

## Locating Artifacts and Isolating Target Caches

By default, Cargo and `xtask` place outputs in `target/<triple>/<debug|release>/`:

- `arch`: the kernel ELF
- `init`, `devmgr`, `logger`, `fs`, `linux`, `net`: user-space service ELFs
- `initramfs.cpio` (or `initramfs-linux-test.cpio`, `initramfs-net-test.cpio`): packaged archives

Set `CARGO_TARGET_DIR` to keep a separate build cache (resolved relative to the workspace root by `xtask`):

```sh
CARGO_TARGET_DIR=target/work cargo xtask build riscv64 --release
```

## Git Branching and Verification

Develop on a non-`main` branch and integrate into `main` with a linear history:

1. Create a feature or fix branch from `main`.
2. Implement changes together with their corresponding tests and documentation updates.
3. Run `cargo xtask check --host`, `cargo xtask check --baremetal <arch>`, and the relevant `cargo xtask test <arch>` scenarios.
4. Write concise, imperative English commit messages.

See [Contributing and Handbook Maintenance](../contributing/guidelines.md) for commit message format and review rules.

## Handbook Workflow

Preview or build the bilingual handbook locally:

```sh
cargo xtask book
cargo xtask book serve --open
cargo xtask book serve --zh --open
```

`cargo xtask book` builds both the English handbook (`book/src/` -> `target/book/html/`) and the Chinese handbook (`book/zh/src/` -> `target/book/html/zh/`).
See [Contributing and Handbook Maintenance](../contributing/guidelines.md) for keeping both languages synchronized.
