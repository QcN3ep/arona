# Storage and Networking Services

Storage and networking in Arona are implemented as isolated user-space services—`fs` and `net`—built on `arona-runtime` and `devmgr` device sessions.

## File Service (`fs`)

`arona-fs` (`fs`) manages the system's file namespace, mount table, and storage backends inside a single `Port`-driven event loop (`Rights::CREATE_PORT`).

### Namespace and Backends

`fs` unifies multiple backends behind a single path namespace (`fs::namespace`):
- **Boot Archive (`archive`)**: Read-only initial filesystem backed by the boot `ObjectType::Memory` frames handed off by `init`.
- **In-Memory Filesystems**: `tmpfs` (mounted at `/tmp` and `/dev/shm`) and `hugepages` (mounted at `/dev/hugepages` with 2 MiB-aligned `Memory` backing).
- **Disk Filesystems**: `ext4` (supporting extents, journaling, recovery, and checksums) and `fat32`, operating over `devmgr::block::Session` (`block::Disk`) with an internal block cache.

### Capability-Scoped Mounting and Sessions

Access to `fs` is split across distinct channel roles:
- **`fs::Control`**: Held exclusively by `init` for administrative mounts (`MountOwner::Service`, such as `/tmp`, `/dev/shm`, `/dev/hugepages`, and `/var`) and creating new client connections.
- **`fs::MountControl`**: Created via `Control::mount_control` and delegated to `linux` so guest-initiated mounts (`MountOwner::User`) are tracked separately by owner and cannot replace or modify the read-only boot archive.
- **`fs::Client`, `fs::File`, `fs::Directory`**: Per-session channels for path resolution (`Walk`), metadata queries, directory enumeration, and file I/O.

### Frame-Based Data Transfer

Rather than copying large file payloads inline through IPC message words, `fs` exchanges `ObjectType::Memory` handles and shared `RecordPool` windows with clients.
This allows both native services and the Linux compatibility layer's page cache and `mmap` implementation to share or map file-backed frames directly.

## Networking Service (`net`)

`arona-net` (`net`) isolates the TCP/IP stack in its own `Task`, decoupling protocol state from both device drivers and application processes.

### Architecture and Stack Integration

`net` embeds `lwip` (`components/net/lwip`, `arona-lwip`) behind a safe Rust service wrapper (`#![forbid(unsafe_code)]` in `net` itself).
At startup, `init` seeds the stack using either a `devmgr::rng` hardware session or the kernel `Entropy` handle.
`net` currently operates the local loopback interface (`127.0.0.1` and `::1`); attaching external `devmgr::net` Ethernet sessions is planned.

### Client and Socket Model

`net` exposes:
- **`net::Control`**: Used by `init` to attach new `net::Client` sessions and by `linux` (for `/proc/net/*`) to query live `Table` snapshots of network interfaces and active sockets.
- **`net::Client` and `net::Socket`**: Provide IPv4 and IPv6 TCP/UDP socket creation, binding, listening, connecting, datagram/stream I/O, socket options, and `PendingReadiness` subscriptions.

Each `net::Socket` permits one outstanding asynchronous operation at a time; if a call times out, the in-flight operation is preserved and can be resumed via `Socket::complete` without re-executing I/O.

For how the Linux compatibility layer consumes `fs` and `net`, see [Linux Compatibility Layer](linux.md).
