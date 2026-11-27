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
#define SYS_MUNMAP 215
#define SYS_CLONE 220
#define SYS_MMAP 222
#define SYS_MPROTECT 226
#define SYS_MADVISE 233
#define SYS_WAIT4 260

#define EFAULT 14
#define PROT_NONE 0
#define PROT_READ_WRITE 3
#define MAP_PRIVATE 2
#define MAP_ANONYMOUS 0x20
#define MADV_DONTNEED 4
#define SIGCHLD 17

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

void vma_scenarios(void) {
    // Reserve 512 MiB of PROT_NONE space (> 131072 base pages, exceeding MAX_USER_MAPPING_RECORDS),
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
