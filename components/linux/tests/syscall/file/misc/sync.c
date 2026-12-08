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

static void check_readahead(long fd) {
    CHECK(SC(SYS_LSEEK, fd, 4094, 0) == 4094);
    CHECK(SC(SYS_READAHEAD, fd, 4095, 8192) == 0);
    CHECK(SC(SYS_READAHEAD, fd, sizeof(payload), 0) == 0);
    CHECK_ERR(SC(SYS_READAHEAD, fd, 0, -1), EINVAL);
    CHECK(SC(SYS_LSEEK, fd, 0, 1) == 4094);
    CHECK(misc_read(fd, buffer, 4) == 4);
    for (unsigned i = 0; i < 4; ++i) CHECK(buffer[i] == payload[4094 + i]);
    CHECK(SC(SYS_LSEEK, fd, 0, 0) == 0);

    long other = misc_open(path, O_WRONLY, 0);
    CHECK(other >= 0);
    CHECK_ERR(SC(SYS_READAHEAD, other, 0, 1), EBADF);
    CHECK(misc_close(other) == 0);
    CHECK_ERR(SC(SYS_READAHEAD, other, 0, 1), EBADF);
    other = misc_open(path, O_PATH, 0);
    CHECK(other >= 0);
    CHECK_ERR(SC(SYS_READAHEAD, other, 0, 1), EBADF);
    CHECK(misc_close(other) == 0);
    other = misc_open("/var", O_RDONLY | O_DIRECTORY, 0);
    CHECK(other >= 0);
    CHECK_ERR(SC(SYS_READAHEAD, other, 0, 1), EINVAL);
    CHECK(misc_close(other) == 0);
}

static void check_sync_file_range(long writer) {
    enum { WAIT_BEFORE = 1, WRITE = 2, WAIT_AFTER = 4 };
    long reader = misc_open(path, O_RDONLY, 0);
    CHECK(reader >= 0);
    CHECK(SC(SYS_LSEEK, reader, 8191, 0) == 8191);
    CHECK(SC(SYS_SYNC_FILE_RANGE, reader, 0, 0, 0) == 0);
    CHECK(SC(SYS_SYNC_FILE_RANGE, reader, 4095, 8192, WAIT_BEFORE) == 0);
    CHECK(SC(SYS_SYNC_FILE_RANGE, reader, 4095, 8192, WRITE) == 0);
    CHECK(SC(SYS_SYNC_FILE_RANGE, reader, 4095, 8192, WAIT_AFTER) == 0);
    CHECK(SC(SYS_SYNC_FILE_RANGE, reader, 65537, 0, WAIT_BEFORE | WRITE | WAIT_AFTER) == 0);
    CHECK(SC(SYS_SYNC_FILE_RANGE, reader, sizeof(payload) + 1, 0, WRITE) == 0);
    CHECK_ERR(SC(SYS_SYNC_FILE_RANGE, reader, -1, 1, WRITE), EINVAL);
    CHECK_ERR(SC(SYS_SYNC_FILE_RANGE, reader, 0, -1, WRITE), EINVAL);
    CHECK_ERR(SC(SYS_SYNC_FILE_RANGE, reader, 0x7fffffffffffffffL, 1, WRITE), EINVAL);
    CHECK_ERR(SC(SYS_SYNC_FILE_RANGE, reader, 0, 1, 8), EINVAL);
    CHECK(SC(SYS_LSEEK, reader, 0, 1) == 8191);
    CHECK(misc_read(reader, buffer, 2) == 2);
    CHECK(buffer[0] == payload[8191] && buffer[1] == payload[8192]);
    CHECK(SC(SYS_LSEEK, writer, 0, 1) == (long)sizeof(payload));
    CHECK(misc_close(reader) == 0);
    CHECK_ERR(SC(SYS_SYNC_FILE_RANGE, reader, 0, 1, WRITE), EBADF);

    long other = misc_open(path, O_PATH, 0);
    CHECK(other >= 0);
    CHECK_ERR(SC(SYS_SYNC_FILE_RANGE, other, 0, 1, WRITE), EBADF);
    CHECK(misc_close(other) == 0);
    other = misc_open("/var", O_RDONLY | O_DIRECTORY, 0);
    CHECK(other >= 0);
    CHECK(SC(SYS_SYNC_FILE_RANGE, other, 0, 0, WRITE) == 0);
    CHECK(misc_close(other) == 0);
    other = misc_open("/dev/null", O_RDONLY, 0);
    CHECK(other >= 0);
    CHECK_ERR(SC(SYS_SYNC_FILE_RANGE, other, 0, 1, WRITE), ESPIPE);
    CHECK(misc_close(other) == 0);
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

static void vector_positions(void) {
    enum { RWF_DSYNC = 2, RWF_APPEND = 16, RWF_NOAPPEND = 32 };
    long fd = misc_open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0);
    struct iovec data[] = {{(void *)"ab", 2}, {(void *)"c", 1}};
    struct iovec readback = {buffer, 6};
    CHECK(SC(SYS_PWRITEV2, fd, P(data), 2, -1, 0, 0) == 3);
    CHECK(SC(SYS_PWRITEV2, fd, P(data), 2, 0, 0, RWF_APPEND) == 3);
    CHECK(SC(SYS_LSEEK, fd, 0, 1) == 3);
    CHECK(SC(SYS_FCNTL, fd, 4, O_APPEND) == 0);
    data[0].base = (void *)"xy";
    CHECK(SC(SYS_PWRITEV2, fd, P(data), 1, 0, 0, RWF_NOAPPEND | RWF_DSYNC) == 2);
    CHECK((SC(SYS_FCNTL, fd, 3, 0) & O_APPEND) != 0);
    CHECK_ERR(SC(SYS_PWRITEV2, fd, P(data), 1, 0, 0, RWF_APPEND | RWF_NOAPPEND), EINVAL);
    CHECK_ERR(SC(SYS_PREADV2, fd, P(&readback), 1, 0, 0, -1), EOPNOTSUPP);
    CHECK(SC(SYS_PREADV2, fd, P(&readback), 1, 0, 0, 0) == 6);
    for (unsigned i = 0; i < 6; ++i) CHECK(buffer[i] == "xycabc"[i]);
    CHECK(SC(SYS_LSEEK, fd, 0, 1) == 3);
    CHECK(SC(SYS_PREADV2, fd, P(&readback), 1, -1, 0, 0) == 3);
    CHECK(SC(SYS_LSEEK, fd, 0, 1) == 6);
    CHECK(misc_close(fd) == 0);
}

static void check_streaming_io(void) {
    long null_fd = misc_open("/dev/null", O_WRONLY, 0);
    CHECK(null_fd >= 0);
    CHECK(misc_write(null_fd, payload, sizeof(payload)) == (long)sizeof(payload));
    CHECK(misc_close(null_fd) == 0);

    for (unsigned index = 0; index < sizeof(buffer); ++index) {
        buffer[index] = 0x5a;
    }
    long full_fd = misc_open("/dev/full", O_RDWR, 0);
    CHECK(full_fd >= 0);
    struct stat info;
    CHECK(SC(SYS_FSTAT, full_fd, P(&info)) == 0 && info.special == 0x107);
    CHECK_ERR(misc_write(full_fd, payload, 1), ENOSPC);
    CHECK(misc_read(full_fd, buffer, 1) == 1 && buffer[0] == 0);
    int ends[2];
    CHECK(SC(SYS_PIPE2, P(ends), 0) == 0);
    long offset = 17;
    buffer[0] = 0x5a;
    CHECK(SC(SYS_SPLICE, full_fd, P(&offset), ends[1], 0, 1, 0) == 1 && offset == 17);
    CHECK(misc_read(ends[0], buffer, 1) == 1 && buffer[0] == 0);
    CHECK(misc_close(ends[0]) == 0 && misc_close(ends[1]) == 0);
    CHECK(misc_close(full_fd) == 0);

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
    CHECK_ERR(SC(SYS_READAHEAD, fds[0], 0, 1), EINVAL);
    CHECK_ERR(SC(SYS_PWRITEV2, fds[0], P(out_vecs), 2, 0, 0, 0), ESPIPE);
    CHECK_ERR(SC(SYS_PREADV2, fds[1], P(in_vecs), 2, 0, 0, 0), ESPIPE);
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
    vector_positions();

    long descriptor = misc_open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(descriptor >= 0);
    CHECK(misc_write(descriptor, payload, sizeof(payload)) == (long)sizeof(payload));
    check_sync_file_range(descriptor);
    CHECK(SC(SYS_SYNC) == 0);
    CHECK(misc_close(descriptor) == 0);

    // The flushed contents are readable through a single full-length read.
    descriptor = misc_open(path, O_RDONLY, 0);
    CHECK(descriptor >= 0);
    check_readahead(descriptor);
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
