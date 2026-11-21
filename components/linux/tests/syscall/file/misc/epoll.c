// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

_Static_assert(sizeof(struct epoll_event) == 16 &&
                   __builtin_offsetof(struct epoll_event, data) == 8,
               "epoll_event ABI layout must match 64-bit RISC-V and LoongArch");

struct in_address {
    unsigned short family;
    unsigned char port[2];
    unsigned char address[4];
    unsigned char zero[8];
};

static volatile unsigned sigusr1_count;

static void sigusr1_handler(int number) {
    if (number == 10) {
        ++sigusr1_count;
    }
}

static void pause_ms(long ms) {
    struct timespec duration = {0, ms * 1000000L};
    CHECK(SC(SYS_NANOSLEEP, P(&duration), 0) == 0);
}

static void wait_child(long child) {
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child);
    CHECK(status == 0);
}

static void test_create_and_fd_ops(void) {
    long ep = SC(SYS_EPOLL_CREATE1, 0);
    CHECK(ep >= 0);
    CHECK(SC(SYS_FCNTL, ep, F_GETFD, 0) == 0);

    long ep_cloexec = SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC);
    CHECK(ep_cloexec >= 0);
    CHECK(SC(SYS_FCNTL, ep_cloexec, F_GETFD, 0) == 1);

    CHECK_ERR(SC(SYS_EPOLL_CREATE1, 1), EINVAL);
    CHECK_ERR(SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC | 1), EINVAL);

    unsigned char statbuf[128];
    CHECK(SC(SYS_FSTAT, ep, P(statbuf)) == 0);

    char byte = 0;
    CHECK_ERR(SC(SYS_READ, ep, P(&byte), 1), EINVAL);
    CHECK_ERR(SC(SYS_WRITE, ep, P(&byte), 1), EINVAL);
    CHECK_ERR(SC(SYS_PREAD64, ep, P(&byte), 1, 0), ESPIPE);
    CHECK_ERR(SC(SYS_PWRITE64, ep, P(&byte), 1, 0), ESPIPE);
    CHECK_ERR(SC(SYS_FSYNC, ep), EINVAL);
    CHECK(SC(SYS_LSEEK, ep, 0, 0) == 0);

    CHECK(misc_close(ep_cloexec) == 0);
    CHECK(misc_close(ep) == 0);
}

static void test_ctl_validation(void) {
    long ep = SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC);
    CHECK(ep >= 0);

    int pipe_fds[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);

    struct epoll_event ev = {EPOLLIN, 0x1122334455667788UL};
    CHECK_ERR(SC(SYS_EPOLL_CTL, 999, EPOLL_CTL_ADD, pipe_fds[0], P(&ev)), EBADF);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, 999, P(&ev)), EBADF);
    CHECK_ERR(SC(SYS_EPOLL_CTL, pipe_fds[0], EPOLL_CTL_ADD, pipe_fds[1], P(&ev)), EINVAL);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, ep, P(&ev)), EINVAL);

    long dup_ep = SC(SYS_DUP, ep);
    CHECK(dup_ep >= 0);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, dup_ep, P(&ev)), EINVAL);
    CHECK(misc_close(dup_ep) == 0);

    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, 99, pipe_fds[0], P(&ev)), EINVAL);

    long regular = misc_open("/etc/linux-data", O_RDONLY, 0);
    CHECK(regular >= 0);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, regular, P(&ev)), EPERM);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_DEL, regular, 0), EPERM);
    CHECK(misc_close(regular) == 0);

    long null_fd = misc_open("/dev/null", O_RDWR, 0);
    CHECK(null_fd >= 0);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, null_fd, P(&ev)), EPERM);
    CHECK(misc_close(null_fd) == 0);

    long path_fd = misc_open("/var", O_PATH, 0);
    CHECK(path_fd >= 0);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, path_fd, P(&ev)), EPERM);
    CHECK(misc_close(path_fd) == 0);

    // Faulting event pointer on ADD/MOD leaves interest table untouched.
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, pipe_fds[0], 0), EFAULT);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_MOD, pipe_fds[0], P(&ev)), ENOENT);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_DEL, pipe_fds[0], 0), ENOENT);

    // Duplicate ADD fails with EEXIST and preserves original registration.
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, pipe_fds[0], P(&ev)) == 0);
    struct epoll_event duplicate = {EPOLLIN, 0xdeadbeefUL};
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, pipe_fds[0], P(&duplicate)), EEXIST);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_MOD, pipe_fds[0], 0), EFAULT);
    CHECK(misc_write(pipe_fds[1], "x", 1) == 1);
    struct epoll_event out = {0, 0};
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 1);
    CHECK(out.events == EPOLLIN && out.data == 0x1122334455667788UL);
    char ch = 0;
    CHECK(misc_read(pipe_fds[0], &ch, 1) == 1 && ch == 'x');

    // DEL ignores the event pointer.
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_DEL, pipe_fds[0], 0) == 0);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_DEL, pipe_fds[0], 0), ENOENT);

    // EPOLLEXCLUSIVE validation rules.
    struct epoll_event excl = {EPOLLIN | EPOLLEXCLUSIVE, 10};
    struct epoll_event bad_excl = {EPOLLIN | EPOLLEXCLUSIVE | EPOLLONESHOT, 11};
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, pipe_fds[0], P(&bad_excl)), EINVAL);
    long nested = SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC);
    CHECK(nested >= 0);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, nested, P(&excl)), EINVAL);
    CHECK(misc_close(nested) == 0);
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, pipe_fds[0], P(&excl)) == 0);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_MOD, pipe_fds[0], P(&ev)), EINVAL);
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_DEL, pipe_fds[0], 0) == 0);
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, pipe_fds[0], P(&ev)) == 0);
    CHECK_ERR(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_MOD, pipe_fds[0], P(&excl)), EINVAL);

    CHECK(misc_close(pipe_fds[0]) == 0);
    CHECK(misc_close(pipe_fds[1]) == 0);
    CHECK(misc_close(ep) == 0);
}

static void test_level_triggered_and_round_robin(void) {
    long ep = SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC);
    CHECK(ep >= 0);

    int p1[2], p2[2];
    CHECK(SC(SYS_PIPE2, P(p1), 0) == 0);
    CHECK(SC(SYS_PIPE2, P(p2), 0) == 0);
    struct epoll_event ev1 = {EPOLLOUT | EPOLLONESHOT, 101};
    struct epoll_event ev2 = {EPOLLOUT, 202};
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, p1[1], P(&ev1)) == 0);
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, p2[1], P(&ev2)) == 0);

    // Bad maxevents and EFAULT buffer check must preserve oneshot state.
    struct epoll_event out[2];
    CHECK_ERR(SC(SYS_EPOLL_PWAIT, ep, P(out), 0, 0, 0, 8), EINVAL);
    CHECK_ERR(SC(SYS_EPOLL_PWAIT, ep, P(out), -1, 0, 0, 8), EINVAL);
    CHECK_ERR(SC(SYS_EPOLL_PWAIT, ep, P(out), 0x10000000, 0, 0, 8), EINVAL);
    CHECK_ERR(SC(SYS_EPOLL_PWAIT, ep, 0, 1, 0, 0, 8), EFAULT);

    // Round-robin rotation across maxevents == 1.
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out[0]), 1, 0, 0, 8) == 1);
    CHECK(out[0].events == EPOLLOUT && out[0].data == 101);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out[0]), 1, 0, 0, 8) == 1);
    CHECK(out[0].events == EPOLLOUT && out[0].data == 202);
    // p1[1] was ONESHOT so only p2[1] remains ready.
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(out), 2, 0, 0, 8) == 1);
    CHECK(out[0].events == EPOLLOUT && out[0].data == 202);

    // Re-arm p1[1] with MOD.
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_MOD, p1[1], P(&ev1)) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(out), 2, 0, 0, 8) == 2);

    CHECK(misc_close(p1[0]) == 0);
    CHECK(misc_close(p1[1]) == 0);
    CHECK(misc_close(p2[0]) == 0);
    CHECK(misc_close(p2[1]) == 0);
    CHECK(misc_close(ep) == 0);
}

static void test_edge_triggered_and_sources(void) {
    long ep = SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC);
    CHECK(ep >= 0);

    // Pipe EPOLLET: partial read must NOT re-trigger; new write MUST re-trigger.
    int pipe_fds[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    struct epoll_event ev = {EPOLLIN | EPOLLET, 1};
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, pipe_fds[0], P(&ev)) == 0);
    struct epoll_event out;
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);

    CHECK(misc_write(pipe_fds[1], "abcd", 4) == 4);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 1);
    CHECK(out.events == EPOLLIN && out.data == 1);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);

    char buf[4];
    CHECK(misc_read(pipe_fds[0], buf, 2) == 2);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);

    CHECK(misc_write(pipe_fds[1], "ef", 2) == 2);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 1);
    CHECK(out.events == EPOLLIN);
    CHECK(misc_read(pipe_fds[0], buf, 4) == 4);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);

    CHECK(misc_close(pipe_fds[1]) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 1);
    CHECK(out.events == EPOLLHUP);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);
    CHECK(misc_close(pipe_fds[0]) == 0);

    // Eventfd LT + ET.
    long efd = SC(SYS_EVENTFD2, 0, 0);
    CHECK(efd >= 0);
    ev.events = EPOLLIN | EPOLLET;
    ev.data = 2;
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, efd, P(&ev)) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);
    unsigned long val = 5;
    CHECK(misc_write(efd, &val, 8) == 8);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 1);
    CHECK(out.events == EPOLLIN && out.data == 2);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);
    CHECK(misc_read(efd, &val, 8) == 8 && val == 5);
    CHECK(misc_close(efd) == 0);

    // Socketpair stream + EPOLLRDHUP.
    int sp[2];
    CHECK(SC(SYS_SOCKETPAIR, 1, 1, 0, P(sp)) == 0);
    ev.events = EPOLLIN | EPOLLRDHUP;
    ev.data = 3;
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, sp[0], P(&ev)) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);
    CHECK(misc_write(sp[1], "z", 1) == 1);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 1);
    CHECK(out.events == EPOLLIN && out.data == 3);
    CHECK(misc_read(sp[0], buf, 1) == 1);
    CHECK(SC(SYS_SHUTDOWN, sp[1], 1) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 1);
    CHECK((out.events & (EPOLLIN | EPOLLRDHUP)) == (EPOLLIN | EPOLLRDHUP));
    CHECK(misc_close(sp[0]) == 0);
    CHECK(misc_close(sp[1]) == 0);

    // Signalfd.
    unsigned long mask = 1UL << (10 - 1);
    unsigned long old_mask = 0;
    CHECK(SC(SYS_RT_SIGPROCMASK, 0, P(&mask), P(&old_mask), 8) == 0);
    long sfd = SC(SYS_SIGNALFD4, -1, P(&mask), 8, 0);
    CHECK(sfd >= 0);
    ev.events = EPOLLIN;
    ev.data = 4;
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, sfd, P(&ev)) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);
    CHECK(SC(SYS_KILL, SC(SYS_GETPID), 10) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 1);
    CHECK(out.events == EPOLLIN && out.data == 4);
    unsigned char siginfo[128];
    CHECK(misc_read(sfd, siginfo, sizeof(siginfo)) == (long)sizeof(siginfo));
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);
    CHECK(SC(SYS_RT_SIGPROCMASK, 2, P(&old_mask), 0, 8) == 0);
    CHECK(misc_close(sfd) == 0);

    CHECK(misc_close(ep) == 0);
}

static void test_blocking_timerfd_and_sigmask(void) {
    long ep = SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC);
    CHECK(ep >= 0);

    int sp[2];
    CHECK(SC(SYS_SOCKETPAIR, 1, 1, 0, P(sp)) == 0);
    struct epoll_event ev = {EPOLLIN, 55};
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, sp[0], P(&ev)) == 0);

    // Positive timeout and epoll_pwait2 timespec checks.
    struct epoll_event out;
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 15, 0, 8) == 0);
    struct timespec zero_ts = {0, 0};
    struct timespec short_ts = {0, 15000000};
    struct timespec bad_sec = {-1, 0};
    struct timespec bad_nsec = {0, 1000000000};
    CHECK(SC(SYS_EPOLL_PWAIT2, ep, P(&out), 1, P(&zero_ts), 0, 8) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT2, ep, P(&out), 1, P(&short_ts), 0, 8) == 0);
    CHECK_ERR(SC(SYS_EPOLL_PWAIT2, ep, P(&out), 1, P(&bad_sec), 0, 8), EINVAL);
    CHECK_ERR(SC(SYS_EPOLL_PWAIT2, ep, P(&out), 1, P(&bad_nsec), 0, 8), EINVAL);

    // Negative timeouts (-1 and -5) wait until child wakes parent.
    for (int round = 0; round < 2; ++round) {
        long child = SC(SYS_CLONE, 17, 0, 0, 0, 0);
        CHECK(child >= 0);
        if (child == 0) {
            CHECK(misc_close(ep) == 0);
            CHECK(misc_close(sp[0]) == 0);
            pause_ms(20);
            CHECK(misc_write(sp[1], "W", 1) == 1);
            CHECK(misc_close(sp[1]) == 0);
            SC(SYS_EXIT_GROUP, 0);
            for (;;) {}
        }
        long timeout = round == 0 ? -1 : -5;
        CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, timeout, 0, 8) == 1);
        CHECK(out.events == EPOLLIN && out.data == 55);
        char byte = 0;
        CHECK(misc_read(sp[0], &byte, 1) == 1 && byte == 'W');
        wait_child(child);
    }
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_DEL, sp[0], 0) == 0);
    CHECK(misc_close(sp[0]) == 0);
    CHECK(misc_close(sp[1]) == 0);

    // Timerfd wakeup.
    long tfd = SC(SYS_TIMERFD_CREATE, 1, 0);
    CHECK(tfd >= 0);
    ev.events = EPOLLIN | EPOLLET;
    ev.data = 66;
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, tfd, P(&ev)) == 0);
    struct {
        struct timespec interval;
        struct timespec value;
    } spec = {{0, 0}, {0, 20000000}};
    CHECK(SC(SYS_TIMERFD_SETTIME, tfd, 0, P(&spec), 0) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, -1, 0, 8) == 1);
    CHECK(out.events == EPOLLIN && out.data == 66);
    unsigned long ticks = 0;
    CHECK(misc_read(tfd, &ticks, 8) == 8 && ticks >= 1);
    CHECK(misc_close(tfd) == 0);

    // sigmask unblocks pending SIGUSR1 -> EINTR, and restores original mask.
    struct {
        long handler;
        unsigned long flags;
        unsigned long mask;
    } action = {P(sigusr1_handler), 0, 0};
    CHECK(SC(SYS_RT_SIGACTION, 10, P(&action), 0, 8) == 0);
    unsigned long block_usr1 = 1UL << (10 - 1);
    unsigned long old_mask = 0;
    CHECK(SC(SYS_RT_SIGPROCMASK, 0, P(&block_usr1), P(&old_mask), 8) == 0);
    sigusr1_count = 0;
    CHECK(SC(SYS_KILL, SC(SYS_GETPID), 10) == 0);
    CHECK(sigusr1_count == 0);
    unsigned long empty_mask = 0;
    CHECK_ERR(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 100, P(&empty_mask), 8), EINTR);
    CHECK(sigusr1_count == 1);
    unsigned long after_mask = 0;
    CHECK(SC(SYS_RT_SIGPROCMASK, 0, 0, P(&after_mask), 8) == 0);
    CHECK((after_mask & block_usr1) != 0);
    CHECK(SC(SYS_RT_SIGPROCMASK, 2, P(&old_mask), 0, 8) == 0);

    CHECK(misc_close(ep) == 0);
}

static void test_tcp_socket_epollet(void) {
    struct in_address addr = {2, {0, 0}, {127, 0, 0, 1}, {0}};
    long listener = SC(SYS_SOCKET, 2, 1, 0);
    CHECK(listener >= 0);
    int reuse = 1;
    CHECK(SC(SYS_SETSOCKOPT, listener, 1, 2, P(&reuse), sizeof(reuse)) == 0);
    CHECK(SC(SYS_BIND, listener, P(&addr), sizeof(addr)) == 0);
    unsigned len = sizeof(addr);
    CHECK(SC(SYS_GETSOCKNAME, listener, P(&addr), P(&len)) == 0);
    CHECK(SC(SYS_LISTEN, listener, 4) == 0);

    int sync_pipe[2];
    CHECK(SC(SYS_PIPE2, P(sync_pipe), 0) == 0);
    long child = SC(SYS_CLONE, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(misc_close(listener) == 0);
        CHECK(misc_close(sync_pipe[1]) == 0);
        long client = SC(SYS_SOCKET, 2, 1, 0);
        CHECK(client >= 0);
        CHECK(SC(SYS_CONNECT, client, P(&addr), sizeof(addr)) == 0);
        pause_ms(20);
        CHECK(misc_write(client, "PQ", 2) == 2);
        char go = 0;
        CHECK(misc_read(sync_pipe[0], &go, 1) == 1);
        pause_ms(20);
        CHECK(misc_write(client, "R", 1) == 1);
        CHECK(misc_read(sync_pipe[0], &go, 1) == 0);
        CHECK(misc_close(sync_pipe[0]) == 0);
        CHECK(misc_close(client) == 0);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }

    CHECK(misc_close(sync_pipe[0]) == 0);
    long accepted = SC(SYS_ACCEPT, listener, 0, 0);
    CHECK(accepted >= 0);
    CHECK(misc_close(listener) == 0);

    long ep = SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC);
    CHECK(ep >= 0);
    struct epoll_event ev = {EPOLLIN | EPOLLRDHUP | EPOLLET, 77};
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, accepted, P(&ev)) == 0);

    struct epoll_event out;
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, -1, 0, 8) == 1);
    CHECK((out.events & EPOLLIN) != 0 && out.data == 77);
    char ch = 0;
    CHECK(misc_read(accepted, &ch, 1) == 1 && ch == 'P');
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);
    CHECK(misc_read(accepted, &ch, 1) == 1 && ch == 'Q');
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);

    CHECK(misc_write(sync_pipe[1], "G", 1) == 1);

    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, -1, 0, 8) == 1);
    CHECK((out.events & EPOLLIN) != 0);
    CHECK(misc_read(accepted, &ch, 1) == 1 && ch == 'R');
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);

    CHECK(misc_close(sync_pipe[1]) == 0);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, -1, 0, 8) == 1);
    CHECK((out.events & EPOLLRDHUP) != 0);
    CHECK(misc_read(accepted, &ch, 1) == 0);
    wait_child(child);

    CHECK(misc_close(accepted) == 0);
    CHECK(misc_close(ep) == 0);
}

static void test_lifecycle_and_nesting(void) {
    // dup + close weak-reference lifecycle.
    long ep = SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC);
    CHECK(ep >= 0);
    int pipe_fds[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    long dup_reader = SC(SYS_DUP, pipe_fds[0]);
    CHECK(dup_reader >= 0);

    struct epoll_event ev = {EPOLLIN, 88};
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, pipe_fds[0], P(&ev)) == 0);
    CHECK(misc_close(pipe_fds[0]) == 0);

    CHECK(misc_write(pipe_fds[1], "L", 1) == 1);
    struct epoll_event out;
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 1);
    CHECK(out.events == EPOLLIN && out.data == 88);
    char ch = 0;
    CHECK(misc_read(dup_reader, &ch, 1) == 1 && ch == 'L');

    // Closing the last descriptor drops the pipe reader and removes it from epoll.
    CHECK(misc_close(dup_reader) == 0);
    struct {
        long handler;
        unsigned long flags;
        unsigned long mask;
    } ignore = {1, 0, 0};
    CHECK(SC(SYS_RT_SIGACTION, 13, P(&ignore), 0, 8) == 0);
    CHECK_ERR(SC(SYS_WRITE, pipe_fds[1], P("Z"), 1), EPIPE);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, 0, 8) == 0);
    struct {
        long handler;
        unsigned long flags;
        unsigned long mask;
    } restore_pipe = {0, 0, 0};
    CHECK(SC(SYS_RT_SIGACTION, 13, P(&restore_pipe), 0, 8) == 0);
    CHECK(misc_close(pipe_fds[1]) == 0);
    CHECK(misc_close(ep) == 0);

    // Nested epoll, ppoll on epfd, cycle detection (ELOOP), and max depth (> 5 -> EINVAL).
    long chain[7];
    for (int i = 0; i < 7; ++i) {
        chain[i] = SC(SYS_EPOLL_CREATE1, EPOLL_CLOEXEC);
        CHECK(chain[i] >= 0);
    }
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    ev.events = EPOLLIN;
    ev.data = 99;
    CHECK(SC(SYS_EPOLL_CTL, chain[0], EPOLL_CTL_ADD, pipe_fds[0], P(&ev)) == 0);
    for (int i = 1; i <= 5; ++i) {
        ev.data = (unsigned long)(100 + i);
        CHECK(SC(SYS_EPOLL_CTL, chain[i], EPOLL_CTL_ADD, chain[i - 1], P(&ev)) == 0);
    }
    CHECK_ERR(SC(SYS_EPOLL_CTL, chain[6], EPOLL_CTL_ADD, chain[5], P(&ev)), EINVAL);
    CHECK_ERR(SC(SYS_EPOLL_CTL, chain[0], EPOLL_CTL_ADD, chain[5], P(&ev)), ELOOP);

    struct pollfd pfd = {(int)chain[5], 1, 0};
    struct timespec zero = {0, 0};
    CHECK(SC(SYS_PPOLL, P(&pfd), 1, P(&zero), 0, 8) == 0);
    CHECK(misc_write(pipe_fds[1], "N", 1) == 1);
    CHECK(SC(SYS_PPOLL, P(&pfd), 1, P(&zero), 0, 8) == 1 && (pfd.revents & 1) != 0);
    CHECK(SC(SYS_EPOLL_PWAIT, chain[5], P(&out), 1, 0, 0, 8) == 1);
    CHECK(out.events == EPOLLIN && out.data == 105);
    CHECK(misc_read(pipe_fds[0], &ch, 1) == 1 && ch == 'N');
    CHECK(SC(SYS_EPOLL_PWAIT, chain[5], P(&out), 1, 0, 0, 8) == 0);

    CHECK(misc_close(pipe_fds[0]) == 0);
    CHECK(misc_close(pipe_fds[1]) == 0);
    for (int i = 0; i < 7; ++i) {
        CHECK(misc_close(chain[i]) == 0);
    }
}

int epoll_main(void) {
    test_create_and_fd_ops();
    test_ctl_validation();
    test_level_triggered_and_round_robin();
    test_edge_triggered_and_sources();
    test_blocking_timerfd_and_sigmask();
    test_tcp_socket_epollet();
    test_lifecycle_and_nesting();
    return 42;
}
