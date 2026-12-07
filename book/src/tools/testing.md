# Testing and Debugging

Arona's tests verify observable behavior and post-failure resource state from the public entry point of each layer.
Parsing and data-structure tests run on the host, kernel mechanisms run in `arona-arch` QEMU test images, and user-space runtime and service tests run as isolated component programs inside QEMU.

## Host Checks and Tests

Run the full host check suite (formatting, Clippy, host tests, and `rustdoc`) with:

```sh
cargo xtask check --host
```

To run only the host integration tests:

```sh
cargo xtask test host
```

`cargo xtask test host` runs `cargo test --locked --workspace --tests --features arona-devmgr/host-tests,arona-fs/host-tests`.
You can also target an individual host test binary directly, for example:

```sh
cargo test --locked -p arona-arch --test boot
```

Host tests cover `abi` encoding/validation, `kernel` DTB/logger/syscall unit-level integration scenarios in `kernel/tests/`, `arona-arch` boot and initramfs parsing, and host-capable `devmgr`/`fs` logic.

## Bare-Metal QEMU Tests

Architecture and system scenarios that require real page tables, trap vectors, thread switching, timers, interrupts, or VirtIO devices live in `arch/tests/`, `testkit/`, and `components/*/tests/`.

Run them through `xtask`:

```sh
cargo xtask test riscv64 --release
cargo xtask test loongarch64 --release --filter execution::kernel::ipc
cargo xtask test riscv64 --list
```

How the harness works:

- `#[testkit::ktest]` registers a safe `fn()` in an `arona-arch` test target (`paging`, `allocator`, `trap`, `execution`, `timer`, `interrupt`, `kperf`).
- `cargo xtask test` builds each test image, lists its cases, and launches a fresh QEMU instance for every matching case so global state never leaks across tests.
- Cases that intentionally trigger fatal exceptions declare expected diagnostic strings via `#[testkit::ktest("diagnostic", ...)]`, which must appear on the serial console after the case starts.
- User-space test programs (`components/runtime/tests/`, `components/devmgr/tests/`, `components/logger/tests/`, `components/fs/tests/`, `components/linux/tests/`, `components/net/tests/`, `components/net/lwip/`) are built and launched by named cases in the `interrupt` test image.
- `xtask` saves `serial.log`, `qemu.log`, and `results.json` under `target/tests/<triple>/<profile>/`. An unexpected panic, early QEMU exit, missing expected diagnostic, or timeout fails the case.

Before merging changes, also run the bare-metal Clippy check for the target architecture(s):

```sh
cargo xtask check --baremetal riscv64
cargo xtask check --baremetal loongarch64
```

## CI Verification Matrix

`.github/workflows/ci.yml` runs four stages using the pinned CI container image:

1. **Check**: `cargo xtask check --host`.
2. **Build** (`riscv64` and `loongarch64`): debug and release `cargo xtask build`, `cargo xtask check --baremetal`, `cargo xtask package-net-test`, `cargo xtask package-linux-test --release`, and linking checks for `arona-lwip` (`loopback`) and `arona-devmgr` (`net`).
3. **QEMU** (`riscv64` and `loongarch64`, `debug` and `release`): runs `cargo xtask test` across all cases (with 900s per-case timeout in release and 5400s in debug) and uploads `target/tests/**/*.log` and `*.json` artifacts.
4. **Book**: `cargo xtask book`.

## Performance Cases and Instruction Counting

Performance cases use `#[testkit::kperf]` on `fn(&mut testkit::perf::Perf)` and measure guest instruction dispatches inside `perf.iter(|| ...)`.
Both kernel cases (`--case kperf`) and user-space cases (`--case runtime`, `--case fs`, `--case linux`) share the same discovery, `--filter`, `--iterations`, and `--mode count|profile` options.

```sh
cargo xtask perf run riscv64 --release --list
cargo xtask perf run riscv64 --release --filter ipc:: --iterations 100
cargo xtask perf run riscv64 --release --case calibration --mode profile
```

See [xtask Command Reference](xtask.md#performance-commands) for `perf run`, `perf report`, `perf diff`, and `--case system` options.

## Storage, Network, and Linux Fixtures

- **Ext4 disk images**: Filesystem and Linux scenarios mount an ext4 image from a VirtIO block device. Compatible images use 1024-, 2048-, or 4096-byte blocks, 128- or 256-byte inodes, 32-bit block counts, and an active journal (`has_journal`). `xtask` prepares these fixtures automatically during `cargo xtask test`.
- **VirtIO net frames**: `components/devmgr/tests/net/` exercises a real QEMU VirtIO net device against a host peer connected over QEMU's socket network backend and QMP (`--filter interrupt::net`). No host TAP interface is required.
- **Linux block device tests**: `--filter interrupt::linux` attaches both an ext4 disk and an MBR-partitioned second disk, and drives `/bin/linux-block` and terminal input scenarios.

## Debugging and Boot Logs

When booting the normal system with `cargo xtask run <riscv64|loongarch64> [--release]`:

- The `arch` entry point logs CPU and DTB discovery first, followed by kernel subsystem initialization (memory, trap, interrupt controller, timers, scheduler).
- `Started init` confirms that the initial user-space `init` Task and thread have started.
- `System services ready` indicates that `init` has launched the base services (`devmgr`, `logger`, `fs`, `linux`, `net`).

For failing QEMU tests, inspect the per-case `serial.log` and `qemu.log` under `target/tests/<triple>/<profile>/`.

## Choosing Verification Scope

Match your local verification to the layers you modify:

- **Shared types or kernel logic**: `cargo xtask check --host` and relevant `cargo xtask test <arch>` filters.
- **Architecture or hardware changes**: `cargo xtask check --baremetal <arch>` and the corresponding `arch/tests/` images (`paging`, `allocator`, `trap`, `execution`, `timer`, `interrupt`).
- **System services or runtime**: `cargo xtask check --host`, `cargo xtask check --baremetal <arch>`, and the matching `--filter interrupt::...` QEMU cases.
- **Handbook changes**: `cargo xtask book` (or `cargo xtask book serve`).
