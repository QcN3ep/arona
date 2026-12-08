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
    CHECK_ERR(SC(SYS_LSEEK, ep, 0, 5), EINVAL);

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
    CHECK(SC(SYS_LSEEK, sfd, 8, 1) == 0);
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

static void test_realtime_timerfd(void) {
    struct {
        struct timespec interval;
        struct timespec value;
    } spec = {{0, 0}, {0, 1}};
    long fd = SC(SYS_TIMERFD_CREATE, 0, O_NONBLOCK);
    CHECK(fd >= 0);
    // An absolute deadline preceding boot expires immediately.
    CHECK(SC(SYS_TIMERFD_SETTIME, fd, 1, P(&spec), 0) == 0);
    unsigned long ticks;
    CHECK(misc_read(fd, &ticks, sizeof(ticks)) == sizeof(ticks) && ticks == 1);
    CHECK_ERR(misc_read(fd, &ticks, sizeof(ticks)), EAGAIN);

    CHECK(SC(SYS_CLOCK_GETTIME, 0, P(&spec.value)) == 0);
    spec.value.seconds += 120;
    CHECK(SC(SYS_TIMERFD_SETTIME, fd, 3, P(&spec), 0) == 0);
    long rtc = misc_open("/dev/rtc0", O_RDWR, 0);
    CHECK(rtc >= 0);
    int calendar[9];
    CHECK(SC(SYS_IOCTL, rtc, 0x80247009, P(calendar)) == 0);
    int seconds = calendar[0];
    calendar[0] = (seconds + 10) % 60;
    CHECK(SC(SYS_IOCTL, rtc, 0x4024700a, P(calendar)) == 0);
    struct pollfd pollfd = {(int)fd, 1, 0};
    struct timespec immediate = {0, 0};
    CHECK(SC(SYS_PPOLL, P(&pollfd), 1, P(&immediate), 0, 8) == 1);
    CHECK_ERR(misc_read(fd, &ticks, sizeof(ticks)), 125);
    CHECK_ERR(misc_read(fd, &ticks, sizeof(ticks)), EAGAIN);
    CHECK(misc_close(fd) == 0);
    calendar[0] = seconds;
    CHECK(SC(SYS_IOCTL, rtc, 0x4024700a, P(calendar)) == 0);
    CHECK(misc_close(rtc) == 0);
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
    CHECK(SC(SYS_LSEEK, tfd, 8, 2) == 0);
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
    // Ready results and an empty epoll probe preserve a signal blocked by the caller.
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 0, P(&empty_mask), 8) == 0);
    CHECK(sigusr1_count == 0);
    int pipe_fds[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    CHECK(misc_write(pipe_fds[1], "R", 1) == 1);
    struct pollfd ready = {pipe_fds[0], EPOLLIN, 0};
    CHECK(SC(SYS_PPOLL, P(&ready), 1, P(&zero_ts), P(&empty_mask), 8) == 1);
    CHECK(ready.revents == EPOLLIN && sigusr1_count == 0);

    enum { pselect6 = 72 };
    unsigned long read_fds[16] = {0};
    CHECK(pipe_fds[0] < 1024);
    read_fds[pipe_fds[0] / 64] = 1UL << (pipe_fds[0] % 64);
    unsigned long select_mask[2] = {P(&empty_mask), 8};
    CHECK(SC(pselect6, pipe_fds[0] + 1, P(read_fds), 0, 0, P(&zero_ts), P(select_mask)) == 1);
    CHECK(sigusr1_count == 0);

    ev.events = EPOLLIN;
    CHECK(SC(SYS_EPOLL_CTL, ep, EPOLL_CTL_ADD, pipe_fds[0], P(&ev)) == 0);
    CHECK(ep < 1024);
    read_fds[pipe_fds[0] / 64] = 0;
    read_fds[ep / 64] = 1UL << (ep % 64);
    CHECK(SC(pselect6, ep + 1, P(read_fds), 0, 0, P(&zero_ts), P(select_mask)) == 1);
    CHECK(SC(SYS_EPOLL_PWAIT, ep, P(&out), 1, 100, P(&empty_mask), 8) == 1);
    CHECK(sigusr1_count == 0);
    CHECK(misc_close(pipe_fds[0]) == 0 && misc_close(pipe_fds[1]) == 0);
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

static void test_sticky_timeouts(void) {
    enum { pselect6 = 72, personality = 92, sticky_timeouts = 0x04000000 };
    struct timespec timeout = {0, 1000000};

    CHECK(SC(personality, 0xffffffffU) == 0);
    CHECK(SC(pselect6, 0, 0, 0, 0, P(&timeout), 0) == 0);
    CHECK(timeout.seconds == 0 && timeout.nanoseconds == 0);

    CHECK(SC(personality, sticky_timeouts) == 0);
    CHECK(SC(personality, 0xffffffffU) == sticky_timeouts);
    timeout.nanoseconds = 1000000;
    CHECK(SC(pselect6, 0, 0, 0, 0, P(&timeout), 0) == 0);
    CHECK(timeout.seconds == 0 && timeout.nanoseconds == 1000000);
    CHECK(SC(SYS_PPOLL, 0, 0, P(&timeout), 0, 8) == 0);
    CHECK(timeout.seconds == 0 && timeout.nanoseconds == 1000000);

    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(personality, 0xffffffffU) == sticky_timeouts);
        CHECK(SC(personality, 0) == sticky_timeouts);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = 0;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(personality, 0) == sticky_timeouts);

    CHECK(SC(SYS_PPOLL, 0, 0, P(&timeout), 0, 8) == 0);
    CHECK(timeout.seconds == 0 && timeout.nanoseconds == 0);
}

static int fdinfo_contains(const char *bytes, long length, const char *value) {
    for (long start = 0; start < length; ++start) {
        long index = 0;
        while (value[index] && start + index < length && bytes[start + index] == value[index]) {
            ++index;
        }
        if (!value[index]) {
            return 1;
        }
    }
    return 0;
}

static void check_inotify_fdinfo(const char *path, const char *flags, const char *mark) {
    long fd = SC(SYS_OPENAT, AT_FDCWD, P(path), O_RDONLY, 0);
    CHECK(fd >= 0);
    char bytes[512];
    long size = misc_read(fd, bytes, sizeof(bytes));
    CHECK(size > 0);
    CHECK(fdinfo_contains(bytes, size, "pos:\t0\n"));
    CHECK(fdinfo_contains(bytes, size, flags));
    CHECK(fdinfo_contains(bytes, size, "mnt_id:\t"));
    CHECK(fdinfo_contains(bytes, size, "ino:\t"));
    if (mark) {
        CHECK(fdinfo_contains(bytes, size, "inotify wd:1 ino:"));
        CHECK(fdinfo_contains(bytes, size, " sdev:"));
        CHECK(fdinfo_contains(bytes, size, mark));
    } else {
        CHECK(!fdinfo_contains(bytes, size, "inotify wd:"));
    }
    CHECK(misc_close(fd) == 0);
}

static void test_inotify_fdinfo(void) {
    enum { init1 = 26, add_watch = 27, rm_watch = 28, readlinkat = 78 };
    const char *primary = "/proc/self/fdinfo/109";
    const char *duplicate = "/proc/self/fdinfo/110";
    const char name[] = "anon_inode:inotify";
    const char *initial = " mask:80000002 ignored_mask:0\n";
    const char *updated = " mask:4000004 ignored_mask:0\n";

    long notify = SC(init1, O_NONBLOCK);
    CHECK(notify >= 0 && notify != 109 && notify != 110);
    CHECK(SC(SYS_DUP3, notify, 109, O_CLOEXEC) == 109);
    CHECK(SC(SYS_DUP3, notify, 110, 0) == 110);
    CHECK(misc_close(notify) == 0);
    long wd = SC(add_watch, 109, P("/tmp"), 0x80000002);
    CHECK(wd == 1);
    char target[32];
    long size = SC(readlinkat, AT_FDCWD, P("/proc/self/fd/109"), P(target), sizeof(target));
    CHECK(size == (long)sizeof(name) - 1);
    CHECK(fdinfo_contains(target, size, name));
    check_inotify_fdinfo(primary, "flags:\t2004000\n", initial);
    CHECK(SC(SYS_FCNTL, 110, F_SETFL, 0) == 0);
    check_inotify_fdinfo(primary, "flags:\t2000000\n", initial);
    check_inotify_fdinfo(duplicate, "flags:\t0000000\n", initial);

    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        check_inotify_fdinfo(primary, "flags:\t2000000\n", initial);
        CHECK(SC(add_watch, 110, P("/tmp"), 0x04000004) == wd);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    wait_child(child);
    CHECK(misc_close(109) == 0);
    CHECK_ERR(SC(SYS_OPENAT, AT_FDCWD, P(primary), O_RDONLY, 0), ENOENT);
    check_inotify_fdinfo(duplicate, "flags:\t0000000\n", updated);
    CHECK(SC(rm_watch, 110, wd) == 0);
    check_inotify_fdinfo(duplicate, "flags:\t0000000\n", 0);
    CHECK(misc_close(110) == 0);
}

static void test_inotify_directory(void) {
    enum { init1 = 26, add_watch = 27, rm_watch = 28 };
    enum { create = 0x100, delete = 0x200, ignored = 0x8000, isdir = 0x40000000 };
    const char *directory = "/tmp/misc-notifications";
    const char *entry = "/tmp/misc-notifications/child";
    CHECK(SC(init1, 1) == -EINVAL);
    long notify = SC(init1, O_NONBLOCK | O_CLOEXEC);
    CHECK(notify >= 0);
    CHECK(SC(SYS_FCNTL, notify, 1) == 1);
    CHECK((SC(SYS_FCNTL, notify, 3) & O_NONBLOCK) != 0);
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(directory), 0700) == 0);
    long watch = SC(add_watch, notify, P(directory), create | delete);
    CHECK(watch > 0);
    long queue = SC(SYS_EPOLL_CREATE1, 0);
    CHECK(queue >= 0);
    struct epoll_event interest = {EPOLLIN, 51};
    CHECK(SC(SYS_EPOLL_CTL, queue, 1, notify, P(&interest)) == 0);
    struct {
        int watch;
        unsigned mask, cookie, length;
        char name[16];
    } event;
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);

    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(entry), 0700) == 0);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    struct epoll_event ready;
    CHECK(SC(SYS_EPOLL_PWAIT, queue, P(&ready), 1, 1000, 0, 8) == 1);
    CHECK(ready.events == EPOLLIN && ready.data == 51);
    CHECK(misc_read(notify, &event, 16) == -EINVAL);
    CHECK(misc_read(notify, &event, sizeof(event)) == sizeof(event));
    CHECK(event.watch == watch && event.mask == (create | isdir) && event.cookie == 0);
    CHECK(event.length == 16 && event.name[0] == 'c' && event.name[4] == 'd' && event.name[5] == 0);
    int status = 0;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);

    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(entry), 0x200) == 0);
    CHECK(misc_read(notify, &event, sizeof(event)) == sizeof(event));
    CHECK(event.watch == watch && event.mask == (delete | isdir));
    CHECK(SC(rm_watch, notify, watch) == 0);
    CHECK(misc_read(notify, &event, sizeof(event)) == 16);
    CHECK(event.watch == watch && event.mask == ignored && event.length == 0);
    CHECK(SC(rm_watch, notify, watch) == -EINVAL);
    CHECK(misc_close(queue) == 0 && misc_close(notify) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(directory), 0x200) == 0);
}

struct watch_event {
    int watch;
    unsigned mask, cookie, length;
    char name[16];
};

static unsigned expect_watch_event(long fd, long wd, unsigned mask, const char *name) {
    struct watch_event event;
    CHECK(misc_read(fd, &event, name ? sizeof(event) : 16) == (name ? sizeof(event) : 16));
    CHECK(event.watch == wd && event.mask == mask && event.length == (name ? 16 : 0));
    if (name) {
        for (unsigned i = 0; i < sizeof(event.name); ++i) {
            CHECK(event.name[i] == name[i]);
            if (name[i] == 0)
                break;
        }
    }
    return event.cookie;
}

static void test_inotify_rename(void) {
    enum { init1 = 26, add_watch = 27, rename_at = 38 };
    enum {
        attrib = 4, moved_from = 0x40, moved_to = 0x80, create = 0x100,
        delete_self = 0x400, move_self = 0x800, ignored = 0x8000,
    };
    const char *from_path = "/tmp/misc-watch-from";
    const char *to_path = "/tmp/misc-watch-to";
    const char *from_entry = "/tmp/misc-watch-from/old";
    const char *to_entry = "/tmp/misc-watch-to/new";
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(from_path), 0700) == 0);
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(to_path), 0700) == 0);
    long from_dir = SC(SYS_OPENAT, AT_FDCWD, P(from_path), O_RDONLY, 0);
    long to_dir = SC(SYS_OPENAT, AT_FDCWD, P(to_path), O_RDONLY, 0);
    CHECK(from_dir >= 0 && to_dir >= 0);
    long notify = SC(init1, O_NONBLOCK);
    CHECK(notify >= 0);
    long from = SC(add_watch, notify, P(from_path), create | moved_from);
    long to = SC(add_watch, notify, P(to_path), create | moved_to);
    CHECK(from > 0 && to > 0 && from != to);

    long file = SC(SYS_OPENAT, from_dir, P("old"), O_CREAT | O_WRONLY, 0600);
    CHECK(file >= 0 && misc_close(file) == 0);
    CHECK(expect_watch_event(notify, from, create, "old") == 0);
    file = SC(SYS_OPENAT, from_dir, P("old"), O_CREAT | O_WRONLY, 0600);
    CHECK(file >= 0 && misc_close(file) == 0);
    CHECK(SC(SYS_OPENAT, from_dir, P("old"), O_CREAT | O_EXCL | O_WRONLY, 0600) == -EEXIST);
    CHECK(SC(rename_at, from_dir, P("missing"), to_dir, P("new")) == -ENOENT);
    CHECK(SC(rename_at, from_dir, P("old"), from_dir, P("old")) == 0);
    struct watch_event event;
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);

    file = SC(SYS_OPENAT, to_dir, P("new"), O_CREAT | O_WRONLY, 0600);
    CHECK(file >= 0);
    CHECK(expect_watch_event(notify, to, create, "new") == 0);
    long moved = SC(add_watch, notify, P(from_entry), move_self);
    long replaced = SC(add_watch, notify, P(to_entry), attrib | delete_self);
    CHECK(moved > 0 && replaced > 0 && moved != replaced);

    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(rename_at, from_dir, P("old"), to_dir, P("new")) == 0);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = 0;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    unsigned cookie = expect_watch_event(notify, from, moved_from, "old");
    CHECK(cookie != 0 && expect_watch_event(notify, to, moved_to, "new") == cookie);
    CHECK(expect_watch_event(notify, replaced, attrib, 0) == 0);
    CHECK(expect_watch_event(notify, moved, move_self, 0) == 0);
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(misc_close(file) == 0);
    CHECK(expect_watch_event(notify, replaced, delete_self, 0) == 0);
    CHECK(expect_watch_event(notify, replaced, ignored, 0) == 0);
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(SC(add_watch, notify, P(to_entry), move_self) == moved);
    CHECK(SC(SYS_OPENAT, from_dir, P("old"), O_RDONLY, 0) == -ENOENT);
    CHECK(SC(SYS_SYMLINKAT, P("../misc-watch-to/via-link"), from_dir, P("symlink")) == 0);
    long through_link = SC(SYS_OPENAT, from_dir, P("symlink"), O_CREAT | O_WRONLY, 0600);
    CHECK(through_link >= 0 && misc_close(through_link) == 0);
    CHECK(expect_watch_event(notify, to, create, "via-link") == 0);
    CHECK(SC(SYS_UNLINKAT, from_dir, P("symlink"), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, to_dir, P("via-link"), 0) == 0);
    CHECK(misc_close(notify) == 0);
    CHECK(SC(SYS_UNLINKAT, to_dir, P("new"), 0) == 0);
    CHECK(misc_close(from_dir) == 0 && misc_close(to_dir) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(from_path), 0x200) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(to_path), 0x200) == 0);
}

static void test_inotify_attributes(void) {
    enum { init1 = 26, add_watch = 27, link_at = 37, attrib = 4, isdir = 0x40000000 };
    const char *directory = "/tmp/misc-watch-attr";
    const char *path = "/tmp/misc-watch-attr/file";
    const char *alias = "/tmp/misc-watch-attr/alias";
    const char *symlink = "/tmp/misc-watch-attr/link";
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(directory), 0700) == 0);
    long file = SC(SYS_OPENAT, AT_FDCWD, P(path), O_CREAT | O_WRONLY, 0600);
    CHECK(file >= 0);
    CHECK(SC(link_at, AT_FDCWD, P(path), AT_FDCWD, P(alias), 0) == 0);
    CHECK(SC(SYS_SYMLINKAT, P("alias"), AT_FDCWD, P(symlink)) == 0);
    long notify = SC(init1, O_NONBLOCK);
    CHECK(notify >= 0);
    long parent = SC(add_watch, notify, P(directory), attrib);
    long inode = SC(add_watch, notify, P(path), attrib);
    CHECK(parent > 0 && inode > 0 && parent != inode);
    CHECK(SC(add_watch, notify, P(alias), attrib) == inode);
    CHECK(SC(SYS_FCHMODAT, AT_FDCWD, P(symlink), 0640) == 0);
    CHECK(expect_watch_event(notify, parent, attrib, "alias") == 0);
    CHECK(expect_watch_event(notify, inode, attrib, 0) == 0);
    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(path), 1000, 1001, 0) == 0);
    CHECK(expect_watch_event(notify, parent, attrib, "file") == 0);
    CHECK(expect_watch_event(notify, inode, attrib, 0) == 0);
    CHECK(SC(SYS_FCHMOD, file, 0600) == 0);
    CHECK(expect_watch_event(notify, parent, attrib, "file") == 0);
    CHECK(expect_watch_event(notify, inode, attrib, 0) == 0);
    CHECK(SC(SYS_FCHOWN, file, -1, -1) == 0);
    CHECK(SC(SYS_FCHMOD, -1, 0600) == -EBADF);
    struct watch_event event;
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(SC(SYS_FCHMODAT, AT_FDCWD, P(directory), 0750) == 0);
    CHECK(expect_watch_event(notify, parent, attrib | isdir, 0) == 0);
    CHECK(misc_close(notify) == 0 && misc_close(file) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(symlink), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(alias), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(directory), 0x200) == 0);
}

static void test_inotify_open_close(void) {
    enum { init1 = 26, add_watch = 27, rm_watch = 28 };
    enum { close_write = 8, close_read = 16, opened = 32, ignored = 0x8000, isdir = 0x40000000 };
    const char *directory = "/tmp/misc-watch-open";
    const char *path = "/tmp/misc-watch-open/file";
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(directory), 0700) == 0);
    long file = SC(SYS_OPENAT, AT_FDCWD, P(path), O_CREAT | O_RDWR, 0600);
    CHECK(file >= 0 && misc_close(file) == 0);
    long notify = SC(init1, O_NONBLOCK);
    CHECK(notify >= 0);
    long dir_watch = SC(add_watch, notify, P(directory), opened | close_read);
    long file_watch = SC(add_watch, notify, P(path), opened | close_read | close_write);
    CHECK(dir_watch > 0 && file_watch > 0 && dir_watch != file_watch);

    long dir = SC(SYS_OPENAT, AT_FDCWD, P(directory), O_RDONLY, 0);
    CHECK(dir >= 0 && expect_watch_event(notify, dir_watch, opened | isdir, 0) == 0);
    CHECK(misc_close(dir) == 0 && expect_watch_event(notify, dir_watch, close_read | isdir, 0) == 0);
    CHECK(SC(rm_watch, notify, dir_watch) == 0);
    CHECK(expect_watch_event(notify, dir_watch, ignored, 0) == 0);
    long reference = SC(SYS_OPENAT, AT_FDCWD, P(path), 0x200000, 0);
    CHECK(reference >= 0 && misc_close(reference) == 0);
    CHECK(SC(SYS_OPENAT, AT_FDCWD, P(path), O_CREAT | O_EXCL | O_WRONLY, 0600) == -EEXIST);
    struct watch_event event;
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);

    file = SC(SYS_OPENAT, AT_FDCWD, P(path), O_RDONLY, 0);
    CHECK(file >= 0 && expect_watch_event(notify, file_watch, opened, 0) == 0);
    CHECK(misc_close(file) == 0 && expect_watch_event(notify, file_watch, close_read, 0) == 0);
    file = SC(SYS_OPENAT, AT_FDCWD, P(path), O_RDWR, 0);
    CHECK(file >= 0 && expect_watch_event(notify, file_watch, opened, 0) == 0);
    long duplicate = SC(SYS_DUP, file);
    CHECK(duplicate >= 0 && misc_close(file) == 0);
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(misc_close(duplicate) == 0 && expect_watch_event(notify, file_watch, close_write, 0) == 0);
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);

    CHECK(misc_close(notify) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(directory), 0x200) == 0);
}

static void test_inotify_named_close(void) {
    enum { init1 = 26, add_watch = 27, link_at = 37, rename_at = 38 };
    enum { close_read = 16, opened = 32, excl_unlink = 0x04000000 };
    const char *from = "/tmp/misc-watch-open-from";
    const char *to = "/tmp/misc-watch-open-to";
    const char *source = "/tmp/misc-watch-open-from/source";
    const char *alias = "/tmp/misc-watch-open-from/alias";
    const char *target = "/tmp/misc-watch-open-to/target";
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(from), 0700) == 0);
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(to), 0700) == 0);
    long file = SC(SYS_OPENAT, AT_FDCWD, P(source), O_CREAT | O_RDWR, 0600);
    CHECK(file >= 0 && misc_close(file) == 0);
    CHECK(SC(link_at, AT_FDCWD, P(source), AT_FDCWD, P(alias), 0) == 0);

    long notify = SC(init1, O_NONBLOCK);
    long exclude = SC(init1, O_NONBLOCK);
    CHECK(notify >= 0 && exclude >= 0);
    long from_watch = SC(add_watch, notify, P(from), opened | close_read);
    long to_watch = SC(add_watch, notify, P(to), opened | close_read);
    CHECK(from_watch > 0 && to_watch > 0);
    long excluded = SC(add_watch, exclude, P(to), close_read | excl_unlink);
    CHECK(excluded > 0);

    file = SC(SYS_OPENAT, AT_FDCWD, P(source), O_RDONLY, 0);
    long hardlink = SC(SYS_OPENAT, AT_FDCWD, P(alias), O_RDONLY, 0);
    CHECK(file >= 0 && hardlink >= 0);
    CHECK(expect_watch_event(notify, from_watch, opened, "source") == 0);
    CHECK(expect_watch_event(notify, from_watch, opened, "alias") == 0);
    CHECK(SC(rename_at, AT_FDCWD, P(source), AT_FDCWD, P(target)) == 0);
    CHECK(misc_close(hardlink) == 0);
    CHECK(expect_watch_event(notify, from_watch, close_read, "alias") == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(target), 0) == 0);
    CHECK(misc_close(file) == 0);
    CHECK(expect_watch_event(notify, to_watch, close_read, "target") == 0);
    struct watch_event event;
    CHECK(misc_read(exclude, &event, sizeof(event)) == -EAGAIN);
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(misc_close(exclude) == 0 && misc_close(notify) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(alias), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(from), 0x200) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(to), 0x200) == 0);
}

static void test_inotify_file_io(void) {
    enum { init1 = 26, add_watch = 27, access = 1, modify = 2, isdir = 0x40000000 };
    const char *directory = "/tmp/misc-watch-io";
    const char *path = "/tmp/misc-watch-io/file";
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(directory), 0700) == 0);
    long file = SC(SYS_OPENAT, AT_FDCWD, P(path), O_CREAT | O_RDWR, 0600);
    long dir = SC(SYS_OPENAT, AT_FDCWD, P(directory), O_RDONLY, 0);
    long notify = SC(init1, O_NONBLOCK);
    CHECK(file >= 0 && dir >= 0 && notify >= 0);
    long parent = SC(add_watch, notify, P(directory), access | modify);
    long inode = SC(add_watch, notify, P(path), access | modify);
    CHECK(parent > 0 && inode > 0 && inode != parent);
    long copy = SC(SYS_DUP, file);
    CHECK(copy >= 0 && misc_close(file) == 0);
    struct watch_event event;
    char data[512];
    CHECK(SC(SYS_READ, copy, P(data), sizeof(data)) == 0);
    CHECK(SC(SYS_WRITE, copy, P(data), 0) == 0);
    CHECK(SC(SYS_WRITE, copy, 0, 1) == -EFAULT);
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(SC(SYS_WRITE, copy, P("xy"), 2) == 2);
    CHECK(expect_watch_event(notify, parent, modify, "file") == 0);
    CHECK(expect_watch_event(notify, inode, modify, 0) == 0);
    CHECK(SC(SYS_PREAD64, copy, P(data), sizeof(data), 0) == 2);
    CHECK(data[0] == 'x' && data[1] == 'y');
    CHECK(expect_watch_event(notify, parent, access, "file") == 0);
    CHECK(expect_watch_event(notify, inode, access, 0) == 0);
    CHECK(SC(SYS_GETDENTS64, dir, P(data), sizeof(data)) > 0);
    CHECK(expect_watch_event(notify, parent, access | isdir, 0) == 0);
    CHECK(SC(SYS_GETDENTS64, dir, P(data), sizeof(data)) == 0);
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(misc_close(copy) == 0 && misc_close(dir) == 0 && misc_close(notify) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(directory), 0x200) == 0);
}

static void test_inotify_last_link(void) {
    enum { init1 = 26, add_watch = 27, link_at = 37 };
    enum { attrib = 4, close_write = 8, delete = 0x200, delete_self = 0x400, ignored = 0x8000 };
    const char *directory = "/tmp/misc-watch-unlink";
    const char *path = "/tmp/misc-watch-unlink/file";
    const char *alias = "/tmp/misc-watch-unlink/alias";
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(directory), 0700) == 0);
    long file = SC(SYS_OPENAT, AT_FDCWD, P(path), O_CREAT | O_RDWR, 0600);
    CHECK(file >= 0);
    CHECK(SC(link_at, AT_FDCWD, P(path), AT_FDCWD, P(alias), 0) == 0);
    long notify = SC(init1, O_NONBLOCK);
    CHECK(notify >= 0);
    long parent = SC(add_watch, notify, P(directory), delete | close_write);
    long inode = SC(add_watch, notify, P(path), attrib | close_write | delete_self);
    CHECK(parent > 0 && inode > 0 && parent != inode);
    long duplicate = SC(SYS_DUP, file);
    CHECK(duplicate >= 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0x200) == -ENOTDIR);
    struct watch_event event;
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);
    CHECK(expect_watch_event(notify, inode, attrib, 0) == 0);
    CHECK(expect_watch_event(notify, parent, delete, "file") == 0);
    CHECK(SC(add_watch, notify, P(alias), attrib | close_write | delete_self) == inode);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(alias), 0) == 0);
    CHECK(expect_watch_event(notify, inode, attrib, 0) == 0);
    CHECK(expect_watch_event(notify, parent, delete, "alias") == 0);
    CHECK(misc_close(file) == 0);
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(misc_close(duplicate) == 0);
    CHECK(expect_watch_event(notify, parent, close_write, "file") == 0);
    CHECK(expect_watch_event(notify, inode, close_write, 0) == 0);
    CHECK(expect_watch_event(notify, inode, delete_self, 0) == 0);
    CHECK(expect_watch_event(notify, inode, ignored, 0) == 0);
    CHECK(misc_read(notify, &event, sizeof(event)) == -EAGAIN);
    CHECK(misc_close(notify) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(directory), 0x200) == 0);
}

int epoll_main(void) {
    test_inotify_fdinfo();
    test_inotify_directory();
    test_inotify_rename();
    test_inotify_attributes();
    test_inotify_open_close();
    test_inotify_named_close();
    test_inotify_file_io();
    test_inotify_last_link();
    test_sticky_timeouts();
    test_create_and_fd_ops();
    test_ctl_validation();
    test_level_triggered_and_round_robin();
    test_edge_triggered_and_sources();
    test_blocking_timerfd_and_sigmask();
    test_realtime_timerfd();
    test_tcp_socket_epollet();
    test_lifecycle_and_nesting();
    return 42;
}
