// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// Fixed observable workloads for the service's memory, file and event paths.
static long call6(long n, long a, long b, long c, long d, long e, long f) {
    const long args[6] = {a, b, c, d, e, f};
    return perf_syscall(n, args);
}

static volatile int signals;
static void caught(int number) {
    if (number == 10) signals++;
}

static int perf_pipe(void) {
    int request[2], reply[2];
    if (call(59, (long)request, 0, 0, 0) || call(59, (long)reply, 0, 0, 0)) return 30;
    long child = call(220, 17, 0, 0, 0);
    if (child < 0) return 31;
    char byte = 0;
    for (int i = 0; i < 128; ++i) {
        if (child) {
            byte = i;
            if (call(64, request[1], (long)&byte, 1, 0) != 1 ||
                call(63, reply[0], (long)&byte, 1, 0) != 1 || byte != (char)i) return 32;
        } else if (call(63, request[0], (long)&byte, 1, 0) != 1 ||
                   call(64, reply[1], (long)&byte, 1, 0) != 1) return 33;
    }
    for (int i = 0; i < 2; ++i) {
        if (call(57, request[i], 0, 0, 0) || call(57, reply[i], 0, 0, 0)) return 34;
    }
    if (!child) { call(93, 42, 0, 0, 0); return 35; }
    int status = 0;
    return call(260, child, (long)&status, 0, 0) == child && status == (42 << 8) ? 42 : 36;
}

static int perf_paths(char operation) {
    if (operation == 'R') return perf_pipe();
    if (operation == 'S') {
        const long action[4] = {(long)caught, 0, 0, 0};
        if (call(134, 10, (long)action, 0, 8)) return 37;
        long pid = call(172, 0, 0, 0, 0);
        for (int i = 0; i < 128; ++i) {
            if (call(129, pid, 10, 0, 0) || signals != i + 1) return 38;
        }
        return 42;
    }
    if (operation == 'P') {
        int files[100];
        unsigned long mask[16], ready[16];
        for (int i = 0; i < 16; ++i) mask[i] = 0;
        long highest = 0;
        for (int i = 0; i < 100; ++i) {
            files[i] = call(56, -100, (long)"/dev/null", 0, 0);
            if (files[i] < 0 || files[i] >= 1024) return 39;
            mask[files[i] / 64] |= 1UL << (files[i] % 64);
            if (files[i] > highest) highest = files[i];
        }
        const long timeout[2] = {0, 0};
        for (int i = 0; i < 256; ++i) {
            for (int word = 0; word < 16; ++word) ready[word] = mask[word];
            if (call6(72, highest + 1, (long)ready, 0, 0, (long)timeout, 0) != 100) return 40;
        }
        for (int i = 0; i < 100; ++i) if (call(57, files[i], 0, 0, 0)) return 41;
        return 42;
    }
    if (operation == 'A' || operation == 'D') {
        long length = operation == 'A' ? 1024 * 1024 : 65536;
        long address = 0;
        if (operation == 'D') address = call6(222, 0, length, 3, 0x22, -1, 0);
        for (int i = 0; i < (operation == 'A' ? 16 : 256); ++i) {
            if (operation == 'A') address = call6(222, 0, length, 3, 0x22, -1, 0);
            if (address < 0) return 43;
            for (long offset = 0; offset < length; offset += 4096) {
                if (*(volatile char *)(address + offset) != 0) return 44;
                *(volatile char *)(address + offset) = 0x5a;
            }
            if (operation == 'A') {
                if (call(215, address, length, 0, 0)) return 45;
            } else if (call(233, address, length, 4, 0)) return 46;
        }
        return operation == 'A' || call(215, address, length, 0, 0) == 0 ? 42 : 47;
    }
    static char bytes[65536];
    long fd = call(56, -100, (long)"/tmp/perf-path", 0x242, 0600);
    if (fd < 0) return 48;
    for (int i = 0; i < 16; ++i) {
        if (call(68, fd, (long)bytes, sizeof bytes, i * sizeof bytes) != sizeof bytes) return 49;
    }
    if (call(82, fd, 0, 0, 0)) return 50;
    for (int i = 0; i < (operation == 'L' ? 256 : operation == 'O' ? 128 : 16); ++i) {
        if (operation == 'L') {
            long offset = (i * 17L % 1024) * 1024;
            if (call(62, fd, offset, 0, 0) != offset || call(63, fd, (long)bytes, 1024, 0) != 1024) return 51;
        } else if (operation == 'M') {
            long address = call6(222, 0, 512 * 1024, 1, 2, fd, 0);
            if (address < 0) return 52;
            for (long offset = 0; offset < 512 * 1024; offset += 4096)
                if (*(volatile char *)(address + offset) != 0) return 53;
            if (call(215, address, 512 * 1024, 0, 0)) return 54;
        } else if (operation == 'O') {
            long opened = call(56, -100, (long)"/tmp/perf-path", 0, 0);
            if (opened < 0 || call(57, opened, 0, 0, 0)) return 55;
        } else if (operation == 'C') {
            bytes[0] = 1;
            if (call(67, fd, (long)bytes, sizeof bytes, i * sizeof bytes) != sizeof bytes || bytes[0]) return 56;
        } else return 57;
    }
    return call(57, fd, 0, 0, 0) == 0 ? 42 : 58;
}
