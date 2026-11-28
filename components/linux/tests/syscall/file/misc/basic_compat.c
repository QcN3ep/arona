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

int basic_compat_main(void) {
    test_brk_mmap();
    test_at_fdcwd_and_opath();
    test_pipe_fork_and_kill();
    test_pseudo_fstatfs();
    return 42;
}
