// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// Guest scenarios for virtual memory areas, demand paging, MADV_DONTNEED, and CoW fork.

extern long test_syscall(long number, const long arguments[6]);

#define P(value) ((long)(value))
#define SC(number, ...) test_syscall(number, (long[6]){__VA_ARGS__})

#define SYS_CLOSE 57
#define SYS_PIPE2 59
#define SYS_READ 63
#define SYS_WRITE 64
#define SYS_EXIT_GROUP 94
#define SYS_BRK 214
#define SYS_MUNMAP 215
#define SYS_MREMAP 216
#define SYS_CLONE 220
#define SYS_MMAP 222
#define SYS_MPROTECT 226
#define SYS_MSYNC 227
#define SYS_MLOCK 228
#define SYS_MUNLOCK 229
#define SYS_MLOCKALL 230
#define SYS_MUNLOCKALL 231
#define SYS_MINCORE 232
#define SYS_MADVISE 233
#define SYS_PRLIMIT64 261
#define SYS_MLOCK2 284
#define SYS_WAIT4 260

#define EPERM 1
#define EAGAIN 11
#define ENOMEM 12
#define EFAULT 14
#define EINVAL 22
#define EOPNOTSUPP 95
#define PROT_NONE 0
#define PROT_READ_WRITE 3
#define MAP_PRIVATE 2
#define MAP_SHARED 1
#define MAP_SHARED_VALIDATE 3
#define MAP_SYNC 0x80000
#define MAP_ANONYMOUS 0x20
#define MAP_LOCKED 0x2000
#define MAP_NORESERVE 0x4000
#define MLOCK_ONFAULT 1
#define MCL_CURRENT 1
#define MCL_FUTURE 2
#define MCL_ONFAULT 4
#define RLIMIT_MEMLOCK 8
#define MADV_NORMAL 0
#define MADV_RANDOM 1
#define MADV_SEQUENTIAL 2
#define MADV_WILLNEED 3
#define MADV_DONTNEED 4
#define MADV_DONTFORK 10
#define MADV_DOFORK 11
#define MADV_WIPEONFORK 18
#define MADV_KEEPONFORK 19
#define SIGCHLD 17
#define MS_INVALIDATE 2
#define MS_SYNC 4
#define PAGE 4096UL

static void vma_fail(unsigned line) {
    char text[] = "VMA assertion line 0000\n";
    for (int index = 22; index >= 19; --index) {
        text[index] = (char)('0' + line % 10);
        line /= 10;
    }
    SC(SYS_WRITE, 1, P(text), sizeof(text) - 1);
    SC(SYS_EXIT_GROUP, 2);
    for (;;) {}
}

#define CHECK(condition) \
    do { \
        if (!(condition)) { \
            vma_fail(__LINE__); \
        } \
    } while (0)

static unsigned long resident_pages(void) {
    char text[1024];
    long fd = SC(56, -100, P("/proc/self/stat"), 0, 0);
    CHECK(fd >= 0);
    long length = SC(SYS_READ, fd, P(text), sizeof(text));
    CHECK(length > 0 && length < (long)sizeof(text));
    CHECK(SC(SYS_CLOSE, fd) == 0);
    long cursor = 0;
    while (cursor < length && text[cursor] != ')') cursor++;
    CHECK(cursor < length);
    cursor++;
    for (unsigned field = 3; field < 24; field++) {
        while (cursor < length && text[cursor] == ' ') cursor++;
        while (cursor < length && text[cursor] != ' ') cursor++;
    }
    while (cursor < length && text[cursor] == ' ') cursor++;
    CHECK(cursor < length && text[cursor] >= '0' && text[cursor] <= '9');
    unsigned long resident = 0;
    while (cursor < length && text[cursor] >= '0' && text[cursor] <= '9') {
        resident = resident * 10 + (unsigned long)(text[cursor++] - '0');
    }
    return resident;
}

static void noreserve_scenarios(void) {
    unsigned long before = resident_pages();
    long base = SC(SYS_MMAP, 0, 16384, PROT_READ_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    CHECK(base > 0);
    CHECK(resident_pages() == before);
    volatile unsigned char *bytes = (volatile unsigned char *)base;
    CHECK(bytes[0] == 0 && bytes[16383] == 0);
    bytes[0] = 0x5a;
    CHECK(resident_pages() > before);
    CHECK(SC(SYS_MADVISE, base, 16384, MADV_DONTNEED) == 0);
    CHECK(resident_pages() == before);
    CHECK(bytes[0] == 0);
    CHECK(SC(SYS_MUNMAP, base, 16384) == 0);
    CHECK(resident_pages() == before);
    CHECK(SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE,
             MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | 0x800000, -1, 0) == -22);
    CHECK(resident_pages() == before);
}

static void anonymous_residency_scenarios(void) {
    const unsigned long length = 130 * P(PAGE);
    long base = SC(SYS_MMAP, 0, length, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(base > 0);
    CHECK(SC(SYS_MPROTECT, base + P(PAGE), length - 2 * P(PAGE), PROT_READ_WRITE) == 0);
    volatile unsigned char *bytes = (volatile unsigned char *)(base + P(PAGE));
    unsigned long before = resident_pages();
    bytes[0] = 0x11;
    CHECK(resident_pages() == before + 1);
    bytes[P(PAGE)] = 0x22;
    bytes[5 * P(PAGE)] = 0x33;
    bytes[21 * P(PAGE)] = 0x44;
    CHECK(resident_pages() > before + 4);
    unsigned long sequential = resident_pages();
    bytes[110 * P(PAGE)] = 0x55;
    CHECK(resident_pages() == sequential + 1);
    CHECK(SC(SYS_MADVISE, base + P(PAGE), length - 2 * P(PAGE), MADV_DONTNEED) == 0);
    CHECK(resident_pages() == before);
    CHECK(bytes[0] == 0 && bytes[110 * P(PAGE)] == 0);
    CHECK(SC(SYS_MUNMAP, base, length) == 0 && resident_pages() == before);

    // Released interior holes and aligned hints remain usable as the cursor advances.
    base = SC(SYS_MMAP, 0, 6 * P(PAGE), PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(base > 0 && SC(SYS_MUNMAP, base + 2 * P(PAGE), 2 * P(PAGE)) == 0);
    long first = SC(SYS_MMAP, 0, P(PAGE), PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(first == base + 2 * P(PAGE));
    long hinted = SC(SYS_MMAP, base + 3 * P(PAGE), P(PAGE), PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(hinted == base + 3 * P(PAGE));
    CHECK(SC(SYS_MUNMAP, base, 6 * P(PAGE)) == 0 && resident_pages() == before);
}

static void heap_residency_scenarios(void) {
    long original = SC(SYS_BRK, 0);
    CHECK(original > 0);
    long base = (original + P(PAGE) - 1) & ~(long)(P(PAGE) - 1);
    CHECK(SC(SYS_BRK, base) == base);
    unsigned long before = resident_pages();
    for (unsigned page = 1; page <= 256; page++) {
        CHECK(SC(SYS_BRK, base + page * P(PAGE)) == base + page * P(PAGE));
    }
    CHECK(resident_pages() == before);
    volatile unsigned char *bytes = (volatile unsigned char *)base;
    bytes[0] = 0x61;
    bytes[255 * P(PAGE)] = 0x62;
    CHECK(resident_pages() == before + 2);
    CHECK(SC(SYS_MUNMAP, base + 128 * P(PAGE), P(PAGE)) == 0);
    CHECK(SC(SYS_BRK, base) == base && resident_pages() == before);
    CHECK(SC(SYS_BRK, base + 256 * P(PAGE)) == base + 256 * P(PAGE));
    CHECK(bytes[0] == 0 && bytes[255 * P(PAGE)] == 0 && bytes[128 * P(PAGE)] == 0);
    CHECK(SC(SYS_BRK, base) == base && resident_pages() == before);

    long blocker = SC(SYS_MMAP, base + P(PAGE), P(PAGE), PROT_NONE,
                      MAP_PRIVATE | MAP_ANONYMOUS | 0x100000, -1, 0);
    CHECK(blocker == base + P(PAGE));
    CHECK(SC(SYS_BRK, base + 3 * P(PAGE)) == base);
    CHECK(SC(SYS_BRK, 0) == base && resident_pages() == before);
    CHECK(SC(SYS_MUNMAP, blocker, P(PAGE)) == 0);
    CHECK(SC(SYS_BRK, base + P(PAGE)) == base + P(PAGE) && bytes[0] == 0);
    CHECK(SC(SYS_BRK, original) == original && resident_pages() == before);
}

static void discard_unique_scenarios(void) {
    unsigned long before = resident_pages();
    long base = SC(SYS_MMAP, 0, PAGE, PROT_READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(base > 0 && resident_pages() == before + 1);
    volatile unsigned char *bytes = (volatile unsigned char *)base;
    bytes[0] = 0x61;
    CHECK(SC(SYS_MADVISE, base, PAGE, MADV_DONTNEED) == 0);
    CHECK(resident_pages() == before + 1 && bytes[0] == 0);
    bytes[0] = 0x62;
    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(SYS_MADVISE, base, PAGE, MADV_DONTNEED) == 0);
        CHECK(bytes[0] == 0);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    CHECK(bytes[0] == 0x62);
    CHECK(SC(SYS_MPROTECT, base, PAGE, PROT_NONE) == 0);
    CHECK(SC(SYS_MADVISE, base, PAGE, MADV_DONTNEED) == 0);
    CHECK(resident_pages() == before);
    CHECK(SC(SYS_MPROTECT, base, PAGE, PROT_READ_WRITE) == 0 && bytes[0] == 0);
    CHECK(SC(SYS_MUNMAP, base, PAGE) == 0 && resident_pages() == before);

    base = SC(SYS_MMAP, 0, 65536, PROT_READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(base > 0);
    bytes = (volatile unsigned char *)base;
    for (unsigned page = 0; page < 16; page++) bytes[page * PAGE] = 0x71;
    CHECK(resident_pages() == before + 16);
    CHECK(SC(SYS_MADVISE, base, 65536, MADV_DONTNEED) == 0);
    CHECK(resident_pages() == before + 16);
    for (unsigned page = 0; page < 16; page++) CHECK(bytes[page * PAGE] == 0);
    CHECK(SC(SYS_MPROTECT, base + 2 * P(PAGE), PAGE, PROT_NONE) == 0);
    CHECK(SC(SYS_MADVISE, base, 65536, MADV_DONTNEED) == 0);
    CHECK(resident_pages() == before + 15);
    CHECK(SC(SYS_MPROTECT, base + 2 * P(PAGE), PAGE, PROT_READ_WRITE) == 0);
    CHECK(bytes[2 * PAGE] == 0);
    CHECK(SC(SYS_MUNMAP, base, 65536) == 0 && resident_pages() == before);

    base = SC(SYS_MMAP, 0, PAGE, PROT_READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(base > 0);
    bytes = (volatile unsigned char *)base;
    bytes[0] = 0x72;
    CHECK(SC(SYS_MADVISE, base, PAGE, MADV_DONTNEED) == 0 && bytes[0] == 0x72);
    CHECK(SC(SYS_MUNMAP, base, PAGE) == 0 && resident_pages() == before);
}

static void batch_fork_scenarios(void) {
    // Distinct allocations force fork to map and protect more than one batch.
    volatile unsigned char *pages[130];
    for (unsigned index = 0; index < 130; index++) {
        long address = SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        CHECK(address > 0);
        pages[index] = (volatile unsigned char *)address;
        pages[index][0] = (unsigned char)index;
    }
    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        for (unsigned index = 0; index < 130; index++) {
            CHECK(pages[index][0] == (unsigned char)index);
            pages[index][0] = (unsigned char)(index + 1);
        }
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    for (unsigned index = 0; index < 130; index++) {
        CHECK(pages[index][0] == (unsigned char)index);
        pages[index][0] = 0x5a;
        CHECK(SC(SYS_MUNMAP, P(pages[index]), 4096) == 0);
    }
}

static void fork_advice_scenarios(void) {
    long shared = SC(SYS_MMAP, 0, PAGE, PROT_READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(shared > 0);
    long base = SC(SYS_MMAP, 0, 3 * PAGE, PROT_READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(base > 0);
    volatile unsigned char *shared_byte = (volatile unsigned char *)shared;
    volatile unsigned char *bytes = (volatile unsigned char *)base;
    *shared_byte = 0x44;
    bytes[0] = 0x11;
    bytes[PAGE] = 0x22;
    bytes[2 * PAGE] = 0x33;
    CHECK(SC(SYS_MADVISE, shared, PAGE, MADV_WIPEONFORK) == -EINVAL);
    CHECK(SC(SYS_MADVISE, base + 2 * PAGE, 0, MADV_DONTFORK) == 0);
    CHECK(SC(SYS_MADVISE, base, PAGE, MADV_DONTFORK) == 0);
    CHECK(SC(SYS_MADVISE, base + PAGE, PAGE, MADV_WIPEONFORK) == 0);
    CHECK(SC(SYS_MADVISE, base, 3 * PAGE, MADV_NORMAL) == 0);

    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(SYS_MPROTECT, base, PAGE, PROT_READ_WRITE) == -ENOMEM);
        CHECK(bytes[PAGE] == 0 && bytes[2 * PAGE] == 0x33 && *shared_byte == 0x44);
        bytes[PAGE] = 0x55;
        long grandchild = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
        CHECK(grandchild >= 0);
        if (grandchild == 0) {
            CHECK(bytes[PAGE] == 0 && bytes[2 * PAGE] == 0x33);
            SC(SYS_EXIT_GROUP, 0);
            for (;;) {}
        }
        int status = -1;
        CHECK(SC(SYS_WAIT4, grandchild, P(&status), 0, 0) == grandchild && status == 0);
        CHECK(bytes[PAGE] == 0x55);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    CHECK(bytes[0] == 0x11 && bytes[PAGE] == 0x22 && bytes[2 * PAGE] == 0x33);
    CHECK(SC(SYS_MADVISE, base, PAGE, MADV_DOFORK) == 0);
    CHECK(SC(SYS_MADVISE, base + PAGE, PAGE, MADV_KEEPONFORK) == 0);
    child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(bytes[0] == 0x11 && bytes[PAGE] == 0x22 && bytes[2 * PAGE] == 0x33);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(SYS_MUNMAP, base, 3 * PAGE) == 0);
    CHECK(SC(SYS_MUNMAP, shared, PAGE) == 0);
}

static void file_paging_scenarios(const char *prefix) {
    char path[96];
    unsigned index = 0;
    while (prefix[index]) {
        path[index] = prefix[index];
        index++;
    }
    path[index++] = '-';
    unsigned long pid = (unsigned long)SC(172);
    for (unsigned digit = 0; digit < 8; digit++) {
        path[index++] = "0123456789abcdef"[pid & 15];
        pid >>= 4;
    }
    path[index] = 0;
    const unsigned long length = 256 * 1024;
    long fd = SC(56, -100, P(path), 2 | 0x40 | 0x200, 0600);
    CHECK(fd >= 0 && SC(46, fd, length + 17) == 0);
    unsigned char seed = 0x31;
    CHECK(SC(68, fd, P(&seed), 1, 0) == 1);
    unsigned long before = resident_pages();
    long base = SC(SYS_MMAP, 0, length + 2 * PAGE, PROT_READ_WRITE, MAP_PRIVATE, fd, 0);
    CHECK(base > 0 && resident_pages() == before);
    CHECK(SC(SYS_MUNMAP, base + length + PAGE, PAGE) == 0);
    volatile unsigned char *bytes = (volatile unsigned char *)base;
    unsigned long window = ((unsigned long)base + 65535) & ~65535UL;
    volatile unsigned char *around = (volatile unsigned char *)window;
    CHECK(around[PAGE] == 0);
    CHECK(resident_pages() == before + 16);
    around[PAGE] = 0x5a;
    CHECK(around[2 * PAGE] == 0 && resident_pages() == before + 16);
    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(around[PAGE] == 0x5a && around[2 * PAGE] == 0);
        around[PAGE] = 0x11;
        around[2 * PAGE] = 0x22;
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    CHECK(around[PAGE] == 0x5a && around[2 * PAGE] == 0);
    CHECK(SC(SYS_MSYNC, base, length + 2 * PAGE, MS_INVALIDATE) == -12);
    CHECK(resident_pages() == before + 16 && around[PAGE] == 0x5a);

    // Only the modified private page survives invalidation of the cache frames.
    CHECK(SC(SYS_MSYNC, base, length + PAGE, MS_SYNC | MS_INVALIDATE) == 0);
    CHECK(resident_pages() == before + 1);
    CHECK(around[PAGE] == 0x5a);
    unsigned char byte = 0xff;
    CHECK(SC(67, fd, P(&byte), 1, window + PAGE - (unsigned long)base) == 1 && byte == 0);
    byte = 0x62;
    CHECK(SC(68, fd, P(&byte), 1, window + 2 * PAGE - (unsigned long)base) == 1);
    CHECK(around[2 * PAGE] == 0x62 && around[PAGE] == 0x5a);

    // A syscall output into an untouched private mapping must also break CoW.
    CHECK(SC(67, fd, base + 192 * 1024 + PAGE - 1, 2, 0) == 2);
    CHECK(bytes[192 * 1024 + PAGE - 1] == seed && bytes[192 * 1024 + PAGE] == 0);
    byte = 0xff;
    CHECK(SC(67, fd, P(&byte), 1, 192 * 1024 + PAGE - 1) == 1 && byte == 0);
    CHECK(bytes[length + 16] == 0 && bytes[length + PAGE - 1] == 0);
    CHECK(SC(SYS_MSYNC, base, length + PAGE, MS_INVALIDATE) == 0);
    CHECK(resident_pages() == before + 3);
    CHECK(SC(SYS_MADVISE, window + PAGE, PAGE, MADV_DONTNEED) == 0);
    CHECK(around[PAGE] == 0 && around[2 * PAGE] == 0x62);
    CHECK(SC(SYS_MSYNC, base, length + PAGE, MS_INVALIDATE) == 0);
    CHECK(SC(46, fd, PAGE) == 0 && resident_pages() == before);
    child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        (void)bytes[2 * PAGE];
        SC(SYS_EXIT_GROUP, 1);
        for (;;) {}
    }
    status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && (status & 0x7f) == 7);
    CHECK(SC(46, fd, length + 17) == 0 && resident_pages() == before);
    CHECK(SC(SYS_MADVISE, window, 16 * PAGE, MADV_WILLNEED) == 0);
    CHECK(resident_pages() == before);
    CHECK(SC(SYS_MADVISE, window, 16 * PAGE, MADV_RANDOM) == 0);
    CHECK(around[PAGE] == 0);
    CHECK(resident_pages() == before + 1);
    CHECK(SC(SYS_MADVISE, window, 16 * PAGE, MADV_SEQUENTIAL) == 0);
    CHECK(around[2 * PAGE] == 0 && resident_pages() == before + 15);
    CHECK(SC(SYS_MADVISE, window, 16 * PAGE, MADV_NORMAL) == 0);
    CHECK(around[0] == (window == (unsigned long)base ? seed : 0));
    CHECK(resident_pages() == before + 16);
    CHECK(SC(SYS_MUNMAP, base, length + PAGE) == 0 && resident_pages() == before);

    // Shared writes survive synchronization and a later demand fault, including after close.
    CHECK(SC(SYS_MMAP, 0, length, PROT_READ_WRITE, MAP_SHARED_VALIDATE | MAP_SYNC, fd, 0) == -EOPNOTSUPP);
    CHECK(resident_pages() == before);
    base = SC(SYS_MMAP, 0, length, PROT_READ_WRITE, MAP_SHARED_VALIDATE, fd, 0);
    CHECK(base > 0 && resident_pages() == before);
    CHECK(SC(46, fd, length - PAGE) == 0 && SC(46, fd, length + 17) == 0);
    CHECK(resident_pages() == before);
    bytes = (volatile unsigned char *)base;
    bytes[0] = 0x77;
    CHECK(SC(SYS_MADVISE, base, length, MADV_DONTNEED) == 0);
    CHECK(bytes[0] == 0x77);
    CHECK(SC(SYS_MSYNC, base, length, MS_SYNC | MS_INVALIDATE) == 0);
    CHECK(resident_pages() == before);
    byte = 0;
    CHECK(SC(67, fd, P(&byte), 1, 0) == 1 && byte == 0x77);
    CHECK(SC(SYS_CLOSE, fd) == 0);
    CHECK(SC(SYS_MMAP, 0, 0, PROT_READ_WRITE, MAP_SHARED, fd, 0) == -9);
    CHECK(SC(SYS_MMAP, 0, 0, PROT_READ_WRITE, MAP_SHARED, fd, 1) == -22);
    CHECK(bytes[0] == 0x77);
    CHECK(SC(SYS_MUNMAP, base, length) == 0 && resident_pages() == before);
    CHECK(SC(35, -100, P(path), 0) == 0);
}

// Robust cleanup must retain shared storage after the last native thread exits.
static void shared_robust_exit_scenarios(void) {
    long page = SC(SYS_MMAP, 0, PAGE, PROT_READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(page > 0);
    volatile unsigned long *head = (volatile unsigned long *)page;
    volatile unsigned *lock = (volatile unsigned *)(page + 32);
    int pipe_fds[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    for (int killed = 0; killed < 2; killed++) {
        head[0] = (unsigned long)page + 24;
        head[1] = 8;
        head[2] = 0;
        head[3] = (unsigned long)page;
        *lock = 0;
        long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
        CHECK(child >= 0);
        if (child == 0) {
            CHECK(SC(99, page, 24) == 0);
            *lock = (unsigned)SC(178) | 0x80000000U;
            char ready = 'R';
            CHECK(SC(SYS_WRITE, pipe_fds[1], P(&ready), 1) == 1);
            if (killed) {
                for (;;) SC(98, P(lock), 0, *lock, 0, 0, 0);
            }
            SC(SYS_EXIT_GROUP, 0);
            for (;;) {}
        }
        char ready = 0;
        CHECK(SC(SYS_READ, pipe_fds[0], P(&ready), 1) == 1 && ready == 'R');
        if (killed) CHECK(SC(129, child, 9) == 0);
        while ((*lock & 0x3fffffffU) != 0) {
            unsigned expected = *lock;
            long result = SC(98, P(lock), 0, expected, 0, 0, 0);
            CHECK(result == 0 || result == -11);
        }
        CHECK(*lock == 0xc0000000U);
        int status = -1;
        CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child);
        CHECK(status == (killed ? 9 : 0));
    }
    CHECK(SC(SYS_CLOSE, pipe_fds[0]) == 0);
    CHECK(SC(SYS_CLOSE, pipe_fds[1]) == 0);
    CHECK(SC(SYS_MUNMAP, page, PAGE) == 0);
}

static void memory_lock_scenarios(void) {
    unsigned char resident[4] = {0};
    const long flags = MAP_SHARED | MAP_ANONYMOUS;
    long memory = SC(SYS_MMAP, 0, 4 * PAGE, PROT_READ_WRITE, flags, -1, 0);
    CHECK(memory > 0);
    CHECK(SC(SYS_MINCORE, memory, 4 * PAGE, P(resident)) == 0);
    CHECK(!resident[0] && !resident[1] && !resident[2] && !resident[3]);
    CHECK(SC(SYS_MLOCK2, memory + 1, 2 * PAGE, MLOCK_ONFAULT) == 0);
    CHECK(SC(SYS_MINCORE, memory, 4 * PAGE, P(resident)) == 0);
    CHECK(!resident[0] && !resident[1] && !resident[2] && !resident[3]);
    CHECK(SC(SYS_MADVISE, memory, PAGE, MADV_DONTNEED) == -EINVAL);
    CHECK(SC(SYS_MLOCK, memory + PAGE, PAGE) == 0);
    CHECK(SC(SYS_MINCORE, memory, 4 * PAGE, P(resident)) == 0);
    CHECK(!resident[0] && resident[1] && !resident[2] && !resident[3]);

    volatile unsigned char *bytes = (volatile unsigned char *)memory;
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(SYS_MADVISE, memory, PAGE, MADV_DONTNEED) == 0);
        bytes[0] = 0x42;
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(SYS_MINCORE, memory, 4 * PAGE, P(resident)) == 0);
    CHECK(resident[0] && resident[1] && !resident[2] && !resident[3]);
    CHECK(bytes[0] == 0x42);
    CHECK(SC(SYS_MUNLOCK, memory, 3 * PAGE) == 0);

    unsigned long previous[2];
    unsigned long limit[2] = { PAGE, PAGE };
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_MEMLOCK, P(limit), P(previous)) == 0);
    CHECK(SC(147, 0, 123, 0) == 0);
    CHECK(SC(SYS_MLOCK2, memory, 2 * PAGE, MLOCK_ONFAULT) == -ENOMEM);
    CHECK(SC(SYS_MLOCK, memory, PAGE) == 0);
    CHECK(SC(SYS_MLOCK2, memory, PAGE, MLOCK_ONFAULT) == 0);
    CHECK(SC(SYS_MLOCK, memory + PAGE, PAGE) == -ENOMEM);
    CHECK(SC(SYS_MUNLOCK, memory, PAGE) == 0);
    CHECK(SC(SYS_MLOCKALL, MCL_CURRENT | MCL_ONFAULT) == -ENOMEM);
    CHECK(SC(SYS_MLOCKALL, MCL_FUTURE) == 0);
    CHECK(SC(SYS_MMAP, 0, 2 * PAGE, PROT_READ_WRITE, flags, -1, 0) == -EAGAIN);
    long future = SC(SYS_MMAP, 0, PAGE, PROT_READ_WRITE, flags, -1, 0);
    CHECK(future > 0 && SC(SYS_MINCORE, future, PAGE, P(resident)) == 0 && resident[0]);
    CHECK(SC(SYS_MADVISE, future, PAGE, MADV_DONTNEED) == -EINVAL);
    CHECK(SC(SYS_MREMAP, future, PAGE, 2 * PAGE, 1) == -EAGAIN);
    CHECK(SC(SYS_MUNLOCKALL, 0) == 0);

    CHECK(SC(147, 0, 0, 0) == 0);
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_MEMLOCK, P(previous), 0) == 0);
    CHECK(SC(SYS_MUNMAP, future, PAGE) == 0);
    CHECK(SC(SYS_MUNMAP, memory, 4 * PAGE) == 0);
    memory = SC(SYS_MMAP, 0, PAGE, PROT_READ_WRITE, flags | MAP_LOCKED, -1, 0);
    CHECK(memory > 0 && SC(SYS_MINCORE, memory, PAGE, P(resident)) == 0 && resident[0]);
    CHECK(SC(SYS_MUNMAP, memory, PAGE) == 0);
}

void vma_scenarios(void) {
    shared_robust_exit_scenarios();
    memory_lock_scenarios();
    noreserve_scenarios();
    discard_unique_scenarios();
    anonymous_residency_scenarios();
    heap_residency_scenarios();
    batch_fork_scenarios();
    fork_advice_scenarios();
    file_paging_scenarios("/dev/shm/arona-file-paging");
    file_paging_scenarios("/var/arona-file-paging");
    // Reserve 512 MiB of PROT_NONE space and materialize only the accessed slices,
    // promote sparse slices, fault pages on demand, and discard materialized ranges.
    const unsigned long arena_size = 512UL * 1024 * 1024;
    long arena = SC(SYS_MMAP, 0, arena_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(arena > 0);
    CHECK(SC(SYS_MUNMAP, arena, 4096) == 0);
    CHECK(SC(SYS_MUNMAP, arena + (long)(arena_size - 4096), 4096) == 0);

    long slice = arena + 64 * 1024;
    CHECK(SC(SYS_MPROTECT, slice, 256 * 1024, PROT_READ_WRITE) == 0);
    volatile unsigned char *bytes = (volatile unsigned char *)slice;
    CHECK(bytes[0] == 0 && bytes[200 * 1024] == 0);
    bytes[0] = 0x5a;
    bytes[200 * 1024] = 0xa5;
    CHECK(SC(SYS_MADVISE, slice, 64 * 1024, MADV_DONTNEED) == 0);
    CHECK(bytes[0] == 0 && bytes[200 * 1024] == 0xa5);

    int pipe_fds[2] = {-1, -1};
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    CHECK(SC(SYS_WRITE, pipe_fds[1], arena + 4096, 4) == -EFAULT);
    CHECK(SC(SYS_MUNMAP, arena + 4096, arena_size - 8192) == 0);

    // Syscall writes into untouched lazy pages and CoW fork isolation across CPU and syscall writes.
    const unsigned long region_len = 128 * 1024;
    long base = SC(SYS_MMAP, 0, region_len, PROT_READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(base > 0);
    volatile unsigned char *region = (volatile unsigned char *)base;
    const unsigned char msg[4] = {0x11, 0x22, 0x33, 0x44};
    CHECK(SC(SYS_WRITE, pipe_fds[1], P(msg), 4) == 4);
    CHECK(SC(SYS_READ, pipe_fds[0], base + 40960, 4) == 4);
    CHECK(region[40960] == 0x11 && region[40963] == 0x44);
    region[0] = 0x3c;
    region[81920] = 0xc3;

    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(region[0] == 0x3c && region[40960] == 0x11 && region[81920] == 0xc3);
        region[0] = 0x99;
        const unsigned char child_msg[4] = {0xaa, 0xbb, 0xcc, 0xdd};
        CHECK(SC(SYS_WRITE, pipe_fds[1], P(child_msg), 4) == 4);
        CHECK(SC(SYS_READ, pipe_fds[0], base + 40960, 4) == 4);
        CHECK(region[0] == 0x99 && region[40960] == 0xaa && region[81920] == 0xc3);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child);
    CHECK(status == 0);
    CHECK(region[0] == 0x3c && region[40960] == 0x11 && region[81920] == 0xc3);
    region[0] = 0x71;
    region[81920] = 0x17;
    CHECK(region[0] == 0x71 && region[81920] == 0x17);
    CHECK(SC(SYS_CLOSE, pipe_fds[0]) == 0);
    CHECK(SC(SYS_CLOSE, pipe_fds[1]) == 0);
    CHECK(SC(SYS_MUNMAP, base, region_len) == 0);
}
