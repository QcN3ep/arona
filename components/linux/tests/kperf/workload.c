// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// Every measured batch includes program setup, its fixed work, and teardown.
extern long perf_syscall(long, const long *);
extern long perf_clone(void *, volatile int *);
static long call(long n, long a, long b, long c, long d) {
    const long args[6] = {a, b, c, d, 0, 0};
    return perf_syscall(n, args);
}
#include "paths.c"
int perf_main(const char *operation) {
    int count = 256;
    if (*operation == 'G') {
        count = 4096;
        operation = "getppid";
    }
    if (*operation == 'x') return 42;
    const long alarm[4] = {0, 0, 1800, 0};
    if (call(103, 0, (long)alarm, 0, 0) != 0) return 1;
    if (*operation == 'n' || (*operation == 'f' && operation[1] == 'u')) {
        const long timeout[2] = {0, 100000};
        int word = 0;
        for (int i = 0; i < 64; ++i) {
            if (*operation == 'n') {
                if (call(101, (long)timeout, 0, 0, 0) != 0) return 1;
            } else if (call(98, (long)&word, 128, 0, (long)timeout) != -110) {
                return 2;
            }
        }
        return 42;
    }
    if (*operation >= 'A' && *operation <= 'Z') return perf_paths(*operation);
    if (*operation == 't') {
        static long stack[8192];
        volatile int done;
        for (int i = 0; i < 64; ++i) {
            done = 1;
            if (perf_clone(stack + 8192, &done) <= 0) return 20;
            while (done) {
                long value = call(98, (long)&done, 0, 1, 0);
                if (value != 0 && value != -11 && value != -4) return 21;
            }
        }
        return 42;
    }
    if (*operation == 'd' || *operation == 'o' || *operation == 's') {
        static char data[65536];
        long fd = call(56, -100, (long)"/tmp/perf-file", 0x242, 0600);
        if (fd < 0) return 14;
        long size = *operation == 's' ? 4096 : 1024 * 1024;
        for (long offset = 0; offset < size; offset += 65536) {
            long length = size - offset < 65536 ? size - offset : 65536;
            if (call(68, fd, (long)data, length, offset) != length) return 15;
        }
        if (call(82, fd, 0, 0, 0)) return 16;
        for (long index = 0; index < (*operation == 's' ? 256 : 1024); ++index) {
            if (*operation == 's') {
                long metadata[32];
                if (call(80, fd, (long)metadata, 0, 0) || metadata[6] != size) return 17;
            } else {
                if (*operation == 'd') data[0] = 1;
                long value = call(*operation == 'd' ? 67 : 68, fd, (long)data, 1024, index * 1024);
                if (value != 1024 || data[0] != 0 || data[1023] != 0) return 18;
            }
        }
        if (call(82, fd, 0, 0, 0) || call(57, fd, 0, 0, 0)) return 19;
        return 42;
    }
    if (*operation == 'm') {
        long addresses[256];
        for (int i = 0; i < 256; ++i) {
            addresses[i] = call(222, 0, 65536, 3, 0x22);
            if (addresses[i] < 0) return 5;
            *(volatile long *)addresses[i] = i;
        }
        for (int i = 0; i < 256; ++i) {
            if (*(volatile long *)addresses[i] != i || call(215, addresses[i], 65536, 0, 0)) return 6;
        }
        return 42;
    }
    if (*operation == 'h') {
        long base = call(214, 0, 0, 0, 0);
        if (base <= 0) return 7;
        for (int i = 1; i <= 256; ++i) {
            long end = base + i * 4096;
            if (call(214, end, 0, 0, 0) != end) return 8;
            *(volatile char *)(end - 1) = 0x6a;
        }
        return call(214, base, 0, 0, 0) == base ? 42 : 9;
    }
    if (*operation == 'f' || *operation == 'e') {
        const char *arguments[65];
        const char *environment[17];
        arguments[0] = "/bin/linux-perf";
        arguments[1] = "x";
        for (int i = 2; i < 64; ++i) arguments[i] = "a-complete-executable-argument";
        arguments[64] = 0;
        for (int i = 0; i < 16; ++i) environment[i] = "PERF_ENVIRONMENT=argument-access";
        environment[16] = 0;
        for (int i = 0; i < 16; ++i) {
            long child = call(220, 17, 0, 0, 0);
            if (child < 0) return 10;
            if (!child) {
                if (*operation == 'e') call(221, (long)arguments[0], (long)arguments, (long)environment, 0);
                call(93, *operation == 'e' ? 11 : 42, 0, 0, 0);
                return 12;
            }
            int status = 0;
            if (call(260, child, (long)&status, 0, 0) != child || status != (42 << 8)) return 13;
        }
        return 42;
    }
    long fd = -1;
    if (*operation == 'r' || *operation == 'w') {
        fd = call(56, -100, (long)(*operation == 'r' ? "/dev/zero" : "/dev/null"), *operation == 'r' ? 0 : 1, 0);
        if (fd < 0) return 2;
    }
    char byte = 0;
    for (int i = 0; i < count; ++i) {
        long value = *operation == 'g' ? call(173, 0, 0, 0, 0)
            : call(*operation == 'r' ? 63 : 64, fd, (long)&byte, 1, 0);
        if (value < 0 || (*operation != 'g' && value != 1)) return 3;
    }
    if (fd >= 0 && call(57, fd, 0, 0, 0) != 0) return 4;
    return 42;
}
