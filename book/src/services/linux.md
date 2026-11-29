# Linux Compatibility Service

When running a Linux Shell, the program itself resides in a separate supervised Task, and the linux service is responsible for interpreting the Linux system calls it issues.
Opening a file connects to fs, terminal input and output connect to devmgr, while process identities, fds, signals, and Linux address space records are kept in the compatibility service.
The kernel hands the program's calls and exceptions to it through a TrapPort.

## Starting a Linux Program

init provides the service with file and network clients, a read-only kernel log, optional RTC and random number sessions, and the mount-control channel.
A preceding startup message grants SystemInfo and Entropy handles because the service session message already fills the IPC handle capacity.
The service samples the runnable-thread integral every five seconds and computes the load averages reported by `sysinfo`.
The execution request contains the program path, argv, envp, terminal session, and the mount grant.
`Control::start_run` returns an asynchronous call, and the request completes with an exit status after the program ends.

The loading process proceeds in stages:

1. Open the program through the file service and query its metadata, checking executable permission.
2. Read the file and verify an ELF64 `ET_EXEC` or `ET_DYN` image matching the current machine.
3. Allocate page frames for the loadable segments and copy the data, establishing R, RW, or RX mappings.
4. Construct argc, argv, envp, and the auxiliary vector on the user stack.
5. Create a Task supervised by the TrapPort and an initial thread, set the registers, and start it.

ELF checks include segment boundaries, non-overlapping page ranges, and the entry lying in an executable region.
Position-independent `ET_DYN` images receive an aligned load address.
If the image requests a `PT_INTERP` interpreter, the service loads it at a separate address and starts at its entry point.
The auxiliary vector describes the main program and the interpreter base, so the guest loader can process `PT_DYNAMIC`, relocate the images, and load shared libraries.
When the program file starts with `#!`, the service instead parses the interpreter path and its optional argument, restarts the load through the interpreter, and rewrites `argv` the same way `execve` does, so service startup runs scripts and their interpreters with the original arguments.
The initial stack has a guard page, and the data area contains the argument strings, environment, program header location, and auxiliary vector.
When a random number session is available, 16 bytes of random data are also generated for the startup stack and handed over as `AT_RANDOM`.

## Traps and Asynchronous Dispatch

When a Linux program traps, the kernel suspends the calling thread and publishes a `TrapFrame` (port token, `TrapInfo`, and inline general registers) to the `TrapPort`.
The compatibility service inspects the delivered general registers to obtain the Linux system call number and arguments, then dispatches to the corresponding module.
Fork, clone, and signal delivery query the scalar floating-point group on demand when preserving the interrupted context.
On completion, the return value or negative errno is written to the registers, and execution resumes through the `TrapPort` using the trap token.

For example, when the Shell waits for a line of terminal input, the delivered `Trap` context for `read` is saved as `Pending` together with the input request.
After a character arrives on the UART, the service continues this read, writes the data and return value back to the program, and then resumes execution.
Files, child processes, futexes, and timed waits are also saved as pending operations.
The main loop continues to handle control requests, Traps from other programs, and suspended operations.
Calls, timer events, terminal input, native thread exits, control requests, and the TrapPort report readiness through one Port.
Subscriptions remain installed until their owner's wait sources change; one-shot subscriptions are rearmed after processing their notification.
Completed calls use `resume_and_wait` to resume the guest and receive its next trap, including while another process has an active timer or asynchronous request.
The service retains one native trap output buffer and indexes native identities directly to their process and thread-vector position.
When a pipe completion makes a different process runnable, one ready context can carry that process into the combined exchange.
Signal installation and return also use deferred exchange.
Installation omits a floating-state write when it only saved an unchanged native snapshot into the signal frame; an explicit state restored before nested delivery remains supplied.
Signal return omits an all-zero floating group only when the native trap reports that the FPU is still unused. Active state and nonzero signal-frame edits are restored.
The service returns to external event handling after at most 256 traps or a five-millisecond slice, and polls local dependency changes at these boundaries.
When there is no progress, it waits on the Port; memory-operation deadlines and finite CPU limits share a native deadline timer.

| Implementation group | Corresponding content |
|---|---|
| `syscall/file/` | open, I/O, path, directory, metadata, pipe, poll, and terminal |
| `syscall/mqueue.rs` | POSIX message queues and queue attribute files |
| `vfs/` | Linux path traversal, mount views, and virtual filesystems |
| `syscall/socket/` | TCP and UDP sockets, local Unix socket pairs, messages, addresses, options, and pending I/O |
| `syscall/process/` | clone, exec, exit, wait, identity, thread, futex, scheduling, affinity, and membarrier |
| `syscall/memory/` | mmap, munmap, mprotect, mremap, and related memory operations |
| `syscall/shm.rs` | System V shared memory segments and control operations |
| `syscall/signal.rs` | signal system calls |
| `syscall/system/` | uname, clock, sleep, interval timers, and random numbers |

The dispatcher returns `ENOSYS` for unmatched calls.
Arguments, flags, and error conversions of recognized calls are checked by their handling modules.

## File Descriptors and Paths

The FileTable maps Linux fds to open file descriptions.
A description holds a file service File, Directory, pipe end, terminal, or socket, and duplicated fds share the corresponding open state.
Each fd also stores descriptor attributes such as close-on-exec.
An eventfd shares a counter across duplicated descriptors and inherited process descriptors.
Reads wait for a nonzero counter, and writes wait for enough room in the counter.
Nonblocking operations report `EAGAIN` when they would wait.
The Linux VFS combines native file service directories with local `/dev`, `/proc`, and `/sys` filesystems.
Path operations share one resolver for working directories, directory descriptors, symbolic links, and mount boundaries.
Native directories retain their file service handles across rename, while virtual directories enumerate process, queue, and device registries.
Directory descriptors share their cursor across duplication and fork. Rewinding refreshes the directory contents.
The native file service exposes volume information and does not interpret Linux virtual paths.

Selected files under `/proc` and `/sys` expose read-only snapshots taken when the descriptor is opened.
These include process status and arguments, mount information, the release version, and the online CPU list.
Virtual character descriptions implement `/dev/null` and `/dev/zero`, while `/dev/random` and `/dev/urandom` read from the configured random number session.
`/dev/console` and `/dev/tty` open the terminal that owns the calling process, so console reads, writes, and ioctls use the same line discipline as the standard streams.

## Kernel Log

`init` transfers a read-only `KernelLog` handle to the Linux service, and the `syslog` call reads the same 64 KiB kernel ring that logger consumes.
Each record is formatted as `<level>[seconds.microseconds] target: message` before it is copied to the guest.
`SYSLOG_ACTION_SIZE_BUFFER` reports the ring capacity.
`READ` consumes bytes through a service-wide cursor, and `SIZE_UNREAD` reports the remaining bytes.
The cursor records the kernel sequence and the byte position within a partially read record, so eviction advances it to the oldest retained record.
`READ_ALL` returns the newest visible bytes that fit without moving this cursor.
`READ_CLEAR` returns those bytes and clears their visibility for later snapshots.
`CLEAR` has the same clearing effect without returning text.
These two operations leave the consuming cursor and the kernel ring intact.
This compatibility layer has no capability sets, so effective uid zero stands in for `CAP_SYSLOG`.
Only `OPEN` and `CLOSE` are available to unprivileged processes; control and read actions return `EPERM` otherwise.
Console level actions report `EINVAL` because the service does not own the physical console.
Invalid actions and lengths return `EINVAL`, and an unusable destination buffer returns `EFAULT`.

## Network Tables

`/proc/net/dev`, `/proc/net/route`, `/proc/net/tcp`, `/proc/net/tcp6`, `/proc/net/udp`, `/proc/net/udp6`, and `/proc/net/unix` are read-only snapshots taken when a descriptor is opened.
Socket rows come from the network service's live session table and use the Linux text layout with hexadecimal addresses, ports, states, uid, and inode.
TCP listeners report state `0A`, established connections report `01`, and unconnected or closed entries report `07`.
Interface rows come from lwIP's interface list, and `/proc/net/route` derives a connected route from each IPv4 address and netmask.
The loopback-only stack does not track interface byte counters yet, so the `/proc/net/dev` counters are zero.
No Unix-domain sockets are implemented, so `/proc/net/unix` contains only its header.
`/proc/net` can be opened and enumerated as a directory. An unknown name below the virtual mounts returns `ENOENT`.

Block devices not already mounted by init appear as `/dev/vda`, `/dev/vdb`, and so on.
Each disk also exposes its MBR primary partitions as `/dev/vda1` through `/dev/vda4` when the corresponding entry is present.
The compatibility service opens a real devmgr block session for every descriptor, and reads, writes, and seeks are relative to the selected disk or partition range.
Byte I/O is block-aligned inside the service and rejects offsets outside the session range with `EINVAL`.
`fstat` reports `S_IFBLK`, and `ioctl` implements `BLKGETSIZE64`, `BLKGETSIZE`, `BLKSSZGET`, and `BLKROGET`.
Missing disks and partitions return `ENOENT` or `ENXIO`.

| Operation group | Implemented calls |
|---|---|
| Open and descriptors | `openat`, `close`, `dup`, `dup3`, `fcntl` |
| Byte I/O | `read`, `write`, `pread64`, `pwrite64`, `readv`, `writev`, `preadv`, `pwritev` |
| File status | `fstat`, `newfstatat`, `statx`, `statfs`, `fstatfs`, `lseek`, `ftruncate`, `fsync`, `fdatasync` |
| Access, attributes, and flushing | `faccessat`, `faccessat2`, `fchmod`, `fchmodat`, `fchmodat2`, `fchown`, `fchownat`, `utimensat`, `sync`, `sendfile` |
| Directory and paths | `getdents64`, `chdir`, `fchdir`, `getcwd`, `mkdirat`, `unlinkat`, `readlinkat`, `symlinkat`, `linkat`, `renameat`, `renameat2` |
| Mounting | `mount`, `umount2` |
| Waiting and pipes | `pipe2`, `eventfd2`, `ppoll`, `pselect6`, `epoll_create1`, `epoll_ctl`, `epoll_pwait`, `epoll_pwait2` |

Regular-file `SEEK_SET` and `SEEK_CUR` complete during dispatch when the shared file position is available.
`SEEK_END` also completes there when the shared local file status supplies the current size; a busy position or missing status uses the pending path.
`pselect6` with at most 1024 descriptors uses fixed bitmaps, borrows file descriptions for immediate probes, and retains fixed bitmap storage when waiting.
Adjacent bitmap accesses within one guest page are combined, while writes across a page boundary retain their original partial-output ordering.
Larger descriptor sets retain the general dynamically sized path.

`mount` accepts `tmpfs`, `hugetlbfs`, `ext4`, `vfat`, `fat32`, and `msdos`, resolving the target directory through the file service before adding a mount table entry.
For `tmpfs` and `hugetlbfs`, the source name is ignored; for `ext4`, `vfat`, `fat32`, and `msdos`, the source must name a `/dev/vd*` block device or MBR partition (`ENOTBLK` for non-block paths, `ENOENT` for missing devices, and `EINVAL` when the on-disk superblock does not match the requested filesystem type).
Read-only and bind-style flags are rejected, and nonzero data options currently report `EINVAL`.
`MS_NOSUID`, `MS_NODEV`, and `MS_NOEXEC` are rejected because the namespace does not store or enforce them; the accepted silent and atime flags do not change behavior for an in-memory volume.
The flag word is checked as a 32-bit value, so set bits above bit 31 are rejected rather than truncated.
Mount targets must lie below `/tmp` or `/var`; other targets, including the boot archive system directories, are resolved through the file service and then report `EPERM` before the mount request is sent to the mount-control channel.
The file service also rejects mounting on the read-only boot archive, so the namespace boundary does not depend on the compatibility layer alone.
`umount2` removes client-owned in-memory and block mounts created through `mount` and reports `ENOENT` for a missing target, `EINVAL` for a path that is not one of those mounts, and `EBUSY` for a mount with nested entries or open file and directory sessions.
The startup `/tmp` mount and administrative `/var` disk mount are not removable through `umount2`.
`/proc/mounts` combines native volume information with the local VFS mounts. `statfs` and `fstatfs` report the filesystem that contains the selected node.
Both calls are dispatched as pending operations, so waiting for the file service does not stall other guests or timer handling.
In-memory mounts have no implicit global reservation budget. The `size=` mount option sets an individual tmpfs or hugetlbfs quota; an omitted option leaves allocation bounded by available resources.

`mount` and `umount2` require both root credentials and a process mount capability.
The capability is off for every program by default; `/etc/init.toml` grants it per program with `mount = true`, and the test harness grants it explicitly to the filesystem scenario.
A process without the capability reports `EPERM` before the target is resolved or a request reaches the file service, even when its uid and euid are 0.
Forks inherit the capability, and exec keeps it on the process.
The file service accepts mount requests only on the dedicated mount-control channel that `Control::mount_control` creates for the Linux service; init passes that channel during startup, guest code cannot reach it directly, and the service derives mount ownership from the channel rather than from request data.

Path operations convert the current directory or dirfd into a file service directory anchor.
Pathname traversal enforces directory search (`X_OK`) permission in `Walk` across the starting directory when descending or following a trailing slash (allowing bare `.` status queries without `X_OK`), across every intermediate directory, and across directories expanded from symbolic link targets; `chdir` and `fchdir` also require `X_OK` on the target directory before updating the working directory.
`Walk` checks traversal with the caller's effective identities (`euid` and `egid`) for ordinary syscalls and uses the real identities (`uid` and `gid`) for `faccessat` and `faccessat2` unless `AT_EACCESS` is set.
Permission modes, umask, and open flags are interpreted in the compatibility layer, while the actual file content and persistence are handled by the file service.
`openat` enforces discretionary access checks against the target node's mode and the caller's effective user and group IDs (`euid`/`egid`): existing files require read or write bits matching the requested access mode, `O_TRUNC` additionally requires write permission before truncating an existing file, `O_PATH` bypasses content permission checks, `O_CREAT` checks an existing node when present while creating a missing file without checking the new file's requested mode, and effective user ID zero bypasses read and write checks.
`O_PATH` requests resolve the node and return a path-only descriptor: it answers status queries, anchors relative opens, and serves as the working directory, while byte I/O, memory mapping, ioctl, and directory reads fail with `EBADF`.
`O_PATH | O_NOFOLLOW` retains the symbolic link itself.
An empty `readlinkat` path reads that link through its descriptor even after unlinking it.
`O_TMPFILE` (including `O_TMPFILE | O_EXCL`) resolves the target directory, requires `O_WRONLY` or `O_RDWR`, rejects `O_CREAT`, returns `ENOTDIR` for non-directories and `EOPNOTSUPP` on local virtual filesystems, and creates an anonymous unlinked regular file in that directory with `st_nlink` zero while retaining `O_TMPFILE` in `F_GETFL`.
`O_ASYNC` is stored on open file descriptions and can be toggled with `fcntl` `F_GETFL` and `F_SETFL`, though `F_SETOWN` and `SIGIO` asynchronous notification are not yet implemented.
`O_SYNC` maps to `O_DSYNC` flush-on-write behavior while keeping the `O_SYNC` bit visible through `F_GETFL`.
`faccessat` and `faccessat2` resolve the path and compare the requested `R_OK`, `W_OK`, and `X_OK` bits against the inode's mode and the caller's real or effective identities, so an unprivileged caller is denied in the same cases as Linux.
A superuser still needs an execute bit to pass `X_OK` on a regular file.
`fchmod`, `fchmodat`, and `fchmodat2` update file and directory permission bits, checking effective ownership, stripping `S_ISGID` for unprivileged non-group updates on regular files, rejecting symbolic links with `EOPNOTSUPP`, and updating the change timestamp.
`fchmodat2` accepts `AT_SYMLINK_NOFOLLOW` and `AT_EMPTY_PATH` (including `O_PATH` descriptors), whereas `fchmod` rejects `O_PATH` descriptors with `EBADF`.
`fchown` and `fchownat` update file, directory, and symbolic-link user and group owners (honoring `-1` as unchanged), enforcing owner and group permissions, clearing `S_ISUID` and group-executable `S_ISGID` on modified regular executable files, and updating the change timestamp.
`fchownat` accepts `AT_SYMLINK_NOFOLLOW` and `AT_EMPTY_PATH` (including `O_PATH` descriptors), whereas `fchown` rejects `O_PATH` descriptors with `EBADF`.
`utimensat` stores explicit, current, or omitted access and modification timestamps through the file service, and updates the change timestamp to the current time.
`sync` flushes every mounted volume and reports the first flush failure.
`sendfile` stages one page at a time between a regular source file and a regular file, pipe, or connected socket destination, honors an explicit offset pointer, and returns short counts for partial writes.
`statx` also reports the filesystem mount identity and the creation timestamp when the stored inode provides it.
`statfs` resolves the path and reports its filesystem's capacity and identity.
`fstatfs` uses the filesystem held by an open regular file or directory, so renaming or unlinking the file does not change the result, and reports `PIPEFS_MAGIC`, `SOCKFS_MAGIC`, and `ANON_INODE_FS_MAGIC` for pipe, socket, and anonymous inode (`eventfd`, `timerfd`, `signalfd`, `epoll`) descriptors.
Statistics distinguish the read-only boot archive from mounted ext4 volumes and account for ext4 blocks reserved for the administrator.
Virtual device descriptors report the synthetic `/dev` mount statistics.
For example, for an ordinary file read, the compatibility service submits the offset and output buffer to fs, writes the data to the target Task after obtaining the result, and updates the open file's offset according to the actual completed length.

The `F_GETPIPE_SZ` and `F_SETPIPE_SZ` commands query and resize a pipe through either endpoint.
Resizing preserves queued bytes and rejects a capacity below the amount already queued.

Monotonic timer descriptors report expiration counts through `read`.
Their shared timer wakes blocked reads and readiness waits, including after another process rearms or disarms the descriptor.

Signal descriptors expose matching pending signals from the reading thread and its process.
Each read returns complete `signalfd_siginfo` records, and poll/select use the calling thread when checking readiness.

`epoll_create1`, `epoll_ctl`, `epoll_pwait`, and `epoll_pwait2` implement Linux event polling descriptors.
Interests hold weak references to the target open file description, so closing the last descriptor for a monitored file removes it automatically without retaining the underlying pipe, socket, or device.
Both level-triggered and edge-triggered (`EPOLLET`) modes, `EPOLLONESHOT`, `EPOLLEXCLUSIVE` validation, `EPOLLRDHUP`, atomic signal mask replacement during waits, round-robin delivery across bounded result buffers, and nested epoll monitoring up to five levels deep (rejecting cycles with `ELOOP` and deeper nesting with `EINVAL`) are supported.
Edge-triggered mode on network sockets follows readiness transitions reported by the network service subscription.
Unsupported targets such as regular files, directories, block devices, `/dev/null`, `/dev/zero`, and `O_PATH` descriptors report `EPERM`.

## POSIX Message Queues

The compatibility service implements POSIX message queues with the asm-generic call numbers 180 through 185: `mq_open`, `mq_unlink`, `mq_timedsend`, `mq_timedreceive`, `mq_notify`, and `mq_getsetattr`.
These are the numbers used by RISC-V and LoongArch, which share the generic table.
The x86_64 numbers 240 through 245 are not accepted because 242 and 243 collide with `accept4` and `recvmmsg` in this ABI.

The raw `mq_open` and `mq_unlink` calls take a nonempty name without `/`, up to 255 bytes.
Libc removes the leading slash from POSIX queue names before issuing these calls.
The registry belongs to the compatibility service, so all Linux processes it manages see the same queues.
A queue records its creator's effective user and group IDs, its permission bits after umask, `mq_maxmsg`, and `mq_msgsize`.
`mq_open` accepts `O_RDONLY`, `O_WRONLY`, or `O_RDWR`, together with `O_CREAT`, `O_EXCL`, `O_NONBLOCK`, and `O_CLOEXEC`.
An existing queue is reopened when the requested read or write access is allowed by its owner, group, or other bits; root bypasses the check.
`O_CREAT` without `O_EXCL` on an existing name ignores the supplied attributes, and `O_CREAT | O_EXCL` returns `EEXIST`.
When `O_CREAT` is given without an attribute buffer, the queue uses 10 messages and 8,192 bytes per message.
Explicit attributes must have positive `mq_maxmsg` and `mq_msgsize` values. Messages allocate storage on demand.

Each message stores its priority and data.
`mq_timedsend` rejects data longer than `mq_msgsize` with `EMSGSIZE` and priorities at or above 32,768 with `EINVAL`.
Queues deliver higher priorities first and preserve FIFO order between equal priorities.
`mq_timedreceive` requires an output buffer at least as large as `mq_msgsize` and reports the message length.
It also writes the priority when the caller supplies a priority pointer.
A full queue or an empty queue returns `EAGAIN` on a nonblocking description, and otherwise saves the calling thread as a pending operation.
Pending sends and receives accept an absolute `CLOCK_REALTIME` timeout, which the service converts through the RTC session into a monotonic deadline.
Expiry returns `ETIMEDOUT`; a delivered signal returns `EINTR`.
Invalid timeout values return `EINVAL`, and a timeout request without an available RTC session returns `EOPNOTSUPP`.

`mq_getsetattr` reports `mq_flags`, `mq_maxmsg`, `mq_msgsize`, and the current message count, and changes only the `O_NONBLOCK` flag.
The flag belongs to the open file description, so duplicated and inherited descriptors observe the change together, while separate `mq_open` calls keep independent flags.
`mq_unlink` removes the name when called by the owner or root; other callers receive `EACCES`.
Open descriptors continue to send and receive after unlink, and the queue object is destroyed when both the registry and the last descriptor release it.
A queue that remains linked after its last descriptor closes keeps its queued messages for the next open.
`fork` copies the descriptors by reference and `dup` shares the same description.
`mq_open` reports the usual `EFAULT`, `ENOENT`, `EEXIST`, `EINVAL`, `EACCES`, `EMFILE`, and `ENAMETOOLONG` failures.

`mq_notify` registers one one-shot notification per queue.
`SIGEV_SIGNAL` validates the signal number and records the signal value, while `SIGEV_NONE` consumes the registration without delivering a signal.
A second registration returns `EBUSY`, and a null event removes the caller's registration.
When a message is added to an empty queue and no receiver is blocked, the service raises the signal through the normal process signal queue; registration on an already nonempty queue delivers immediately.
`SIGEV_THREAD` and `SIGEV_THREAD_ID` return `EOPNOTSUPP` because running a guest callback thread is not implemented, and invalid notification kinds or signal numbers return `EINVAL`.
Process exit clears registrations owned by that process.

`/dev/mqueue` is a local VFS mount backed by the queue registry.
Opening the directory returns a read-only directory descriptor whose `getdents64` output lists `.`, `..`, and the current queue names.
Opening `/dev/mqueue/<name>` returns a read-only file that formats the queue state as `QSIZE:<count> NOTIFY:<kind> SIGEV:<signo>` for each read.
`newfstatat` and `statx` report the directory mode or the queue's synthetic inode, permission bits, and attribute-file size; an unknown name returns `ENOENT`.
`unlinkat` with a queue path performs the same removal as `mq_unlink`.
Writing an attribute file returns `EROFS`, opening it for writing returns `EROFS`, and the virtual directory cannot be removed.
Its filesystem identity is shared by path queries and open descriptors.

## Network Sockets

Linux programs can communicate through IPv4 and IPv6 TCP and UDP on the local loopback interface.
`AF_INET` uses `127.0.0.1`, and `AF_INET6` uses `::1`.
The service translates Linux addresses and flags into requests to net.
External interfaces and pathname Unix domain sockets remain future work.
IPv6 sockets are IPv6-only. IPv4-mapped addresses return `EAFNOSUPPORT`, and nonzero scope identifiers return `EINVAL`.
External destinations return `ENETUNREACH`, and binding an external address returns `EADDRNOTAVAIL`.
Linux IPv6 addresses use the 28-byte `sockaddr_in6` layout. Endpoint queries report this full length even when the output buffer is shorter.
Flow information is ignored on input and zero on output.

The socket calls include `socket`, `bind`, `listen`, `accept`, `accept4`, `connect`, `getsockname`, `getpeername`, and `shutdown`.
Data passes through `read`, `write`, `readv`, `writev`, `sendto`, `recvfrom`, `sendmsg`, or `recvmsg`.
The service reads Linux message headers and iovecs field by field and translates addresses separately from native and C layouts.
Ancillary data and unsupported message flags return `EOPNOTSUPP`.
The supported socket options are listed below.
Reading `SO_ERROR` consumes the pending error, while readiness queries leave it available.

| Option | Behavior |
|---|---|
| `SO_TYPE`, `SO_ERROR` | Read the type or consume the pending error |
| `SO_REUSEADDR`, `TCP_NODELAY` | Read or change the boolean setting |
| `SO_KEEPALIVE` | Read or change keepalive enablement |
| `TCP_KEEPIDLE`, `TCP_KEEPINTVL`, `TCP_KEEPCNT` | Set idle seconds, interval seconds, and probe count |
| `SO_RCVBUF` | Set or query the socket receive buffer capacity |
| `SO_SNDBUF` | Set or query the socket send buffer capacity |
| `SO_RCVTIMEO`, `SO_SNDTIMEO` | Read or change the receive or send timeout as a Linux timeval |
| `IPV6_V6ONLY` | Set or query IPv6-only mode; disabling it permits IPv4-mapped loopback connections |

UDP receive buffer requests are doubled with a minimum effective limit of 256 bytes.
The limit applies to queued payload bytes, and a datagram exceeding the remaining capacity is dropped whole.
TCP buffer resizing and send buffer resizing return `EOPNOTSUPP`.
The TCP capacities come from the stack configuration, so their values do not imply Linux buffer accounting.
Keepalive idle and interval values accept 1 through 32,767 seconds, and the probe count accepts 1 through 127.
Loopback tests verify these settings and live traffic. Probe failure behavior across an external interface remains unvalidated.
Unknown options return `ENOPROTOOPT`, and invalid values return `EINVAL`.
Linger remains unsupported.

Timeouts belong to the shared open file description and are inherited by accepted sockets.
A zero timeval disables the timeout.
The receive timeout applies to receive and accept, while the send timeout applies to send and connect.
An expired data or accept operation returns `EAGAIN` if it made no progress.
A connect timeout returns `EINPROGRESS` and leaves the pending connection available for readiness observation.
Completed partial I/O returns its count before considering timeout expiry.
Readiness waits and nonblocking operations use their own waiting rules.
The service waits for any submitted native attempt to finish before applying a timeout or signal, so a committed transfer cannot be replayed.
Calls with a configured timeout return `EINTR` on a signal even when its handler uses `SA_RESTART`.

UDP sends preserve one datagram, including an empty payload.
The payload limit is 65,507 bytes for IPv4 and 65,487 bytes for IPv6 because lwIP stores the IP header within its 16-bit packet length.
An unconnected socket supplies its destination through `sendto` or `sendmsg`.
Connecting a UDP socket sets its default peer, and another connect can replace that peer.
Connecting with `AF_UNSPEC` removes it.
A send without a destination or default peer returns `EDESTADDRREQ`.
The service copies all send buffers before submitting a datagram, so an invalid input cannot publish a partial packet.

Each UDP receive obtains a whole datagram and its source address.
A short output buffer discards the remaining payload after a successful copy.
`MSG_PEEK` keeps the datagram available, and `MSG_TRUNC` returns its full length even when the output buffer is shorter.
`recvmsg` also reports truncation in its output flags.
A zero-length `read` or `readv` leaves a queued datagram untouched, while a zero-length receive consumes it unless `MSG_PEEK` is set.

A socket belongs to its open file description.
Descriptors created by `dup` or inherited through `fork` share the connection and `O_NONBLOCK` flag.
Each descriptor keeps its own close-on-exec flag.
Closing the last reference closes the native session, and pending operations retain their reference until they finish or are abandoned.

The service makes nonblocking network attempts and saves blocking calls as pending operations.
Each waiter has an independent readiness subscription, which also participates in `ppoll` and `pselect6` alongside other descriptor types.
The dispatcher continues serving other Linux threads while a connection or transfer waits.
A nonblocking connect reports `EINPROGRESS`, and the program can wait for write readiness before checking `SO_ERROR`.

The service collects an in-flight attempt before applying signal interruption, so restarting a call cannot repeat a completed transfer or accept.
Received data remains in the open file description if payload delivery fails or if writing the result header or source address fails.
Receive allocation failures preserve the queued datagram for a later attempt.
TCP reads retain bytes beyond a successful partial copy.
UDP reports `EFAULT` if a payload copy faults, including after an earlier iovec was copied, and keeps the whole datagram for a later receive.
A successful short UDP receive consumes the whole datagram.
Blocking reads, writes, and accepts support signal interruption and `SA_RESTART`.
A broken stream write raises `SIGPIPE` unless `sendto` or `sendmsg` supplies `MSG_NOSIGNAL`.

## Unix Socket Pairs

`socketpair` creates two connected `AF_UNIX` endpoints inside the compatibility service without involving the network service.
The supported types are `SOCK_STREAM` and `SOCK_DGRAM` with protocol zero.
`socketpair` accepts `SOCK_NONBLOCK` and `SOCK_CLOEXEC` alongside the type, rejects other Linux domains with `EAFNOSUPPORT`, and reports unsupported types or protocols with `EPROTONOSUPPORT`.
Pathname Unix sockets, `bind`, `listen`, and `accept` remain unsupported; `connect` on an already connected pair returns `EISCONN`.
Endpoint queries report the two-byte `AF_UNIX` family for the unnamed pair.

Each endpoint starts with a 64 KiB queue in each direction. Socket buffer options adjust the capacities, and blocking stream writes continue across internal batches.
Nonblocking stream transfers may return a short count when the receive queue fills, and blocking writers wait until the peer makes room.
A datagram is accepted whole or not at all, preserves empty payloads, and must fit the configured socket buffers.
A short datagram receive discards the remaining payload, `MSG_PEEK` preserves the message, and `MSG_TRUNC` reports its complete length.
`MSG_DONTWAIT` applies per call, while `O_NONBLOCK` belongs to the shared open file description.
`MSG_NOSIGNAL` suppresses `SIGPIPE` on a broken stream write, and the other unsupported message flags return `EOPNOTSUPP`.

`shutdown` closes one or both directions of a single endpoint.
After a write shutdown, the local side can still read, and the peer reads queued bytes followed by end of file.
Further writes on the shut-down side return `EPIPE`, as do writes to a peer that shut down its reading side.
Closing the last descriptor for one endpoint has the same effect as shutting down both of its directions: queued data becomes readable first, and later writes to the closed peer fail with `EPIPE`.
`poll`, `pselect6`, and `ppoll` report data, write capacity, end of file, and hangup; a waiting process is woken when the peer transfers data or closes an endpoint.

The socket options `SO_TYPE`, `SO_ERROR`, `SO_RCVBUF`, `SO_SNDBUF`, `SO_RCVTIMEO`, and `SO_SNDTIMEO` apply to a local pair.
Unknown options return `ENOPROTOOPT`, and setting most other options returns `EOPNOTSUPP`.
Timeouts belong to the endpoint's open file description and behave like network socket timeouts without a native attempt to recover.
Endpoint state is shared by duplicated and inherited descriptors, so `dup`, `dup3`, and `fork` observe the same queues, shutdown state, nonblocking flag, and timeouts.
Unnamed endpoints do not participate in the pathname namespace.

`fstat` reports a socket mode and a stable pair identity for both endpoints.

## Address Space

The compatibility layer's `AddressSpace` tracks virtual memory areas (VMAs) alongside materialized frame spans and operates the native address space through the supervised Task.
`brk` lazily reserves and merges compatible heap areas after the data segment. Unhinted `mmap` allocations start above a reserved heap window so dynamic loader mappings do not block `brk` growth; a shared allocation cursor advances through free space and retreats when ranges are released.
`mmap` establishes anonymous and file-backed mappings and handles address hints, page alignment, `MAP_FIXED` replacement, and `MAP_FIXED_NOREPLACE`.
Large private anonymous mappings, the heap, large `.bss` tails, `PROT_NONE` reservations, and the lower initial stack allowance materialize on demand. Anonymous demand faults start with one page and grow forward to 4, 16, and 64 pages only when faults continue at the previous window end; unrelated faults restart at one page. `madvise` with `MADV_DONTNEED` releases materialized private anonymous spans back to zero-on-demand state. A fully resident private anonymous range of at most 64 KiB with unique writable pages can instead be zeroed in place, retaining its mappings and resident count. Shared, copy-on-write, file-backed, missing, or non-writable pages do not use this path.
Advisory flags such as `MAP_DENYWRITE` and `MAP_STACK` are accepted without changing the mapping behavior.
Anonymous shared mappings retain a shared backing relationship between the relevant processes.
ELF segments and memory mappings may be writable and executable, including code and mutable data stored in the same page.

Ordinary file mappings reserve VMAs and acquire pages from the file service on demand with a 64 KiB fault-around window.
Each open file description caches its mapping identity and huge page granule.
Private mappings initially share read-only cache pages and copy only the touched 4 KiB page on a write, including writes from syscalls.
Ordinary reads and writes use the same cache pages, and `msync` writes shared changes back to the backing filesystem.
`MS_INVALIDATE` removes resident file cache spans after synchronization, preserving modified private pages; later access faults them in again.
A mapping keeps its open file identity after closing the descriptor or unlinking the name.
Truncation revokes access beyond the new end of file mappings in every guest address space before resuming the caller.
Access to that range raises `SIGBUS`, and growing the file makes it accessible again with fresh contents.
Read-only shared mappings cannot gain write permission through `mprotect`.
Shared mappings retain the same backing across fork.
The boot archive supports private mappings.

Huge mappings use `MAP_HUGETLB`, optionally with `MAP_HUGE_2MB`, or a file under `/dev/hugepages`.
Lengths round up to 2 MiB, while fixed addresses and file offsets require that alignment.
File blocks are requested asynchronously and installed after all requests succeed.
A failed request releases its reservation and preserves the previous `MAP_FIXED` target.
Both shared and private huge file mappings are supported.
`mprotect` and `munmap` operate on complete huge leaves and reject partial leaves before changing the range.
`getpagesize` and `AT_PAGESZ` remain 4 KiB.

`mremap` resizes a mapping in place when the adjacent address range is free, and shrinking unmaps the excess tail.
`MREMAP_MAYMOVE` permits relocation: the compatibility layer moves the recorded pages and their frame references instead of copying the contents, and zero-fills any pages added by a growth.
When moving, file-private mappings keep their data and beyond-end-of-file pages keep their fault behavior.
`MREMAP_FIXED` moves a mapping to the requested address, replaces the mapping already present there, and rejects a destination that overlaps the source range.
Invalid flags, sizes, alignments, and addresses are rejected before any mapping changes, and a failure during a move restores the source and any replaced destination pages.
Growing a file mapping through `mremap` returns `ENOMEM`, and `MREMAP_DONTUNMAP` returns `EOPNOTSUPP`.
User buffer reads and writes are completed through the target Task's memory interface and converted into Linux address errors.

When duplicating a process, private spans are shared copy-on-write and downgraded to read-only in both Tasks until a write fault either upgrades a uniquely owned span in place or copies the touched page, while shared mappings remain aliased.
Hot executable files and their read-only ELF segments are cached across `execve` and invalidated when regular files are modified.
`execve` constructs a fresh execution environment and handles thread, file, and signal state according to exec semantics.
Both the main executable and any `PT_INTERP` or `#!` interpreter require execute permission under the caller's effective credentials (`euid`/`egid`): unprivileged callers must match the owner, group, or other execute bit, while effective user ID zero still requires at least one execute bit on the file.
The `execve` path also recognizes a `#!` interpreter line.
It passes the optional argument as one string, followed by the script path and the original arguments after `argv[0]`.
`execve` snapshots argv and envp with separate caches for pointer pages and string pages, using checked addresses and fallible allocation.
An unaligned pointer can span two guest pages; each page must be readable. A copy failure preserves the current image.
Interpreter scripts may nest up to four levels.

## System V Shared Memory

The compatibility service keeps a service-wide table of System V shared memory segments keyed by identifier and by non-private key.
`shmget` accepts `IPC_PRIVATE`, `IPC_CREAT`, `IPC_EXCL`, and the low nine mode bits, and reports `EEXIST`, `ENOENT`, `EINVAL`, `EACCES`, or `ENOMEM` for the corresponding failure cases.
A private segment is never reachable by key. An existing key returns its current identifier when the requested size does not exceed the segment size.
Segment identifiers and sizes use the Linux integer representations; actual allocation depends on available memory.

Segment page frames are allocated when the first `shmat` attaches the segment and are retained by the segment record.
Every attachment of a segment maps the same frames, so writes through one attachment are visible through the others and through forked processes.
`shmat` chooses a free address when `shmaddr` is zero, honors `SHM_RND` by rounding a requested address down to the page boundary, and otherwise requires page alignment.
`SHM_RDONLY` maps the segment read-only; a write through that mapping raises `SIGSEGV`.
A failed attachment leaves no mapping or attachment count behind.
`SHM_REMAP` is not supported and returns `EINVAL`.

`shmdt` uses the original attachment address and removes only its surviving pages. Partial unmaps keep one attachment count until the final page is removed. Fixed replacements that overlap an attachment are rejected.
A fork copies the parent's attachments into the child and counts each inherited mapping in `nattch`, while a vfork child shares the address space and only inherits the mapping. An inherited attachment can be detached by the child.
exec and process exit release every attachment owned by the process.

`shmctl` implements `IPC_STAT`, `IPC_SET`, `IPC_RMID`, `IPC_INFO`, `SHM_INFO`, `SHM_LOCK`, `SHM_UNLOCK`, `SHM_STAT`, and `SHM_STAT_ANY`.
`IPC_STAT` writes the 112-byte Linux `shmid64_ds` layout, including the kernel `ipc64_perm` layout with a 16-bit sequence field.
`IPC_SET` accepts a new mode and, for a privileged caller, new user and group owners.
Owners and group members follow the segment mode; the root user bypasses the permission checks.
The owner, creator, or root may change or remove a segment.
Changing its ownership requires the corresponding credentials.

`IPC_RMID` marks the segment deleted and removes its key immediately, so a new `shmget` with that key reports `ENOENT` unless it also passes `IPC_CREAT`, which creates a new segment.
Attachments remain usable, and Linux permits another `shmat` while an attachment keeps the removed segment alive.
The identifier becomes invalid when the last attachment detaches.
`IPC_INFO` reports size and count limits in the 64-bit `shminfo` layout.
`SHM_INFO` reports total and resident page counts.
`SHM_LOCK` and `SHM_UNLOCK` toggle the `SHM_LOCKED` mode bit for the owner, creator, or root (returning `EPERM` otherwise).
`SHM_STAT` and `SHM_STAT_ANY` look up a segment by 0-based table slot index and return its identifier, with `SHM_STAT` enforcing read permission (`EACCES`) and `SHM_STAT_ANY` bypassing that check.
Invalid control commands return `EINVAL`.

## Processes, Threads, and Signals

The PID namespace records PIDs, TIDs, parent-child relationships, process groups, sessions, and exit changes.
`clone` distinguishes process duplication from thread creation by flags and establishes the corresponding resource relationships respectively.
A process clone with a nonzero `child_stack` starts the child on that stack top, while a zero value keeps the copied parent stack.
Both process and thread clones initialize and start the native thread with one `SPAWN_THREAD` operation, inheriting the Linux scheduling weight and any used floating state.
Requested TID writes use bounded initialization records in the same native spawn operation and happen before the child can run; native spawn failure restores completed writes.
Creation also requires a native exit notification binding. If binding fails after a combined spawn, the service waits for that native thread's completed termination and restores the TID writes before publishing any Linux thread record.
A process clone with `CLONE_VM | CLONE_VFORK` shares the parent's virtual address space and suspends the calling parent thread until the child executes a new image or exits.
`wait4` and `waitid` observe child process changes, and thread exits and process group exits are handled along their respective paths.
Native exit notifications identify independently completed threads. Service-requested termination instead obtains a final native snapshot synchronously and performs cleanup during the current dispatch or poll, without awaiting the exit packet.
Reaping consumes the cached final snapshot or reads one snapshot after an exit notification, and adds that thread's CPU total once before removing it.
The one-shot native exit binding detaches automatically; stale queued exit packets are ignored after the identity is removed.
When requested, wait calls return the child's recorded thread execution time in the user-time fields of `rusage`.
The peak resident set size is reported in KiB.
The remaining resource counters are zero.

A thread stores the clear-tid address, its futex wait state, and the address of an optional robust list head.
Process clones also support child TID registration and exit clearing. `CLONE_CHILD_SETTID` writes the identifier in the child's address space, and `CLONE_CHILD_CLEARTID` clears it and wakes a futex waiter on exit.
`CLONE_DETACHED` is accepted and ignored for both process and thread creation.
futex combines user word validation, wait registration, wakeup, requeuing, `FUTEX_WAKE_OP` atomic read-modify-write wakeup, and timeout handling into compatibility layer operations.
`FUTEX_WAKE_OP` decodes 12-bit sign-extended operands and optional shift encoding, atomically updates the second futex word (`SET`, `ADD`, `OR`, `ANDN`, `XOR`) before waking the first queue, and conditionally wakes the second queue using a signed 32-bit comparison, returning `ENOSYS` for unsupported opcodes or comparisons and `EFAULT` on unwritable user addresses without issuing wakeups.
`set_robust_list` records the 24-byte `struct robust_list_head`, and `get_robust_list` reports that head and length for the calling thread or another thread of the same process.
When a thread exits, the whole thread group exits, or exec replaces the image, the service walks the registered list, marks each futex word still owned by the thread with `FUTEX_OWNER_DIED`, and wakes one waiter.
The walk follows the head's `futex_offset`, also handles the pending list operation that covers the lock-acquire race, and stops when user memory is unreadable or the Linux walk limit is reached.
When the last native thread has already completed exit, the walk reads Linux's retained resident frame slices and updates shared futex words through an atomic writable mapping.
This lets a waiter in another process observe owner death after native Task mappings have been reclaimed.
Fork and clone do not transfer a registration to the child thread, and the thread created by exec starts without one.
A woken `FUTEX_WAIT` returns zero, and the guest inspects the futex word for `FUTEX_OWNER_DIED` before recovering the mutex.
The registering call rejects lengths other than 24 with `EINVAL` and unreadable heads with `EFAULT`, while the query reports `ESRCH` for unknown thread IDs and `EFAULT` for unwritable result pointers.

The signal implementation maintains the process-shared disposition and each thread's mask, pending set, and alternate stack.
It supports `kill`, `tkill`, `tgkill`, `rt_sigaction`, `rt_sigprocmask`, `rt_sigpending`, `rt_sigsuspend`, `rt_sigtimedwait`, `sigaltstack`, and `rt_sigreturn`.
`rt_sigaction` uses the three-word `sigaction` record of these architectures, keeps only the `SA_NOCLDSTOP`, `SA_NOCLDWAIT`, `SA_SIGINFO`, `SA_ONSTACK`, `SA_RESTART`, `SA_NODEFER`, `SA_RESETHAND`, and `SA_EXPOSE_TAGBITS` flag bits, and drops `SIGKILL` and `SIGSTOP` from the action mask.
Cleared flag bits are not reported back, matching the Linux probe behavior; `SA_EXPOSE_TAGBITS` is retained but tag bits are not exposed in `siginfo`.
On delivery it constructs the signal frame for the current architecture, and on return it restores the user state.
Blocking operations return `EINTR` or execute the restart path according to the delivery action.
A restarted timed futex wait keeps its original deadline.
The signal frame retains that deadline while the handler runs, so futex calls from the handler use their own timeouts.
Realtime waits read the clock again before calculating the remaining duration.

The identity interfaces provide PID, TID, process group, session, and credential queries.
A process starts with root credentials and passes its real, effective, and saved user and group IDs to its children.
The `setuid`, `setgid`, `setreuid`, `setregid`, `setresuid`, and `setresgid` calls update these IDs according to the caller's privilege and saved identities.
Supplementary group lists are maintained per process (up to `65536` entries), inherited across `fork` and `execve`, queried via `getgroups`, and updated by root (`euid == 0`) via `setgroups`.
File access checks (`openat`, `faccessat`, `faccessat2`, `fchmod`, `fchmodat`, `fchmodat2`, `fchown`, `fchownat`, `utimensat`, directory search in `Walk`, `chdir`, `fchdir`, and `execve`) as well as System V shared memory and POSIX message queue permissions honor supplementary group membership.

`prlimit64` queries and updates the soft and hard limits of the calling process.
The `RLIMIT_NOFILE` soft limit bounds descriptor allocation, `RLIMIT_FSIZE` truncates writes at the limit and reports `EFBIG` afterwards, `RLIMIT_AS` rejects mappings and heap growth beyond the limit, and `RLIMIT_STACK` bounds stack growth, including changes made after execution.
The loader initially reserves up to 8 MiB, maps the top pages eagerly, and grows downward on demand up to `RLIMIT_STACK`. Limit changes apply to further growth. Arguments and environment data occupy additional space.
`RLIMIT_CPU` sends `SIGXCPU` at the soft limit and `SIGKILL` at the hard limit.
Requests for another process return `ESRCH`.
Other resource kinds are recorded without enforcement.

## Scheduling, Affinity, and Memory Barriers

A Linux thread's policy and nice value control its weight and wake-up behavior in the kernel's CFS scheduler.
`sched_setscheduler` accepts `SCHED_OTHER`, `SCHED_BATCH`, `SCHED_IDLE`, `SCHED_FIFO`, and `SCHED_RR`; `sched_getscheduler` reports the stored policy. FIFO and round-robin priorities range from 1 to 99 and respect `RLIMIT_RTPRIO` for unprivileged callers. Round-robin threads rotate after a 10 ms CPU quantum. Non-real-time policies require a zero `sched_priority`. The reset-on-fork policy flag is not supported.
`SCHED_BATCH` omits the normal wake-up credit.
`SCHED_IDLE` uses a fixed minimal fair weight.

`setpriority` and `getpriority` use `PRIO_PROCESS` targets and the Linux reporting convention `20 - nice`.
Values below -20 or above 19 are clamped rather than rejected. Only `PRIO_PROCESS` is implemented; the `PRIO_PGRP` and `PRIO_USER` target kinds return `EINVAL`.
The nice value belongs to one thread. A process clone and a thread clone inherit the calling thread's policy and nice value, and `execve` preserves both for the replaced thread.

Arona runs on one processor, so CPU affinity requests must include CPU 0.
`sched_setaffinity` accepts a nonempty mask and inspects up to its first eight bytes.
A mask excluding CPU 0 returns `EINVAL`, while additional CPU bits are ignored.
`sched_getaffinity` requires at least eight bytes, writes only those eight bytes, returns that byte count, and reports CPU 0.
The kernel itself keeps no per-thread CPU mask, so these calls report the real single-processor topology instead of pretending to support more CPUs.

`membarrier` is also scoped to this uniprocessor.
The query command returns the supported command mask `543`, covering `GLOBAL`, `GLOBAL_EXPEDITED`, `PRIVATE_EXPEDITED`, the global and private registration commands, and `GET_REGISTRATIONS`.
`GLOBAL`, `GLOBAL_EXPEDITED`, and a registered `PRIVATE_EXPEDITED` call execute a sequentially consistent hardware fence plus compiler barriers before returning zero, which is the ordering a per-CPU barrier would provide when all threads share the only CPU.
Using `PRIVATE_EXPEDITED` without the private registration returns `EPERM`.
Registration state belongs to the process, is inherited across fork, and is cleared by exec.
A nonzero flags argument returns `EINVAL`; the core-serializing and rseq commands are outside the current scope and return `EOPNOTSUPP`, while unknown commands return `EINVAL`.
The call never reports success without an ordering operation or a valid registration requirement.

## Terminals and Shell

The startup request delivers UART input and output sessions, and the FileTable establishes standard streams for the program.
The terminal layer stores termios, window size, input buffer, controlling session, and foreground process group.
The line discipline handles canonical and raw input, echo, erase, line ending, EOF, and control character signals.
The read path also handles `VMIN`, `VTIME`, and non-blocking mode.
When `IUTF8` is enabled, canonical erase removes a complete valid UTF-8 character.
With `IUTF8` disabled, it removes one byte.
The reprint character redraws the pending input line when extended processing and echo are enabled.

In canonical mode, input characters first enter the line buffer, and a line is delivered to the read request only after a carriage return ends it, while backspace modifies the line being edited.
Raw mode handles characters directly according to the termios settings, and read timing is determined by parameters such as `VMIN` and `VTIME`.

A terminal session either uses the console UART sessions or a pseudo-terminal pair.
Opening `/dev/ptmx` allocates a pair in the process namespace, and `TIOCGPTN` reports its number.
The slave is exposed as `/dev/pts/N`; opening it while the pair is locked returns `EIO`, and `TIOCSPTLCK` unlocks it.
`TIOCGPTPEER` returns a slave descriptor directly from the master once the pair is unlocked, avoiding a path lookup.
Numbers are reused after both ends of a pair close.

The two ends share the termios state, line buffer, window size, signal queue, and controlling-terminal record, while each data direction keeps its own bounded queue.
Writes to the master enter the line discipline and are echoed back to the master, whereas writes to the slave are translated by the output flags and queued for master reads.
Closing the master flushes the slave input queue, makes pending slave reads observe end-of-file, and sends `SIGHUP` followed by `SIGCONT` to the foreground process group.
After every slave closes, master reads drain the remaining queued data and then report `EIO`, and blocked `poll` waiters observe `POLLHUP`.

Terminal ioctls query and modify attributes, window, and controlling terminal state.
Exclusive mode blocks new opens of the controlling terminal, and injected input follows the line discipline.
Stopping output blocks ordinary writers until it resumes and makes nonblocking writes return `EAGAIN`.
Drain and POSIX break requests wait for queued output.
The UART interface does not generate a break signal.
The master cannot become a controlling terminal, so the shared session and foreground group are attached through the slave.
The foreground process group determines the recipients of terminal control character signals, and the session and process group state work with the Shell to complete job control.
Console output is submitted through devmgr's UART session, while pseudo-terminal output stays in the pair's queues.

## Time and System Information

The monotonic clock and sleep use native time capabilities, and realtime queries are obtained through the RTC session.
`/dev/rtc`, `/dev/rtc0`, and `/dev/misc/rtc` are virtual character devices backed by that session, and BusyBox `hwclock` opens them in this fallback order.
They support `open`, `read` of one 36-byte `struct rtc_time`, and the `RTC_RD_TIME` and `RTC_SET_TIME` ioctls.
`read` returns UTC fields in binary form with a 24-hour clock, months counted from zero, and years since 1900.
`RTC_SET_TIME` requires effective user ID 0 and returns `EPERM` otherwise, while malformed calendars return `EINVAL`.
The `RTC_AIE`, `RTC_UIE`, `RTC_PIE`, and `RTC_WIE` controls return `EINVAL` because alarm and interrupt support is not implemented, and other ioctls return `ENOTTY`.
`clock_gettime`, `clock_getres`, `gettimeofday`, `nanosleep`, and `clock_nanosleep` handle time requests within their respective parameter ranges.
`getrandom` obtains numbers through the random number device session.
`getrusage` reports CPU time and peak resident set size for `RUSAGE_SELF`, `RUSAGE_CHILDREN`, and `RUSAGE_THREAD`, returning `EINVAL` for other targets.
`uname` returns Linux compatibility identifiers, the Arona version, and the machine type.

## Interval Timers

`setitimer` and `getitimer` provide three process interval timers: `ITIMER_REAL` counts wall time and raises `SIGALRM`, `ITIMER_VIRTUAL` counts CPU time and raises `SIGVTALRM`, and `ITIMER_PROF` counts CPU time and raises `SIGPROF`.
Each process owns at most one timer of each kind.
An `it_value` of zero disarms the timer and clears `it_interval`.
A nonzero `it_interval` reloads the timer after each expiry, and `getitimer` reports the remaining time until the next expiry.
The timer output preserves the interval and truncates the remaining time to microseconds.
`setitimer` also returns the previous value when requested, which includes the remaining time that has already elapsed.
The replacement takes effect before the old value is written, matching Linux when the output pointer faults.
An unknown `which`, a negative time value, or a microsecond field outside `0..1_000_000` returns `EINVAL`; a null `getitimer` output or an unreadable timer structure returns `EFAULT`.
A null `setitimer` input is treated as an all-zero value.

A real timer uses a one-shot native timer armed for the remaining wall time.
When it expires, the service queues the signal through the normal process signal queue and rearms the native timer for the interval.
A CPU timer accounts the process CPU time reported by the kernel and arms a native wake-up for the remaining CPU time while at least one thread is runnable.
Blocked processes keep their remaining CPU time and do not consume it, and their wake-up timer is removed, so a CPU timer does not generate periodic wake-ups or poll.
Wall-time and CPU-time expiry both use the same pending queue and signal delivery path as `kill`, including masking, handlers, and the default actions.
The interval timers are process state rather than thread state: an exiting thread does not change them.
A child created by `fork` starts without interval timers, while the timers of the calling process survive `execve`.

Both CPU timers use the same accounting basis: the kernel records one execution-time counter per thread, and the process total sums its finished threads with the current time of its live threads, including the interval that is currently being dispatched.
`ITIMER_VIRTUAL` therefore includes kernel time consumed by the process instead of counting user mode alone, and `ITIMER_PROF` uses the same value.
The service records a CPU baseline when a timer is installed, reloaded, or replaced, so only time after installation counts.
