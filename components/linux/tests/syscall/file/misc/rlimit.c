// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static const char path[] = "/var/misc-rlimit";
static unsigned char block[8192];

static void nofile(void) {
    struct rlimit limit;
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, 0, P(&limit)) == 0);
    CHECK(limit.current == 1024 && limit.maximum == 4096);

    // Lowering the soft limit is reported and takes effect immediately.
    struct rlimit update = {64, 4096};
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, P(&update), P(&limit)) == 0);
    CHECK(limit.current == 1024 && limit.maximum == 4096);
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, 0, P(&limit)) == 0);
    CHECK(limit.current == 64 && limit.maximum == 4096);

    // Count the descriptors that the program already holds below the limit.
    long base = 0;
    for (long fd = 0; fd < 64; ++fd) {
        if (SC(SYS_FCNTL, fd, 1, 0) >= 0) {
            ++base;
        }
    }
    CHECK(base >= 1 && base <= 3);
    long descriptor = misc_open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(descriptor >= 0);
    CHECK(misc_close(descriptor) == 0);
    long descriptors[64];
    long count = 0;
    for (;;) {
        long allocated = misc_open(path, O_RDONLY, 0);
        if (allocated < 0) {
            CHECK(allocated == -EMFILE);
            break;
        }
        CHECK(count < 64 - base);
        CHECK(allocated < 64);
        descriptors[count++] = allocated;
    }
    CHECK(count == 64 - base);
    for (long index = 0; index < count; ++index) {
        CHECK(misc_close(descriptors[index]) == 0);
    }

    // A zero soft limit blocks every new allocation.
    update.current = 0;
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, P(&update), 0) == 0);
    CHECK_ERR(misc_open(path, O_RDONLY, 0), EMFILE);
    update.current = 1024;
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, P(&update), 0) == 0);
    descriptor = misc_open(path, O_RDONLY, 0);
    CHECK(descriptor >= 0);
    CHECK(misc_close(descriptor) == 0);

    // Validation and identity checks.
    struct rlimit inverted = {2, 1};
    CHECK_ERR(SC(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, P(&inverted), 0), EINVAL);
    CHECK_ERR(SC(SYS_PRLIMIT64, 0, 10, 0, P(&limit)), EINVAL);
    CHECK_ERR(SC(SYS_PRLIMIT64, 99999, RLIMIT_NOFILE, 0, P(&limit)), ESRCH);
    CHECK_ERR(SC(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, 8, 0), EFAULT);
    CHECK_ERR(SC(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, 0, 8), EFAULT);
    CHECK(SC(SYS_PRLIMIT64, SC(SYS_GETPID), RLIMIT_NOFILE, 0, P(&limit)) == 0);
    CHECK(limit.current == 1024);
    struct rlimit raise = {512, 8192};
    CHECK(SC(SYS_SETRESUID, 0, 123, 0) == 0);
    CHECK_ERR(SC(SYS_PRLIMIT64, 0, RLIMIT_NOFILE, P(&raise), 0), EPERM);
    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
}

static void file_size(void) {
    struct rlimit limit;
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_FSIZE, 0, P(&limit)) == 0);
    CHECK(limit.current == INFINITY_ && limit.maximum == INFINITY_);
    struct rlimit update = {4096, INFINITY_};
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_FSIZE, P(&update), 0) == 0);

    // Writes stop at the limit, and later writes report EFBIG.
    long descriptor = misc_open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(descriptor >= 0);
    for (unsigned index = 0; index < sizeof(block); ++index) {
        block[index] = (unsigned char)index;
    }
    CHECK(misc_write(descriptor, block, sizeof(block)) == 4096);
    CHECK_ERR(misc_write(descriptor, block, 16), EFBIG);
    CHECK_ERR(SC(SYS_FTRUNCATE, descriptor, 8192), EFBIG);
    CHECK(SC(SYS_FTRUNCATE, descriptor, 4096) == 0);
    CHECK(misc_close(descriptor) == 0);

    update.current = INFINITY_;
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_FSIZE, P(&update), 0) == 0);
    descriptor = misc_open(path, O_RDWR | O_APPEND, 0);
    CHECK(descriptor >= 0);
    CHECK(misc_write_all(descriptor, block, sizeof(block)) == (long)sizeof(block));
    CHECK(misc_close(descriptor) == 0);
}

static void address_space(void) {
    struct rlimit limit;
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_AS, 0, P(&limit)) == 0);
    CHECK(limit.current == INFINITY_);
    struct rlimit update = {16 * 1024 * 1024, INFINITY_};
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_AS, P(&update), 0) == 0);

    // A mapping larger than the limit fails, a small one still succeeds.
    CHECK_ERR(SC(SYS_MMAP, 0, 64 * 1024 * 1024, PROT_READ_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS, -1, 0), ENOMEM);
    long mapping = SC(SYS_MMAP, 0, 65536, PROT_READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(mapping > 0);
    CHECK(SC(SYS_MUNMAP, mapping, 65536) == 0);

    // Growing the heap past the limit reports the previous break.
    update.current = 4096;
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_AS, P(&update), 0) == 0);
    long current = SC(SYS_BRK, 0);
    CHECK(SC(SYS_BRK, current + 65536) == current);
    update.current = INFINITY_;
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_AS, P(&update), 0) == 0);
    CHECK(SC(SYS_BRK, current + 4096) == current + 4096);
}

static unsigned long hex_number(const unsigned char *text, long *cursor) {
    unsigned long value = 0;
    for (;;) {
        unsigned long digit;
        char byte = (char)text[*cursor];
        if (byte >= '0' && byte <= '9') {
            digit = (unsigned long)(byte - '0');
        } else if (byte >= 'a' && byte <= 'f') {
            digit = (unsigned long)(byte - 'a' + 10);
        } else {
            break;
        }
        value = value * 16 + digit;
        ++*cursor;
    }
    return value;
}

static void stack_mapping(void) {
    static unsigned char maps[16384];
    long fd = misc_open("/proc/self/maps", O_RDONLY, 0);
    CHECK(fd >= 0);
    long length = misc_read(fd, maps, sizeof(maps));
    CHECK(length > 0 && length < (long)sizeof(maps));
    CHECK(misc_close(fd) == 0);
    long marker = -1;
    for (long index = 0; index + 7 <= length; ++index) {
        if (maps[index] == '[' && maps[index + 1] == 's' && maps[index + 2] == 't' &&
            maps[index + 3] == 'a' && maps[index + 4] == 'c' && maps[index + 5] == 'k' &&
            maps[index + 6] == ']') {
            marker = index;
            break;
        }
    }
    CHECK(marker > 0);
    long line = marker;
    while (line > 0 && maps[line - 1] != '\n') --line;
    long cursor = line;
    unsigned long base = hex_number(maps, &cursor);
    CHECK(maps[cursor] == '-');
    ++cursor;
    unsigned long end = hex_number(maps, &cursor);
    CHECK(end > base);
    unsigned long size = end - base;
    CHECK(size >= 96 * 1024);
    CHECK(size >= 8 * 1024 * 1024 && size < 9 * 1024 * 1024);
}

__attribute__((noinline)) static unsigned stack_pages(unsigned depth) {
    volatile unsigned char bytes[65536];
    __asm__ volatile("" : : "r"(bytes) : "memory");
    for (unsigned offset = 0; offset < sizeof(bytes); offset += 4096) bytes[offset] = (unsigned char)depth;
    unsigned total = depth == 0 ? 0 : stack_pages(depth - 1);
    return total + bytes[0];
}

static void stack_and_cpu(void) {
    struct rlimit limit;
    stack_mapping();
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_STACK, 0, P(&limit)) == 0);
    CHECK(limit.current == 8 * 1024 * 1024 && limit.maximum == INFINITY_);
    CHECK(stack_pages(32) == 32 * 33 / 2);
    struct rlimit expanded = {24 * 1024 * 1024, INFINITY_};
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_STACK, P(&expanded), 0) == 0);
    long child = SC(SYS_CLONE, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        struct rlimit space = {8 * 1024 * 1024, INFINITY_};
        CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_AS, P(&space), 0) == 0);
        (void)stack_pages(140);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    int status = 0;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && (status & 127) == 11);
    CHECK(stack_pages(180) == 180 * 181 / 2);
    struct rlimit stack = {1024 * 1024, INFINITY_};
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_STACK, P(&stack), 0) == 0);
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_STACK, 0, P(&limit)) == 0);
    CHECK(limit.current == 1024 * 1024);

    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_CPU, 0, P(&limit)) == 0);
    CHECK(limit.current == INFINITY_ && limit.maximum == INFINITY_);
    struct rlimit cpu = {10, 20};
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_CPU, P(&cpu), P(&limit)) == 0);
    CHECK(limit.current == INFINITY_);
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_CPU, 0, P(&limit)) == 0);
    CHECK(limit.current == 10 && limit.maximum == 20);
    struct rlimit inverted = {2, 1};
    CHECK_ERR(SC(SYS_PRLIMIT64, 0, RLIMIT_CPU, P(&inverted), 0), EINVAL);
    cpu.current = INFINITY_;
    cpu.maximum = INFINITY_;
    CHECK(SC(SYS_PRLIMIT64, 0, RLIMIT_CPU, P(&cpu), 0) == 0);
}

static void rusage_checks(void) {
    struct rusage {
        struct timespec utime;
        struct timespec stime;
        long maxrss;
        long rest[13];
    } thread_usage, self_usage, children_usage;
    _Static_assert(sizeof(struct rusage) == 144, "unexpected rusage layout");

    CHECK(SC(SYS_GETRUSAGE, 1, P(&thread_usage)) == 0);
    CHECK(SC(SYS_GETRUSAGE, 0, P(&self_usage)) == 0);
    CHECK(SC(SYS_GETRUSAGE, -1, P(&children_usage)) == 0);
    CHECK_ERR(SC(SYS_GETRUSAGE, 2, P(&thread_usage)), EINVAL);
    CHECK_ERR(SC(SYS_GETRUSAGE, 0, 8), EFAULT);

    CHECK(thread_usage.utime.seconds >= 0 && thread_usage.utime.nanoseconds >= 0 &&
          thread_usage.utime.nanoseconds < 1000000);
    CHECK(self_usage.utime.seconds >= 0 && self_usage.utime.nanoseconds >= 0 &&
          self_usage.utime.nanoseconds < 1000000);
    CHECK(thread_usage.stime.seconds == 0 && thread_usage.stime.nanoseconds == 0);
    CHECK(children_usage.utime.seconds >= 0 && children_usage.stime.seconds == 0);
    CHECK(thread_usage.maxrss > 0 && thread_usage.maxrss == self_usage.maxrss);
    long thread_us = thread_usage.utime.seconds * 1000000L + thread_usage.utime.nanoseconds;
    long self_us = self_usage.utime.seconds * 1000000L + self_usage.utime.nanoseconds;
    CHECK(thread_us <= self_us);
}

int rlimit_main(void) {
    nofile();
    file_size();
    address_space();
    stack_and_cpu();
    rusage_checks();
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);
    return 42;
}
