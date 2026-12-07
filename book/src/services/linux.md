# Linux Compatibility Layer

`arona-linux` (`linux`) enables unmodified RISC-V and LoongArch Linux ELF binaries (including dynamic executables and `#!` scripts) to run on Arona without adding Linux ABI semantics to the kernel.
It acts as a user-space compatibility monitor: it loads guest binaries, manages Linux process/file/memory state, and translates Linux system calls into native `fs`, `net`, `devmgr`, and kernel operations.

## Execution Model: Restricted Mode and Fast Filters

`linux` supervises guest processes using the kernel's Restricted Mode (`kernel/src/restricted/`) rather than running Linux syscall handlers in kernel space:
1. For each guest process, `linux` creates a `SupervisedTask` with `Rights::MANAGE_RESTRICTED` and restricts its user address bounds (`restrict_bounds` to `0x1_0000..RESTRICTED_END`).
2. Each guest thread is paired with a `Handle<Restricted>` object.
3. The `linux` service runs a `Port`-driven event loop and inline scheduler (`KEY_CONTROL`, `KEY_SAMPLER` for load averages, `KEY_DEADLINE`, and `Events` for `fs`, `net`, `devmgr`, and timers), entering guest threads via `enter_full` / `enter_resume` for up to a 5 ms slice.

When a guest thread executes `ecall`/`syscall` or faults, the kernel exits Restricted Mode and returns control—along with `RestrictedState`—directly to `linux`.
`linux` inspects the registers, dispatches the Linux syscall, and either resumes the guest immediately or parks the thread as a pending operation while continuing to serve other guests and I/O events.

To avoid round-tripping to `linux` on hot paths, `linux` programs two kernel-assisted accelerations:
- **S-mode Fast Filters (`fast_filter.rs`)**: Per-process filter pages (`bind_fast_page`, `bind_fast_window`) let `kernel/src/restricted/filter.rs` satisfy constant queries (`getpid`, `getuid`, etc.), cached `fstat`, `/dev/zero` reads, `/dev/null` writes, and cached file-window reads/seeks directly in S-mode.
- **Dual-Arch vDSO (`vdso/`)**: An ELF64 vDSO image with a live clock data page is mapped into each guest for fast user-space time queries.

## Program Loading and Address Space

`linux` loads ELF64 `ET_EXEC` and `ET_DYN` (PIE) images, resolves `PT_INTERP` dynamic linkers, and handles `#!` script interpreters, placing `argc`, `argv`, `envp`, and the auxiliary vector (`AT_RANDOM`, vDSO base, etc.) on a guarded initial stack.

Each process's `AddressSpace` (`memory/`) tracks virtual memory areas (VMAs) and `ObjectType::Memory` frame spans:
- **Anonymous & Heap**: Demand-paged `brk` and `mmap`, `madvise(MADV_DONTNEED)`, `mprotect`, and `mremap`.
- **Copy-on-Write `fork`**: Private spans are downgraded to read-only across parent and child and copied on write fault.
- **File & Huge Mappings**: File-backed `mmap` (with 64 KiB fault-around and shared page cache via `fs`), `msync`, and 2 MiB `MAP_HUGETLB` / `/dev/hugepages` mappings.
- **System V Shared Memory (`shm.rs`)**: `shmget`, `shmat`, `shmdt`, and `shmctl`.

## VFS, Descriptors, and Networking

The `linux` VFS (`vfs/`) combines `fs` directory anchors with in-service virtual filesystems:
- **`/dev`**: `null`, `zero`, `random`/`urandom` (backed by `devmgr::rng` or kernel `Entropy`), `console`/`tty` (backed by `devmgr::uart` terminal sessions), `/dev/vd*` block devices and MBR partitions (via `devmgr::block`), and `/dev/mqueue`.
- **`/proc` and `/sys`**: On-open snapshots for process status, `/proc/mounts`, `/proc/net/*` (queried from `net::Control`), release metadata, and online CPUs.

Open file descriptors (`FileTable`) reference shared open file descriptions across `dup`, `fcntl`, and `fork`:
- **Storage & Mounting**: Byte/vectored I/O, `fsync`, `sendfile`, `statx`, `mount`/`umount2` (gated by both root credentials and the per-program `mount = true` grant from `/etc/init.toml`, using `init`'s delegated `fs::MountControl` channel).
- **Event & IPC Descriptors**: Pipes, `eventfd`, `timerfd`, `signalfd`, POSIX message queues (`mqueue.rs`), and `epoll` (level-triggered, edge-triggered, `EPOLLONESHOT`, and nested polling).
- **Sockets**: IPv4/IPv6 TCP and UDP over `net` (loopback) and in-service `AF_UNIX` `socketpair` (`SOCK_STREAM` and `SOCK_DGRAM`).

## Processes, Threads, and Signals

`linux` maintains a unified PID/TID/PGID/SID namespace (`process/namespace.rs`), implementing `clone`/`fork`/`vfork`/`execve`/`wait4`, futexes (`process/futex.rs`), scheduling/affinity, and POSIX signal delivery, masks, and signal frames (`process/signal/`).

For how `init` configures and launches Linux programs, see [Core System Services](core.md).
