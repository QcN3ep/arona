// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static const char path[] = "/var/misc-sync";
static unsigned char payload[131072];
static unsigned char buffer[131072];

static void fill(void) {
    for (unsigned index = 0; index < sizeof(payload); ++index) {
        payload[index] = (unsigned char)('a' + (index * 7 + index / 251) % 26);
    }
}

static void check_partial_io(long descriptor) {
    long arena = SC(SYS_MMAP, 0, 8192, 3, 0x22, -1, 0);
    CHECK(arena > 0);
    CHECK(SC(SYS_MUNMAP, arena + 4096, 4096) == 0);
    unsigned char *bytes = (unsigned char *)arena;
    for (unsigned index = 0; index < 4096; ++index) bytes[index] = (unsigned char)index;
    // Keep both file blocks mapped before crossing a guest fault and a file window boundary.
    CHECK(SC(SYS_LSEEK, descriptor, 0, 0) == 0);
    CHECK(misc_write(descriptor, payload, 80000) == 80000);
    CHECK(SC(SYS_LSEEK, descriptor, 65536 - 2048, 0) == 65536 - 2048);
    struct iovec vectors[2] = {{bytes, 2048}, {bytes + 4096, 2048}};
    CHECK(SC(SYS_WRITEV, descriptor, P(vectors), 2) == 2048);
    CHECK(SC(SYS_LSEEK, descriptor, 0, 1) == 65536);
    CHECK(SC(SYS_LSEEK, descriptor, 65536 - 2048, 0) == 65536 - 2048);
    CHECK(SC(SYS_READV, descriptor, P(vectors), 2) == 2048);
    CHECK(SC(SYS_LSEEK, descriptor, 0, 1) == 65536);
    CHECK_ERR(misc_read(descriptor, bytes + 4096, 1), EFAULT);
    CHECK(SC(SYS_LSEEK, descriptor, 0, 1) == 65536);
    CHECK(SC(SYS_LSEEK, descriptor, 80000, 0) == 80000);
    CHECK(misc_write(descriptor, bytes, 8192) == 4096);
    CHECK(SC(SYS_LSEEK, descriptor, 0, 2) == 84096);
    CHECK_ERR(misc_write(descriptor, bytes + 4096, 1), EFAULT);
    CHECK(SC(SYS_LSEEK, descriptor, 0, 2) == 84096);
    CHECK(SC(SYS_MUNMAP, arena, 4096) == 0);
}

static void check_streaming_io(void) {
    long null_fd = misc_open("/dev/null", O_WRONLY, 0);
    CHECK(null_fd >= 0);
    CHECK(misc_write(null_fd, payload, sizeof(payload)) == (long)sizeof(payload));
    CHECK(misc_close(null_fd) == 0);

    for (unsigned index = 0; index < sizeof(buffer); ++index) {
        buffer[index] = 0x5a;
    }
    long zero_fd = misc_open("/dev/zero", O_RDONLY, 0);
    CHECK(zero_fd >= 0);
    CHECK(misc_read(zero_fd, buffer, sizeof(buffer)) == (long)sizeof(buffer));
    for (unsigned index = 0; index < sizeof(buffer); ++index) {
        CHECK(buffer[index] == 0);
    }
    CHECK(misc_close(zero_fd) == 0);

    long descriptor = misc_open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(descriptor >= 0);
    struct iovec out_vecs[2] = {
        {payload, 70000},
        {payload + 70000, 10000},
    };
    CHECK(SC(SYS_WRITEV, descriptor, P(out_vecs), 2) == 80000);
    CHECK(SC(SYS_LSEEK, descriptor, 0, 0) == 0);
    struct iovec in_vecs[2] = {
        {buffer, 10000},
        {buffer + 10000, 70000},
    };
    CHECK(SC(SYS_READV, descriptor, P(in_vecs), 2) == 80000);
    for (unsigned index = 0; index < 80000; ++index) {
        CHECK(buffer[index] == payload[index]);
    }
    check_partial_io(descriptor);
    CHECK(misc_close(descriptor) == 0);

    int fds[2];
    CHECK(SC(SYS_PIPE2, P(fds), 0) == 0);
    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(misc_close(fds[0]) == 0);
        CHECK(misc_write(fds[1], payload, sizeof(payload)) == (long)sizeof(payload));
        CHECK(misc_close(fds[1]) == 0);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    CHECK(misc_close(fds[1]) == 0);
    for (unsigned index = 0; index < sizeof(buffer); ++index) {
        buffer[index] = 0;
    }
    CHECK(misc_read_all(fds[0], buffer, sizeof(buffer)) == (long)sizeof(buffer));
    CHECK(misc_read(fds[0], buffer, 1) == 0);
    CHECK(misc_close(fds[0]) == 0);
    int status = 0;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child);
    CHECK(status == 0);
    for (unsigned index = 0; index < sizeof(buffer); ++index) {
        CHECK(buffer[index] == payload[index]);
    }
}

int sync_main(void) {
    fill();
    // A clean tree still succeeds.
    CHECK(SC(SYS_SYNC) == 0);

    long descriptor = misc_open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(descriptor >= 0);
    CHECK(misc_write(descriptor, payload, sizeof(payload)) == (long)sizeof(payload));
    CHECK(SC(SYS_SYNC) == 0);
    CHECK(misc_close(descriptor) == 0);

    // The flushed contents are readable through a single full-length read.
    descriptor = misc_open(path, O_RDONLY, 0);
    CHECK(descriptor >= 0);
    CHECK(misc_read(descriptor, buffer, sizeof(buffer)) == (long)sizeof(buffer));
    for (unsigned index = 0; index < sizeof(buffer); ++index) {
        CHECK(buffer[index] == payload[index]);
    }
    CHECK(misc_read(descriptor, buffer, 1) == 0);
    CHECK(misc_close(descriptor) == 0);

    check_streaming_io();

    // Truncation and unlinking are flushed by the same call.
    descriptor = misc_open(path, O_RDWR, 0);
    CHECK(descriptor >= 0);
    CHECK(SC(SYS_FTRUNCATE, descriptor, 512) == 0);
    CHECK(SC(SYS_SYNC) == 0);
    static struct statx info;
    CHECK(misc_statx(path, 0, &info) == 0);
    CHECK(info.size == 512);
    CHECK(misc_close(descriptor) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);
    CHECK(SC(SYS_SYNC) == 0);

    // Repeated calls stay successful.
    CHECK(SC(SYS_SYNC) == 0);
    CHECK(SC(SYS_SYNC) == 0);
    return 42;
}
