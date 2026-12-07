# Getting Started

This chapter walks through setting up the toolchain, building Arona, booting it in QEMU, and running the host and system test suites.

## Prerequisites

1. **Rust Toolchain**: `rust-toolchain.toml` pins `nightly-2025-05-20` with `rustfmt`, `clippy`, `rust-src`, and bare-metal targets `riscv64gc-unknown-none-elf` and `loongarch64-unknown-none`. Rustup installs these automatically when you run `cargo` inside the repository.
2. **QEMU**: Install `qemu-system-riscv64` and `qemu-system-loongarch64` to boot and test the respective architectures.
3. **C Cross-Compiler (for `components/net/lwip`)**: A `riscv64` / `loongarch64` C compiler (such as `riscv64-linux-gnu-gcc` or `clang` with `lld`) is required when building the lwIP networking service.
4. **Documentation Tools (optional)**: `mdbook` and `mdbook-admonish` are used by `cargo xtask book` to build this handbook.

## Building and Running in QEMU

Use `cargo xtask` from the repository root. Both `riscv64` and `loongarch64` are supported, and `--release` selects release optimization:

```sh
# Build user-space services, initramfs, and the kernel ELF
cargo xtask build riscv64 --release
cargo xtask build loongarch64 --release

# Build and boot in QEMU
cargo xtask run riscv64 --release
cargo xtask run loongarch64 --release
```

Omit `--release` for debug builds. On QEMU `virt`, `riscv64` boots directly from firmware into `_start` with a Device Tree Blob (DTB), while `loongarch64` receives a QEMU UEFI-style `SystemTable` carrying the FDT and optional initrd configuration tables.

## Running Verification Suites

Run formatting, workspace lints, host tests, and QEMU integration tests before submitting changes:

```sh
# 1. Formatting
cargo fmt --all -- --check

# 2. Workspace Clippy (warnings denied)
cargo clippy --locked --workspace --all-targets -- \
  -D warnings --force-warn clippy::too_many_lines

# 3. Host integration tests
cargo test --locked --workspace --tests

# 4. QEMU full-system integration tests
cargo xtask test riscv64 --release
cargo xtask test loongarch64 --release

# 5. Build the English and Chinese handbook
cargo xtask book
```

For additional `xtask` subcommands (such as `check`, `perf`, and packaging test images), see the [xtask Command Reference](../tools/xtask.md) and [Testing and Debugging](../tools/testing.md).
