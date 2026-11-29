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

void realtime_scheduler(int inherited) {
    int priority = 0;
    if (inherited) {
        CHECK(SC(120, 0) == 1);
        CHECK(SC(121, 0, P(&priority)) == 0 && priority == 99);
        SC(94, 42);
        for (;;) {}
    }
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
