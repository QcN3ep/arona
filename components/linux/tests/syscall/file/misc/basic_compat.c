// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static void test_brk_mmap(void) {
    long cur = SC(SYS_BRK, 0);
    CHECK(cur > 0);

    long mapped = SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(mapped >= cur + 4096);
    CHECK((mapped & 4095) == 0);
    volatile unsigned char *map_ptr = (volatile unsigned char *)mapped;
    map_ptr[0] = 0x5a;
    map_ptr[4095] = 0xa5;
    CHECK(map_ptr[0] == 0x5a && map_ptr[4095] == 0xa5);

    CHECK(SC(SYS_BRK, cur + 64) == cur + 64);
    CHECK(SC(SYS_BRK, cur + 128) == cur + 128);
    volatile unsigned char *heap = (volatile unsigned char *)cur;
    heap[0] = 0x11;
    heap[64] = 0x22;
    heap[127] = 0x33;
    CHECK(heap[0] == 0x11 && heap[64] == 0x22 && heap[127] == 0x33);
    CHECK(SC(SYS_BRK, 0) == cur + 128);

    CHECK(SC(SYS_BRK, cur) == cur);
    CHECK(SC(SYS_MUNMAP, mapped, 4096) == 0);
}

static void test_at_fdcwd_and_opath(void) {
    CHECK(SC(SYS_CHDIR, P("/var")) == 0);
    long unlink_init = SC(SYS_UNLINKAT, -100L, P("misc-compat"), 0);
    CHECK(unlink_init == 0 || unlink_init == -ENOENT);

    long fd = SC(SYS_OPENAT, -100L, P("misc-compat"), O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0);
    CHECK(misc_write(fd, "ok", 2) == 2);
    CHECK(SC(SYS_LSEEK, fd, 0, 0) == 0);
    char buffer[4];
    CHECK(misc_read(fd, buffer, 2) == 2 && buffer[0] == 'o' && buffer[1] == 'k');
    CHECK(misc_close(fd) == 0);

    long fd_u32 = SC(SYS_OPENAT, (long)0xffffff9cUL, P("misc-compat"), O_RDONLY, 0);
    CHECK(fd_u32 >= 0);
    buffer[0] = 0;
    buffer[1] = 0;
    CHECK(misc_read(fd_u32, buffer, 2) == 2 && buffer[0] == 'o' && buffer[1] == 'k');
    CHECK(misc_close(fd_u32) == 0);

    struct timespec times[2] = {{1234, 5}, {5678, 6}};
    struct statx info;
    CHECK(SC(SYS_UTIMENSAT, -100L, P("misc-compat"), P(times), 0) == 0);
    CHECK(SC(SYS_STATX, -100L, P("misc-compat"), 0, 0x7ff, P(&info)) == 0);
    CHECK(info.accessed.seconds == 1234 && info.modified.seconds == 5678);

    times[0].seconds = 2345;
    times[1].seconds = 6789;
    CHECK(SC(SYS_UTIMENSAT, (long)0xffffff9cUL, P("misc-compat"), P(times), 0) == 0);
    CHECK(SC(SYS_STATX, (long)0xffffff9cUL, P("misc-compat"), 0, 0x7ff, P(&info)) == 0);
    CHECK(info.accessed.seconds == 2345 && info.modified.seconds == 6789);

    long path_fd = SC(SYS_OPENAT, (long)0xffffff9cUL, P("misc-compat"), O_PATH, 0);
    CHECK(path_fd >= 0);
    CHECK_ERR(SC(SYS_READ, path_fd, P(buffer), 1), EBADF);
    CHECK_ERR(SC(SYS_WRITE, path_fd, P("x"), 1), EBADF);
    CHECK_ERR(SC(SYS_LSEEK, path_fd, 0, 0), EBADF);
    CHECK(misc_close(path_fd) == 0);

    CHECK_ERR(SC(SYS_READ, -1L, P(buffer), 1), EBADF);
    CHECK_ERR(SC(SYS_WRITE, -1L, P("x"), 1), EBADF);
    CHECK_ERR(SC(SYS_LSEEK, -1L, 0, 0), EBADF);

    CHECK(SC(SYS_UNLINKAT, (long)0xffffff9cUL, P("misc-compat"), 0) == 0);
    CHECK(SC(SYS_CHDIR, P("/")) == 0);
}

static void test_pipe_fork_and_kill(void) {
    int p2c[2];
    int c2p[2];
    CHECK(SC(SYS_PIPE2, P(p2c), 0) == 0);
    CHECK(SC(SYS_PIPE2, P(c2p), 0) == 0);

    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(misc_close(p2c[1]) == 0);
        CHECK(misc_close(c2p[0]) == 0);
        CHECK(misc_write(c2p[1], "hi", 2) == 2);
        char byte = 0;
        CHECK(misc_read(p2c[0], &byte, 1) == 0);
        CHECK(misc_close(p2c[0]) == 0);
        CHECK(misc_close(c2p[1]) == 0);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }

    CHECK(misc_close(p2c[0]) == 0);
    CHECK(misc_close(c2p[1]) == 0);
    char buffer[4];
    CHECK(misc_read_all(c2p[0], buffer, 2) == 2 && buffer[0] == 'h' && buffer[1] == 'i');

    CHECK(SC(SYS_KILL, -1L, 0) == 0);
    CHECK(misc_close(p2c[1]) == 0);
    CHECK(misc_read(c2p[0], buffer, 1) == 0);
    CHECK(misc_close(c2p[0]) == 0);

    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child);
    CHECK((status & 0x7f) == 0 && ((status >> 8) & 0xff) == 0);

    CHECK_ERR(SC(SYS_KILL, -1L, 0), ESRCH);
    CHECK_ERR(SC(SYS_KILL, 999999L, 0), ESRCH);
}

static void check_pseudo_statfs(long fd, long expected_magic) {
    struct statfs {
        long f_type, f_bsize, f_blocks, f_bfree, f_bavail, f_files, f_ffree;
        long f_fsid, f_namelen, f_frsize, f_flags, f_spare[4];
    } info;
    _Static_assert(sizeof(info) == 120, "unexpected statfs layout");
    CHECK(SC(SYS_FSTATFS, fd, P(&info)) == 0);
    CHECK(info.f_type == expected_magic);
    CHECK(info.f_bsize == 4096);
    CHECK(info.f_namelen == 255);
}

static void test_pseudo_fstatfs(void) {
    int pipe_fds[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    check_pseudo_statfs(pipe_fds[0], 0x50495045L);
    check_pseudo_statfs(pipe_fds[1], 0x50495045L);
    CHECK(misc_close(pipe_fds[0]) == 0);
    CHECK(misc_close(pipe_fds[1]) == 0);

    int sock_fds[2];
    CHECK(SC(SYS_SOCKETPAIR, 1, 1, 0, P(sock_fds)) == 0);
    check_pseudo_statfs(sock_fds[0], 0x534f434bL);
    CHECK(misc_close(sock_fds[0]) == 0);
    CHECK(misc_close(sock_fds[1]) == 0);

    long efd = SC(SYS_EVENTFD2, 0, 0);
    CHECK(efd >= 0);
    check_pseudo_statfs(efd, 0x09041934L);
    CHECK_ERR(SC(SYS_FSTATFS, efd, 8), EFAULT);
    CHECK(misc_close(efd) == 0);

    long epfd = SC(SYS_EPOLL_CREATE1, 0);
    CHECK(epfd >= 0);
    check_pseudo_statfs(epfd, 0x09041934L);
    CHECK(misc_close(epfd) == 0);
}

struct record_lock {
    short type, whence;
    long start, length;
    int pid;
};
_Static_assert(sizeof(struct record_lock) == 32, "unexpected record lock layout");

static void set_record_lock(volatile struct record_lock *lock, short type, short whence,
                            long start, long length, int pid) {
    lock->type = type;
    lock->whence = whence;
    lock->start = start;
    lock->length = length;
    lock->pid = pid;
}

static void test_record_locks(void) {
    const int get_lock = 5, set_lock = 6, wait_lock = 7;
    const short read_lock = 0, write_lock = 1, unlock = 2;
    const char *path = "/var/misc-record-lock";
    long fd = misc_open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    CHECK(fd >= 0 && SC(SYS_FTRUNCATE, fd, 128) == 0);
    long other = misc_open(path, O_RDONLY, 0);
    CHECK(other >= 0);

    struct record_lock lock;
    set_record_lock(&lock, write_lock, 2, -72, -16, 0);
    CHECK(SC(SYS_FCNTL, fd, set_lock, P(&lock)) == 0);
    set_record_lock(&lock, read_lock, 0, 44, 4, -1);
    CHECK(SC(SYS_FCNTL, other, get_lock, P(&lock)) == 0);
    CHECK(lock.type == unlock && lock.start == 44 && lock.length == 4 && lock.pid == -1);
    lock.type = write_lock;
    CHECK_ERR(SC(SYS_FCNTL, other, set_lock, P(&lock)), EBADF);
    CHECK_ERR(SC(SYS_FCNTL, fd, get_lock, 0), EFAULT);
    lock.whence = -1;
    CHECK_ERR(SC(SYS_FCNTL, fd, set_lock, P(&lock)), EINVAL);
    CHECK_ERR(SC(SYS_FCNTL, fd, 999, P(&lock)), EINVAL);

    int ready[2];
    CHECK(SC(SYS_PIPE2, P(ready), 0) == 0);
    long parent = SC(SYS_GETPID);
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        set_record_lock(&lock, read_lock, 0, 44, 4, 0);
        CHECK(SC(SYS_FCNTL, fd, get_lock, P(&lock)) == 0);
        CHECK(lock.type == write_lock && lock.whence == 0 && lock.start == 40);
        CHECK(lock.length == 16 && lock.pid == parent);
        set_record_lock(&lock, write_lock, 0, 44, 4, 0);
        CHECK_ERR(SC(SYS_FCNTL, fd, set_lock, P(&lock)), EAGAIN);
        lock.start = 56;
        CHECK(SC(SYS_FCNTL, fd, set_lock, P(&lock)) == 0);
        lock.start = 44;
        CHECK(misc_write(ready[1], "x", 1) == 1);
        CHECK(SC(SYS_FCNTL, fd, wait_lock, P(&lock)) == 0);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    char byte;
    CHECK(misc_read(ready[0], &byte, 1) == 1 && byte == 'x');
    CHECK(misc_close(other) == 0);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    set_record_lock(&lock, write_lock, 0, 0, 0, 0);
    CHECK(SC(SYS_FCNTL, fd, get_lock, P(&lock)) == 0 && lock.type == unlock);
    CHECK(misc_close(ready[0]) == 0 && misc_close(ready[1]) == 0);
    CHECK(misc_close(fd) == 0 && SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);
}

enum {
    TEXT_PROC_FD = 59,
    TEXT_GO_FD = 60,
    TEXT_READY_FD = 61,
    TEXT_BUSY = 26,
    TEXT_LINKAT = 37,
};

int text_busy_hold_main(void) {
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child != 0) return 42;
    CHECK(misc_write(TEXT_READY_FD, "r", 1) == 1);
    char ready;
    CHECK(misc_read(TEXT_GO_FD, &ready, 1) == 1 && ready == 'g');
    return 42;
}

static void test_executable_write_exclusion(void) {
    const char *path = "/var/misc-text-busy";
    const char *link = "/var/misc-text-busy-link";
    const char *proc = "/proc/self/fd/59";
    const char *argv[] = {path, "text-busy-hold", 0};
    long source = misc_open("/bin/linux-fs-misc", O_RDONLY, 0);
    long writer = misc_open(path, O_CREAT | O_EXCL | O_RDWR, 0700);
    CHECK(source >= 0 && writer >= 0);
    struct stat info;
    CHECK(SC(SYS_FSTAT, source, P(&info)) == 0 && info.size > 0);
    long size = info.size;
    for (long left = size; left > 0;) {
        long count = SC(SYS_SENDFILE, writer, source, 0, left);
        CHECK(count > 0 && count <= left);
        left -= count;
    }
    CHECK(misc_close(source) == 0);
    CHECK(SC(TEXT_LINKAT, AT_FDCWD, P(path), AT_FDCWD, P(link), 0) == 0);
    CHECK_ERR(SC(SYS_EXECVE, P(link), P(argv), 0), TEXT_BUSY);
    long duplicate = SC(SYS_DUP, writer);
    CHECK(duplicate >= 0 && misc_close(writer) == 0);
    CHECK_ERR(SC(SYS_EXECVE, P(link), P(argv), 0), TEXT_BUSY);
    CHECK(misc_close(duplicate) == 0);

    long reader = misc_open(link, O_RDONLY, 0);
    CHECK(reader >= 0 && SC(SYS_DUP3, reader, TEXT_PROC_FD, O_CLOEXEC) == TEXT_PROC_FD);
    CHECK(misc_close(reader) == 0);
    int go[2], ready[2];
    CHECK(SC(SYS_PIPE2, P(go), 0) == 0 && SC(SYS_PIPE2, P(ready), 0) == 0);
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(SYS_DUP3, go[0], TEXT_GO_FD, 0) == TEXT_GO_FD);
        CHECK(SC(SYS_DUP3, ready[1], TEXT_READY_FD, 0) == TEXT_READY_FD);
        CHECK(misc_close(go[0]) == 0 && misc_close(go[1]) == 0);
        CHECK(misc_close(ready[0]) == 0 && misc_close(ready[1]) == 0);
        SC(SYS_EXECVE, P(path), P(argv), 0);
        misc_fail(__LINE__);
    }
    CHECK(misc_close(go[0]) == 0 && misc_close(ready[1]) == 0);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == (42 << 8));
    char byte;
    CHECK(misc_read(ready[0], &byte, 1) == 1 && byte == 'r');
    CHECK_ERR(misc_open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600), TEXT_BUSY);
    CHECK_ERR(misc_open(link, O_WRONLY, 0), TEXT_BUSY);
    CHECK_ERR(misc_open(proc, O_RDWR, 0), TEXT_BUSY);
    CHECK(SC(SYS_FSTAT, TEXT_PROC_FD, P(&info)) == 0 && info.size == size);
    CHECK(misc_write(go[1], "g", 1) == 1);
    CHECK(misc_read(ready[0], &byte, 1) == 0);
    writer = misc_open(proc, O_RDWR, 0);
    CHECK(writer >= 0 && misc_close(writer) == 0);
    CHECK(misc_close(TEXT_PROC_FD) == 0);
    CHECK(misc_close(go[1]) == 0 && misc_close(ready[0]) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(link), 0) == 0);
}

static void test_signal_pending_limit(void) {
    const int signal = 35;
    const int pending_limit = 11;
    const int queue_process = 138, queue_thread = 240, timed_wait = 137;
    const unsigned long mask = 1UL << (signal - 1);
    struct rlimit previous, limit = {1, 1};
    long pid = SC(SYS_GETPID);
    CHECK(SC(SYS_PRLIMIT64, 0, pending_limit, P(&limit), P(&previous)) == 0);
    CHECK(SC(SYS_RT_SIGPROCMASK, 0, P(&mask), 0, 8) == 0);
    unsigned long info[16];
    for (volatile unsigned long *word = info; word < info + 16; ++word) *word = 0;
    info[1] = (unsigned int)-1;
    info[2] = (unsigned int)pid;
    info[3] = 0x123456789abUL;

    int sync[2];
    CHECK(SC(SYS_PIPE2, P(sync), 0) == 0);
    CHECK(SC(queue_process, pid, signal, P(info)) == 0);
    CHECK_ERR(SC(queue_thread, pid, pid, signal, P(info)), EAGAIN);
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK_ERR(SC(queue_process, SC(SYS_GETPID), signal, P(info)), EAGAIN);
        CHECK(misc_write(sync[1], "r", 1) == 1);
        for (;;) SC(124);
    }
    char byte;
    CHECK(misc_read(sync[0], &byte, 1) == 1 && byte == 'r');
    struct timespec immediate = {0, 0};
    unsigned long received[16];
    CHECK(SC(timed_wait, P(&mask), P(received), P(&immediate), 8) == signal);
    CHECK((int)received[1] == -1 && received[3] == info[3]);
    CHECK(SC(queue_process, child, signal, P(info)) == 0);
    CHECK_ERR(SC(queue_process, pid, signal, P(info)), EAGAIN);
    CHECK(SC(SYS_KILL, child, 9) == 0);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 9);
    CHECK(SC(queue_thread, pid, pid, signal, P(info)) == 0);
    CHECK(SC(timed_wait, P(&mask), P(received), P(&immediate), 8) == signal);
    CHECK(received[3] == info[3]);

    int timer = -1;
    CHECK(SC(107, 1, 0, P(&timer)) == 0);
    CHECK_ERR(SC(queue_process, pid, signal, P(info)), EAGAIN);
    CHECK(SC(111, timer) == 0);
    CHECK(SC(queue_process, pid, signal, P(info)) == 0);
    CHECK(SC(timed_wait, P(&mask), 0, P(&immediate), 8) == signal);
    CHECK_ERR(SC(queue_process, pid, signal, 0), EFAULT);
    CHECK(SC(SYS_RT_SIGPROCMASK, 1, P(&mask), 0, 8) == 0);
    CHECK(SC(SYS_PRLIMIT64, 0, pending_limit, P(&previous), 0) == 0);
    CHECK(misc_close(sync[0]) == 0 && misc_close(sync[1]) == 0);
}

static void test_directory_procfd_link(void) {
    const char *path = "/tmp/procfd-dir";
    const char *renamed = "/tmp/procfd-renamed";
    const char *fd_path = "/proc/self/fd/55";
    const int readlinkat = 78, renameat = 38;
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(path), 0700) == 0);
    long directory = misc_open(path, O_PATH | O_DIRECTORY, 0);
    CHECK(directory >= 0 && SC(SYS_DUP3, directory, 55, 0) == 55);
    CHECK(misc_close(directory) == 0);
    char target[32];
    long length = SC(readlinkat, AT_FDCWD, P(fd_path), P(target), sizeof(target));
    CHECK(length == 15);
    for (long index = 0; index < length; ++index) CHECK(target[index] == path[index]);
    CHECK(SC(renameat, AT_FDCWD, P(path), AT_FDCWD, P(renamed)) == 0);
    length = SC(readlinkat, AT_FDCWD, P(fd_path), P(target), sizeof(target));
    CHECK(length == 19);
    for (long index = 0; index < length; ++index) CHECK(target[index] == renamed[index]);
    struct stat by_fd;
    struct statx by_path;
    CHECK(SC(SYS_FSTAT, 55, P(&by_fd)) == 0);
    CHECK(misc_statx(renamed, 0, &by_path) == 0 && by_path.inode == by_fd.inode);
    CHECK(misc_close(55) == 0);
    CHECK_ERR(SC(readlinkat, AT_FDCWD, P(fd_path), P(target), sizeof(target)), ENOENT);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(renamed), 0x200) == 0);

    directory = misc_open("/proc/sys", O_PATH | O_DIRECTORY, 0);
    CHECK(directory >= 0 && SC(SYS_DUP3, directory, 55, 0) == 55);
    CHECK(misc_close(directory) == 0);
    length = SC(readlinkat, AT_FDCWD, P(fd_path), P(target), sizeof(target));
    CHECK(length == 9);
    for (long index = 0; index < length; ++index) CHECK(target[index] == "/proc/sys"[index]);
    CHECK(misc_close(55) == 0);
}

static unsigned long fdinfo_field(const char *path, const char *field, unsigned base) {
    char bytes[128];
    long fd = misc_open(path, O_RDONLY, 0);
    CHECK(fd >= 0);
    long count = misc_read(fd, bytes, sizeof(bytes));
    CHECK(count > 0 && misc_close(fd) == 0);
    for (long line = 0; line < count; ++line) {
        unsigned i = 0;
        while (field[i] && line + i < count && bytes[line + i] == field[i]) ++i;
        if (!field[i]) {
            unsigned long value = 0;
            long offset = line + i;
            CHECK(offset < count && bytes[offset] == '\t');
            for (++offset; offset < count && bytes[offset] != '\n'; ++offset) {
                unsigned digit = (unsigned)(bytes[offset] - '0');
                CHECK(digit < base);
                value = base * value + digit;
            }
            return value;
        }
        while (line < count && bytes[line] != '\n') ++line;
    }
    misc_fail(__LINE__);
    return 0;
}

static void test_fdinfo(void) {
    const char *path = "/tmp/misc-fdinfo";
    const char *info = "/proc/self/fdinfo/54";
    const char *alias = "/proc/thread-self/fdinfo/54";
    long fd = misc_open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    CHECK(fd >= 0 && SC(SYS_DUP3, fd, 54, O_CLOEXEC) == 54);
    CHECK(misc_write(fd, "xyz", 3) == 3);
    CHECK(fdinfo_field(info, "pos:", 10) == 3);
    unsigned long flags = fdinfo_field(alias, "flags:", 8);
    CHECK((flags & (O_CLOEXEC | 3)) == (O_CLOEXEC | O_RDWR));
    CHECK(SC(SYS_FCNTL, 54, 2, 0) == 0);
    CHECK(SC(SYS_FCNTL, fd, 4, O_APPEND) == 0);
    flags = fdinfo_field(info, "flags:", 8);
    CHECK((flags & (O_CLOEXEC | O_APPEND)) == O_APPEND);
    struct statx statx;
    CHECK(misc_statx(path, 0, &statx) == 0);
    CHECK(fdinfo_field(info, "ino:", 10) == statx.inode);
    CHECK(fdinfo_field(info, "mnt_id:", 10) == statx.mount);
    CHECK(misc_close(fd) == 0 && misc_close(54) == 0);
    CHECK_ERR(misc_open(info, O_RDONLY, 0), ENOENT);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);

    fd = misc_open("/tmp", O_RDONLY | O_DIRECTORY, 0);
    CHECK(fd >= 0 && SC(SYS_DUP3, fd, 54, 0) == 54);
    CHECK(misc_statx("/tmp", 0, &statx) == 0);
    CHECK(fdinfo_field(info, "pos:", 10) == 0);
    CHECK(fdinfo_field(info, "ino:", 10) == statx.inode);
    CHECK(fdinfo_field(info, "mnt_id:", 10) == statx.mount);
    CHECK(misc_close(fd) == 0 && misc_close(54) == 0);
}

static void test_directory_mutation_permissions(void) {
    const int linkat = 37, renameat = 38;
    const char *denied = "/var/misc-mutate";
    const char *source = "/var/misc-mutate/source";
    const char *dest = "/var/misc-mutate/dest";
    const char *alias = "/var/misc-mutate-alias";
    const char *aliased_dest = "/var/misc-mutate-alias/dest";
    const char *sticky = "/var/misc-mutate-sticky";
    const char *victim = "/var/misc-mutate-sticky/victim";
    const char *replacement = "/var/misc-mutate-sticky/replacement";
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(denied), 0755) == 0);
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(sticky), 0777) == 0);
    CHECK(SC(SYS_FCHMODAT, AT_FDCWD, P(sticky), 01777, 0) == 0);
    long file = misc_open(source, O_CREAT | O_EXCL | O_RDWR, 0644);
    CHECK(file >= 0 && misc_close(file) == 0);
    file = misc_open(victim, O_CREAT | O_EXCL | O_RDWR, 0666);
    CHECK(file >= 0 && misc_close(file) == 0);
    CHECK(SC(SYS_SYMLINKAT, P(denied), AT_FDCWD, P(alias)) == 0);
    CHECK_ERR(SC(linkat, AT_FDCWD, P(denied), AT_FDCWD, P(dest), 0), EPERM);

    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(SYS_SETRESUID, 1234, 1234, 1234) == 0);
        file = misc_open(source, O_CREAT | O_RDONLY, 0600);
        CHECK(file >= 0 && misc_close(file) == 0);
        CHECK_ERR(misc_open(source, O_CREAT | O_EXCL | O_RDONLY, 0600), EEXIST);
        CHECK_ERR(misc_open(aliased_dest, O_CREAT | O_RDONLY, 0600), EACCES);
        CHECK_ERR(SC(linkat, AT_FDCWD, P(source), AT_FDCWD, P(aliased_dest), 0), EACCES);
        CHECK_ERR(SC(renameat, AT_FDCWD, P(source), AT_FDCWD, P(dest)), EACCES);
        CHECK_ERR(SC(SYS_MKDIRAT, AT_FDCWD, P(dest), 0700), EACCES);
        CHECK_ERR(SC(SYS_SYMLINKAT, P(source), AT_FDCWD, P(dest)), EACCES);
        CHECK_ERR(SC(SYS_UNLINKAT, AT_FDCWD, P(source), 0), EACCES);
        CHECK_ERR(SC(SYS_UNLINKAT, AT_FDCWD, P(victim), 0), EPERM);
        CHECK_ERR(SC(renameat, AT_FDCWD, P(victim), AT_FDCWD, P(replacement)), EPERM);
        file = misc_open(replacement, O_CREAT | O_EXCL | O_RDWR, 0600);
        CHECK(file >= 0 && misc_close(file) == 0);
        CHECK_ERR(SC(renameat, AT_FDCWD, P(replacement), AT_FDCWD, P(victim)), EPERM);
        CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(replacement), 0) == 0);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    struct statx info;
    CHECK(misc_statx(source, 0, &info) == 0 && info.links == 1);
    CHECK(misc_statx(victim, 0, &info) == 0 && info.links == 1);
    CHECK_ERR(misc_statx(dest, 0, &info), ENOENT);
    CHECK_ERR(misc_statx(replacement, 0, &info), ENOENT);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(source), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(victim), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(alias), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(denied), 0x200) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(sticky), 0x200) == 0);
}

static void test_array_map(void) {
    enum { SYS_BPF = 280 };
    enum { CREATE_MAP, LOOKUP, UPDATE, DELETE_KEY, NEXT };
    unsigned create[5] = {2, 4, 8, 2, 0};
    long fd = SC(SYS_BPF, CREATE_MAP, P(create), sizeof(create));
    CHECK(fd >= 0 && SC(SYS_FCNTL, fd, F_GETFD, 0) == 1);
    unsigned key = 1;
    unsigned long value = 99;
    struct {
        unsigned fd, pad;
        unsigned long key, value, flags;
    } attr = {(unsigned)fd, 0, P(&key), P(&value), 0};
    CHECK(SC(SYS_BPF, LOOKUP, P(&attr), sizeof(attr)) == 0 && value == 0);
    value = 42;
    attr.flags = 1;
    CHECK_ERR(SC(SYS_BPF, UPDATE, P(&attr), sizeof(attr)), EEXIST);
    attr.flags = 2;
    CHECK(SC(SYS_BPF, UPDATE, P(&attr), sizeof(attr)) == 0);
    attr.value = 0;
    CHECK_ERR(SC(SYS_BPF, UPDATE, P(&attr), sizeof(attr)), EFAULT);
    long other = SC(SYS_DUP, fd);
    CHECK(other >= 0 && misc_close(fd) == 0);
    attr.fd = (unsigned)other;
    attr.flags = 0;
    attr.value = P(&value);
    value = 0;
    CHECK(SC(SYS_BPF, LOOKUP, P(&attr), sizeof(attr)) == 0 && value == 42);
    CHECK_ERR(SC(SYS_BPF, NEXT, P(&attr), sizeof(attr)), ENOENT);
    key = 99;
    CHECK(SC(SYS_BPF, NEXT, P(&attr), sizeof(attr)) == 0 && value == 0);
    CHECK_ERR(SC(SYS_BPF, LOOKUP, P(&attr), sizeof(attr)), ENOENT);
    attr.value = 0;
    CHECK_ERR(SC(SYS_BPF, DELETE_KEY, P(&attr), sizeof(attr)), EINVAL);
    CHECK(misc_close(other) == 0);
}

int basic_compat_main(void) {
    test_array_map();
    test_directory_mutation_permissions();
    test_directory_procfd_link();
    test_fdinfo();
    test_signal_pending_limit();
    test_record_locks();
    test_executable_write_exclusion();
    test_brk_mmap();
    test_at_fdcwd_and_opath();
    test_pipe_fork_and_kill();
    test_pseudo_fstatfs();
    return 42;
}
