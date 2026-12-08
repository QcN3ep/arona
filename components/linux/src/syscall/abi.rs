// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Linux syscall numbers, error codes, and register conventions.

use crate::elf::Machine;
use runtime::trap::UserState;

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/unistd.h?h=v6.12
pub(super) const SETXATTR: usize = 5;
pub(super) const LSETXATTR: usize = 6;
pub(super) const FSETXATTR: usize = 7;
pub(super) const GETXATTR: usize = 8;
pub(super) const LGETXATTR: usize = 9;
pub(super) const FGETXATTR: usize = 10;
pub(super) const LISTXATTR: usize = 11;
pub(super) const LLISTXATTR: usize = 12;
pub(super) const FLISTXATTR: usize = 13;
pub(super) const REMOVEXATTR: usize = 14;
pub(super) const LREMOVEXATTR: usize = 15;
pub(super) const FREMOVEXATTR: usize = 16;
pub(super) const GETCWD: usize = 17;
pub(super) const INOTIFY_INIT1: usize = 26;
pub(super) const INOTIFY_ADD_WATCH: usize = 27;
pub(super) const INOTIFY_RM_WATCH: usize = 28;
pub(super) const EVENTFD2: usize = 19;
pub(super) const EPOLL_CREATE1: usize = 20;
pub(super) const EPOLL_CTL: usize = 21;
pub(super) const EPOLL_PWAIT: usize = 22;
pub(super) const DUP: usize = 23;
pub(super) const DUP3: usize = 24;
pub(super) const FCNTL: usize = 25;
pub(super) const IOCTL: usize = 29;
pub(super) const FLOCK: usize = 32;
pub(super) const MKNODAT: usize = 33;
pub(super) const MKDIRAT: usize = 34;
pub(super) const UNLINKAT: usize = 35;
pub(super) const SYMLINKAT: usize = 36;
pub(super) const LINKAT: usize = 37;
pub(super) const RENAMEAT: usize = 38;
pub(super) const UMOUNT2: usize = 39;
pub(super) const MOUNT: usize = 40;
pub(super) const STATFS: usize = 43;
pub(super) const TRUNCATE: usize = 45;
pub(super) const FSTATFS: usize = 44;
pub(super) const FACCESSAT: usize = 48;
pub(super) const FTRUNCATE: usize = 46;
pub(super) const FALLOCATE: usize = 47;
pub(super) const CHDIR: usize = 49;
pub(super) const FCHDIR: usize = 50;
pub(super) const FCHMOD: usize = 52;
pub(super) const FCHMODAT: usize = 53;
pub(super) const FCHOWNAT: usize = 54;
pub(super) const FCHOWN: usize = 55;
pub(super) const OPENAT: usize = 56;
pub(super) const CLOSE: usize = 57;
pub(super) const PIPE2: usize = 59;
pub(super) const GETDENTS64: usize = 61;
pub(crate) const LSEEK: usize = 62;
pub(crate) const READ: usize = 63;
pub(crate) const WRITE: usize = 64;
pub(super) const READV: usize = 65;
pub(super) const WRITEV: usize = 66;
pub(crate) const PREAD64: usize = 67;
pub(crate) const PWRITE64: usize = 68;
pub(super) const PREADV: usize = 69;
pub(super) const PWRITEV: usize = 70;
pub(super) const SENDFILE: usize = 71;
pub(super) const PSELECT6: usize = 72;
pub(super) const PPOLL: usize = 73;
pub(super) const SIGNALFD4: usize = 74;
pub(super) const SPLICE: usize = 76;
pub(super) const TEE: usize = 77;
pub(super) const READLINKAT: usize = 78;
pub(crate) const NEWFSTATAT: usize = 79;
pub(crate) const FSTAT: usize = 80;
pub(super) const SYNC: usize = 81;
pub(super) const FSYNC: usize = 82;
pub(super) const FDATASYNC: usize = 83;
pub(super) const SYNC_FILE_RANGE: usize = 84;
pub(super) const UTIMENSAT: usize = 88;
pub(super) const TIMERFD_CREATE: usize = 85;
pub(super) const TIMERFD_SETTIME: usize = 86;
pub(super) const TIMERFD_GETTIME: usize = 87;
pub(super) const PERSONALITY: usize = 92;
pub(super) const EXIT: usize = 93;
pub(super) const EXIT_GROUP: usize = 94;
pub(super) const WAITID: usize = 95;
pub(super) const SET_TID_ADDRESS: usize = 96;
pub(super) const FUTEX: usize = 98;
pub(super) const SET_ROBUST_LIST: usize = 99;
pub(super) const GET_ROBUST_LIST: usize = 100;
pub(super) const NANOSLEEP: usize = 101;
pub(super) const GETITIMER: usize = 102;
pub(super) const SETITIMER: usize = 103;
pub(super) const TIMER_CREATE: usize = 107;
pub(super) const TIMER_GETTIME: usize = 108;
pub(super) const TIMER_GETOVERRUN: usize = 109;
pub(super) const TIMER_SETTIME: usize = 110;
pub(super) const TIMER_DELETE: usize = 111;
pub(super) const ADJTIMEX: usize = 171;
pub(super) const CLOCK_GETTIME: usize = 113;
pub(super) const CLOCK_GETRES: usize = 114;
pub(super) const CLOCK_NANOSLEEP: usize = 115;
pub(super) const SYSLOG: usize = 116;
pub(super) const SCHED_SETPARAM: usize = 118;
pub(super) const SCHED_SETSCHEDULER: usize = 119;
pub(super) const SCHED_GETSCHEDULER: usize = 120;
pub(super) const SCHED_GETPARAM: usize = 121;
pub(super) const SCHED_SETAFFINITY: usize = 122;
pub(super) const SCHED_GETAFFINITY: usize = 123;
pub(super) const SCHED_YIELD: usize = 124;
pub(super) const SCHED_GET_PRIORITY_MAX: usize = 125;
pub(super) const SCHED_GET_PRIORITY_MIN: usize = 126;
pub(super) const SCHED_RR_GET_INTERVAL: usize = 127;
pub(super) const KILL: usize = 129;
pub(super) const TKILL: usize = 130;
pub(super) const TGKILL: usize = 131;
pub(super) const SIGALTSTACK: usize = 132;
pub(super) const RT_SIGSUSPEND: usize = 133;
pub(super) const RT_SIGACTION: usize = 134;
pub(super) const RT_SIGPROCMASK: usize = 135;
pub(super) const RT_SIGPENDING: usize = 136;
pub(super) const RT_SIGTIMEDWAIT: usize = 137;
pub(super) const RT_SIGQUEUEINFO: usize = 138;
pub(super) const RT_SIGRETURN: usize = 139;
pub(super) const SETPRIORITY: usize = 140;
pub(super) const GETPRIORITY: usize = 141;
pub(super) const SETREGID: usize = 143;
pub(super) const SETGID: usize = 144;
pub(super) const SETREUID: usize = 145;
pub(super) const SETUID: usize = 146;
pub(super) const SETRESUID: usize = 147;
pub(super) const GETRESUID: usize = 148;
pub(super) const SETRESGID: usize = 149;
pub(super) const GETRESGID: usize = 150;
pub(super) const TIMES: usize = 153;
pub(super) const SETPGID: usize = 154;
pub(super) const GETPGID: usize = 155;
pub(super) const GETSID: usize = 156;
pub(super) const SETSID: usize = 157;
pub(super) const GETGROUPS: usize = 158;
pub(super) const SETGROUPS: usize = 159;
pub(super) const UNAME: usize = 160;
pub(super) const SETHOSTNAME: usize = 161;
pub(super) const SETDOMAINNAME: usize = 162;
pub(super) const GETRLIMIT: usize = 163;
pub(super) const SETRLIMIT: usize = 164;
pub(super) const GETRUSAGE: usize = 165;
pub(super) const UMASK: usize = 166;
pub(super) const PRCTL: usize = 167;
pub(super) const GETTIMEOFDAY: usize = 169;
pub(crate) const GETPID: usize = 172;
pub(crate) const GETPPID: usize = 173;
pub(crate) const GETUID: usize = 174;
pub(crate) const GETEUID: usize = 175;
pub(crate) const GETGID: usize = 176;
pub(crate) const GETEGID: usize = 177;
pub(crate) const GETTID: usize = 178;
pub(super) const SYSINFO: usize = 179;
// POSIX message queues follow the asm-generic numbering. The x86_64 numbers
// (240-245) collide with accept4 and recvmmsg here and are not used.
pub(super) const MQ_OPEN: usize = 180;
pub(super) const MQ_UNLINK: usize = 181;
pub(super) const MQ_TIMEDSEND: usize = 182;
pub(super) const MQ_TIMEDRECEIVE: usize = 183;
pub(super) const MQ_NOTIFY: usize = 184;
pub(super) const MQ_GETSETATTR: usize = 185;
pub(super) const MSGGET: usize = 186;
pub(super) const MSGCTL: usize = 187;
pub(super) const MSGRCV: usize = 188;
pub(super) const MSGSND: usize = 189;
pub(super) const SEMGET: usize = 190;
pub(super) const SEMCTL: usize = 191;
pub(super) const SEMTIMEDOP: usize = 192;
pub(super) const SEMOP: usize = 193;
pub(super) const SHMGET: usize = 194;
pub(super) const SHMCTL: usize = 195;
pub(super) const SHMAT: usize = 196;
pub(super) const SHMDT: usize = 197;
pub(super) const SOCKET: usize = 198;
pub(super) const SOCKETPAIR: usize = 199;
pub(super) const BIND: usize = 200;
pub(super) const LISTEN: usize = 201;
pub(super) const ACCEPT: usize = 202;
pub(super) const CONNECT: usize = 203;
pub(super) const GETSOCKNAME: usize = 204;
pub(super) const GETPEERNAME: usize = 205;
pub(super) const SENDTO: usize = 206;
pub(super) const RECVFROM: usize = 207;
pub(super) const SETSOCKOPT: usize = 208;
pub(super) const GETSOCKOPT: usize = 209;
pub(super) const SHUTDOWN: usize = 210;
pub(super) const SENDMSG: usize = 211;
pub(super) const RECVMSG: usize = 212;
pub(super) const READAHEAD: usize = 213;
pub(super) const BRK: usize = 214;
pub(super) const MUNMAP: usize = 215;
pub(super) const MREMAP: usize = 216;
pub(super) const CLONE: usize = 220;
pub(super) const EXECVE: usize = 221;
pub(super) const MMAP: usize = 222;
pub(super) const FADVISE64: usize = 223;
pub(super) const MPROTECT: usize = 226;
pub(super) const MSYNC: usize = 227;
pub(super) const MLOCK: usize = 228;
pub(super) const MUNLOCK: usize = 229;
pub(super) const MLOCKALL: usize = 230;
pub(super) const MUNLOCKALL: usize = 231;
pub(super) const MINCORE: usize = 232;
pub(super) const MADVISE: usize = 233;
pub(super) const RT_TGSIGQUEUEINFO: usize = 240;
pub(super) const PERF_EVENT_OPEN: usize = 241;
pub(super) const ACCEPT4: usize = 242;
pub(super) const RECVMMSG: usize = 243;
pub(super) const WAIT4: usize = 260;
pub(super) const PRLIMIT64: usize = 261;
pub(super) const NAME_TO_HANDLE_AT: usize = 264;
pub(super) const OPEN_BY_HANDLE_AT: usize = 265;
pub(super) const SYNCFS: usize = 267;
pub(super) const SENDMMSG: usize = 269;
pub(super) const RENAMEAT2: usize = 276;
pub(super) const GETRANDOM: usize = 278;
pub(super) const MEMFD_CREATE: usize = 279;
pub(super) const BPF: usize = 280;
pub(super) const MEMBARRIER: usize = 283;
pub(super) const MLOCK2: usize = 284;
pub(super) const COPY_FILE_RANGE: usize = 285;
pub(super) const PREADV2: usize = 286;
pub(super) const PWRITEV2: usize = 287;
pub(super) const STATX: usize = 291;
pub(super) const PIDFD_SEND_SIGNAL: usize = 424;
pub(super) const OPEN_TREE: usize = 428;
pub(super) const MOVE_MOUNT: usize = 429;
pub(super) const FSOPEN: usize = 430;
pub(super) const FSCONFIG: usize = 431;
pub(super) const FSMOUNT: usize = 432;
pub(super) const FSPICK: usize = 433;
pub(super) const PIDFD_OPEN: usize = 434;
pub(super) const CLONE3: usize = 435;
pub(super) const FACCESSAT2: usize = 439;
pub(super) const EPOLL_PWAIT2: usize = 441;
pub(super) const FUTEX_WAITV: usize = 449;
pub(super) const FCHMODAT2: usize = 452;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Errno(isize);

pub(super) type SyscallResult = Result<usize, Errno>;

impl Errno {
    pub(super) fn number(self) -> usize {
        self.0 as usize
    }
}

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/errno-base.h?h=v6.12
// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/errno.h?h=v6.12
pub(crate) const EPERM: Errno = Errno(1);
pub(crate) const ENOENT: Errno = Errno(2);
pub(crate) const ESRCH: Errno = Errno(3);
pub(super) const EINTR: Errno = Errno(4);
pub(crate) const EIO: Errno = Errno(5);
pub(crate) const ENXIO: Errno = Errno(6);
pub(super) const E2BIG: Errno = Errno(7);
pub(super) const ENOEXEC: Errno = Errno(8);
pub(crate) const EBADF: Errno = Errno(9);
pub(super) const ECHILD: Errno = Errno(10);
pub(crate) const EAGAIN: Errno = Errno(11);
pub(crate) const ENOMEM: Errno = Errno(12);
pub(crate) const EACCES: Errno = Errno(13);
pub(crate) const EFAULT: Errno = Errno(14);
pub(crate) const ENOTBLK: Errno = Errno(15);
pub(crate) const EBUSY: Errno = Errno(16);
pub(crate) const EEXIST: Errno = Errno(17);
pub(super) const EXDEV: Errno = Errno(18);
pub(crate) const ENODEV: Errno = Errno(19);
pub(crate) const ENOTDIR: Errno = Errno(20);
pub(super) const EISDIR: Errno = Errno(21);
pub(crate) const EINVAL: Errno = Errno(22);
pub(crate) const EMFILE: Errno = Errno(24);
pub(crate) const ENOTTY: Errno = Errno(25);
pub(super) const ETXTBSY: Errno = Errno(26);
pub(super) const EFBIG: Errno = Errno(27);
pub(crate) const ENOSPC: Errno = Errno(28);
pub(super) const ESPIPE: Errno = Errno(29);
pub(crate) const EROFS: Errno = Errno(30);
pub(super) const EPIPE: Errno = Errno(32);
pub(super) const EDOM: Errno = Errno(33);
pub(super) const ERANGE: Errno = Errno(34);
pub(super) const ENODATA: Errno = Errno(61);
pub(super) const EDEADLK: Errno = Errno(35);
pub(crate) const ENAMETOOLONG: Errno = Errno(36);
pub(super) const ENOSYS: Errno = Errno(38);
pub(super) const ENOTEMPTY: Errno = Errno(39);
pub(crate) const ELOOP: Errno = Errno(40);
pub(super) const ENOMSG: Errno = Errno(42);
pub(super) const EIDRM: Errno = Errno(43);
pub(crate) const EOVERFLOW: Errno = Errno(75);
pub(crate) const ESTALE: Errno = Errno(116);
pub(super) const ENOTSOCK: Errno = Errno(88);
pub(super) const EDESTADDRREQ: Errno = Errno(89);
pub(super) const EMSGSIZE: Errno = Errno(90);
pub(super) const EPROTOTYPE: Errno = Errno(91);
pub(super) const ENOPROTOOPT: Errno = Errno(92);
pub(super) const EPROTONOSUPPORT: Errno = Errno(93);
pub(crate) const EOPNOTSUPP: Errno = Errno(95);
pub(super) const EAFNOSUPPORT: Errno = Errno(97);
pub(super) const EADDRINUSE: Errno = Errno(98);
pub(super) const EADDRNOTAVAIL: Errno = Errno(99);
pub(super) const ENETUNREACH: Errno = Errno(101);
pub(crate) const ECONNRESET: Errno = Errno(104);
pub(super) const EISCONN: Errno = Errno(106);
pub(super) const ENOTCONN: Errno = Errno(107);
pub(super) const ETIMEDOUT: Errno = Errno(110);
pub(super) const ECONNREFUSED: Errno = Errno(111);
pub(super) const EALREADY: Errno = Errno(114);
pub(super) const EINPROGRESS: Errno = Errno(115);
pub(super) const ECANCELED: Errno = Errno(125);

impl Machine {
    fn stack_register(self) -> usize {
        match self {
            Self::Riscv64 => 2,
            Self::LoongArch64 => 3,
        }
    }

    pub(crate) fn initial(self, entry: usize, stack: usize) -> UserState {
        let mut state = UserState {
            pc: entry,
            ..UserState::default()
        };
        state.registers[self.stack_register()] = stack;
        state
    }

    fn thread_register(self) -> usize {
        match self {
            Self::Riscv64 => 4,
            Self::LoongArch64 => 2,
        }
    }

    pub(super) fn stack_pointer(self, state: &UserState) -> usize {
        state.registers[self.stack_register()]
    }

    pub(super) fn thread_pointer(self, state: &UserState) -> usize {
        state.registers[self.thread_register()]
    }

    pub(super) fn thread_state(self, state: &mut UserState, stack: usize, tls: Option<usize>) {
        state.registers[self.stack_register()] = stack;
        if let Some(tls) = tls {
            state.registers[self.thread_register()] = tls;
        }
    }

    pub(super) fn syscall(self, state: &UserState) -> (usize, [usize; 6]) {
        let (number, first) = match self {
            Self::Riscv64 => (17, 10),
            Self::LoongArch64 => (11, 4),
        };
        (
            state.registers[number],
            state.registers[first..first + 6].try_into().unwrap(),
        )
    }

    pub(super) fn complete(self, state: &mut UserState, successor: usize, result: SyscallResult) {
        state.pc = successor;
        state.registers[match self {
            Self::Riscv64 => 10,
            Self::LoongArch64 => 4,
        }] = result.unwrap_or_else(|errno| -errno.0 as usize);
    }
}
