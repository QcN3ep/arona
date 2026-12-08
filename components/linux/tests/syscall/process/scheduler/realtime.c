// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

extern long test_syscall(long number, const long arguments[6]);
#define P(value) ((long)(value))
#define SC(number, ...) test_syscall(number, (long[6]){__VA_ARGS__})
#define CHECK(condition) do { if (!(condition)) fail(__LINE__); } while (0)

static void fail(unsigned line) {
    char text[] = "Scheduling assertion 0000\n";
    for (int i = 24; i >= 21; --i) { text[i] = '0' + line % 10; line /= 10; }
    SC(64, 1, P(text), sizeof(text) - 1);
    SC(94, 1);
    for (;;) {}
}

static void foreign_scheduling(void) {
    const int ipc_read = 63;
    const int ipc_write = 64;
    int ready[2], resume[2];
    CHECK(SC(59, P(ready), 0) == 0);
    CHECK(SC(59, P(resume), 0) == 0);

    long parent = SC(172, 0);
    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    char token = 'x';
    int priority = 0;
    if (child == 0) {
        const unsigned long limit[2] = {21, 21};
        CHECK(SC(261, 0, 13, P(limit), 0) == 0);
        CHECK(SC(154, 0, 0) == 0);
        CHECK(SC(146, 20001) == 0);
        CHECK(SC(ipc_write, ready[1], P(&token), 1) == 1);
        CHECK(SC(ipc_read, resume[0], P(&token), 1) == 1);
        CHECK(SC(120, 0) == 3);
        CHECK(SC(141, 0, 0) == 17);
        CHECK(SC(140, 0, parent, 5) == -1);
        CHECK(SC(119, parent, 0, P(&priority)) == -1);
        CHECK(SC(140, 1, 0, -2) == -13);
        CHECK(SC(141, 0, 0) == 17);
        CHECK(SC(140, 2, 0, -1) == 0);
        CHECK(SC(141, 0, 0) == 21);
        SC(94, 42);
        for (;;) {}
    }

    CHECK(SC(ipc_read, ready[0], P(&token), 1) == 1);
    CHECK(SC(140, 0, child, 7) == 0);
    CHECK(SC(141, 0, child) == 13 && SC(141, 0, 0) == 20);
    CHECK(SC(140, 1, child, 5) == 0);
    CHECK(SC(141, 1, child) == 15);
    CHECK(SC(140, 2, 20001, 3) == 0);
    CHECK(SC(141, 2, 20001) == 17 && SC(141, 0, child) == 17);
    CHECK(SC(119, child, 3, P(&priority)) == 0 && SC(120, child) == 3);
    CHECK(SC(121, child, P(&priority)) == 0 && priority == 0);
    const unsigned long cpu_mask = 1;
    CHECK(SC(122, child, sizeof(cpu_mask), P(&cpu_mask)) == 0);
    CHECK(SC(ipc_write, resume[1], P(&token), 1) == 1);
    int status = 0;
    CHECK(SC(260, child, P(&status), 0, 0) == child && status == 42 * 256);
    CHECK(SC(141, 2, 20001) == -3);
    CHECK(SC(120, child) == -3);
    for (unsigned index = 0; index < 2; ++index) {
        CHECK(SC(57, ready[index]) == 0);
        CHECK(SC(57, resume[index]) == 0);
    }
}

struct perf_attributes {
    unsigned type, size;
    unsigned long config, sample_period, sample_type, read_format, flags;
    unsigned long wakeup, extended;
};

static unsigned long perf_value(long fd) {
    unsigned long value;
    CHECK(SC(63, fd, P(&value), sizeof(value)) == sizeof(value));
    return value;
}

static void spin_for_cpu(void) {
    volatile unsigned long sum = 0;
    for (unsigned long i = 0; i < 200000; ++i)
        sum += i;
}

static void software_perf_clock(void) {
    const long perf_open = 241, enable = 0x2400, disable = 0x2401, reset = 0x2403;
    const unsigned long cloexec = 8, disabled = 1, exclude_kernel = 1 << 5;
    struct perf_attributes attr = { .type = 1, .size = sizeof(attr), .flags = disabled };
    for (unsigned long clock = 0; clock < 2; ++clock) {
        attr.config = clock;
        long tid = clock ? SC(178, 0) : 0;
        long fd = SC(perf_open, P(&attr), tid, -1, -1, cloexec);
        CHECK(fd >= 0 && SC(25, fd, 1) == 1 && perf_value(fd) == 0);
        unsigned long count;
        CHECK(SC(63, fd, P(&count), 4) == -28);
        CHECK(SC(67, fd, P(&count), sizeof(count), 0) == -29);
        long duplicate = SC(23, fd);
        CHECK(duplicate >= 0 && SC(25, duplicate, 1) == 0);
        CHECK(SC(29, duplicate, enable, 0) == 0);
        spin_for_cpu();
        CHECK(SC(29, fd, disable, 0) == 0);
        count = perf_value(fd);
        CHECK(count > 0 && perf_value(duplicate) == count);
        spin_for_cpu();
        CHECK(perf_value(duplicate) == count);
        CHECK(SC(29, fd, enable, 0) == 0);
        spin_for_cpu();
        CHECK(SC(29, fd, disable, 0) == 0 && perf_value(duplicate) > count);
        CHECK(SC(57, fd) == 0);
        long parent = SC(172, 0);
        long child = SC(220, 17, 0, 0, 0, 0);
        CHECK(child >= 0);
        if (child == 0) {
            CHECK(SC(perf_open, P(&attr), parent, -1, -1, 0) == -13);
            CHECK(SC(146, 1000) == 0);
            CHECK(SC(perf_open, P(&attr), 0, -1, -1, 0) == -13);
            CHECK(perf_value(duplicate) > count && SC(29, duplicate, reset, 0) == 0);
            SC(94, 0);
            for (;;) {}
        }
        int status = 1;
        CHECK(SC(260, child, P(&status), 0, 0) == child && status == 0);
        CHECK(perf_value(duplicate) == 0 && SC(57, duplicate) == 0);
    }
    attr.flags = exclude_kernel;
    CHECK(SC(perf_open, P(&attr), 0, -1, -1, 0) == -95);
    attr.flags = disabled;
    attr.sample_period = 100;
    CHECK(SC(perf_open, P(&attr), 0, -1, -1, 0) == -95);
}

void realtime_scheduler(int inherited) {
    int priority = 0;
    if (inherited) {
        CHECK(SC(120, 0) == 1);
        CHECK(SC(121, 0, P(&priority)) == 0 && priority == 99);
        SC(94, 42);
        for (;;) {}
    }
    foreign_scheduling();
    software_perf_clock();
    for (int policy = 1; policy <= 2; ++policy) {
        CHECK(SC(125, policy) == 99 && SC(126, policy) == 1);
        priority = 99;
        CHECK(SC(119, 0, policy, P(&priority)) == 0);
        CHECK(SC(120, 0) == policy);
        priority = 0;
        CHECK(SC(121, 0, P(&priority)) == 0 && priority == 99);
        priority = 100;
        CHECK(SC(118, 0, P(&priority)) == -22);
        CHECK(SC(121, 0, P(&priority)) == 0 && priority == 99);
        long interval[2] = {-1, -1};
        CHECK(SC(127, 0, P(interval)) == 0 && interval[0] == 0 && interval[1] == (policy == 2 ? 10000000 : 0));
        long child = SC(220, 17, 0, 0, 0, 0);
        CHECK(child >= 0);
        if (!child) {
            CHECK(SC(120, 0) == policy);
            CHECK(SC(121, 0, P(&priority)) == 0 && priority == 99);
            if (policy == 1) {
                const char *argv[] = {"/bin/linux-test", "Wrt-inherit", 0};
                const char *env[] = {"ARONA_TEST=yes", 0};
                SC(221, P(argv[0]), P(argv), P(env));
                fail(__LINE__);
            }
            priority = 0;
            CHECK(SC(119, 0, 0, P(&priority)) == 0);
            CHECK(SC(146, 1000) == 0);
            priority = 1;
            CHECK(SC(119, 0, 1, P(&priority)) == -1);
            CHECK(SC(120, 0) == 0);
            SC(94, 42);
            for (;;) {}
        }
        int status = 0;
        CHECK(SC(260, child, P(&status), 0, 0) == child && status == 42 * 256);
        priority = 0;
        CHECK(SC(119, 0, 0, P(&priority)) == 0);
    }
}
