// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// A batch includes setup, 256 successful operations, and process teardown.
extern long perf_syscall(long, const long *);
static long call(long n, long a, long b, long c, long d) {
    const long args[6] = {a, b, c, d, 0, 0};
    return perf_syscall(n, args);
}
int perf_main(const char *operation) {
    const long alarm[4] = {0, 0, 1800, 0};
    if (call(103, 0, (long)alarm, 0, 0) != 0) return 1;
    long fd = -1;
    if (*operation == 'r' || *operation == 'w') {
        fd = call(56, -100, (long)(*operation == 'r' ? "/dev/zero" : "/dev/null"), *operation == 'r' ? 0 : 1, 0);
        if (fd < 0) return 2;
    }
    char byte = 0;
    for (int i = 0; i < 256; ++i) {
        long value = *operation == 'g' ? call(173, 0, 0, 0, 0)
            : call(*operation == 'r' ? 63 : 64, fd, (long)&byte, 1, 0);
        if (value < 0 || (*operation != 'g' && value != 1)) return 3;
    }
    if (fd >= 0 && call(57, fd, 0, 0, 0) != 0) return 4;
    return 42;
}
