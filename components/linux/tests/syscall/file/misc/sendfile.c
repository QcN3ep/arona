// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static const char source_path[] = "/var/misc-send-src";
static const char target_path[] = "/var/misc-send-dst";
static const char big_path[] = "/var/misc-send-big";
static unsigned char letters[26];
static unsigned char big[8192];
static unsigned char buffer[8192];
static int pipe_fds[2];

struct in_address {
    unsigned short family;
    unsigned char port[2];
    unsigned char address[4];
    unsigned char zero[8];
};

static void fill(void) {
    for (unsigned index = 0; index < sizeof(letters); ++index) {
        letters[index] = (unsigned char)('a' + index);
    }
    for (unsigned index = 0; index < sizeof(big); ++index) {
        big[index] = (unsigned char)('a' + index % 26);
    }
}

static void transfer_to_file(void) {
    long source = misc_open(source_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(source >= 0);
    CHECK(misc_write_all(source, letters, sizeof(letters)) == (long)sizeof(letters));
    long target = misc_open(target_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(target >= 0);

    // The explicit offset transfers the requested range and advances.
    long offset = 5;
    CHECK(SC(SYS_SENDFILE, target, source, P(&offset), 10) == 10);
    CHECK(offset == 15);
    CHECK(SC(SYS_LSEEK, target, 0, 0) == 0);
    CHECK(misc_read(target, buffer, 10) == 10);
    for (unsigned index = 0; index < 10; ++index) {
        CHECK(buffer[index] == (unsigned char)('f' + index));
    }

    // Reading past the end transfers nothing.
    offset = 1000;
    CHECK(SC(SYS_SENDFILE, target, source, P(&offset), 10) == 0);
    CHECK(offset == 1000);

    // A zero count is a successful no-op and leaves the offset alone.
    offset = 7;
    CHECK(SC(SYS_SENDFILE, target, source, P(&offset), 0) == 0);
    CHECK(offset == 7);

    // Without an offset pointer the source file position advances instead.
    CHECK(SC(SYS_LSEEK, source, 0, 0) == 0);
    CHECK(SC(SYS_FTRUNCATE, target, 0) == 0);
    CHECK(SC(SYS_LSEEK, target, 0, 0) == 0);
    CHECK(SC(SYS_SENDFILE, target, source, 0, 26) == 26);
    CHECK(SC(SYS_LSEEK, source, 0, 1) == 26);
    CHECK(SC(SYS_LSEEK, target, 0, 0) == 0);
    CHECK(misc_read_all(target, buffer, 26) == 26);
    for (unsigned index = 0; index < 26; ++index) {
        CHECK(buffer[index] == letters[index]);
    }

    // Boundary values and unsupported descriptor kinds.
    offset = -1;
    CHECK_ERR(SC(SYS_SENDFILE, target, source, P(&offset), 10), EINVAL);
    CHECK_ERR(SC(SYS_SENDFILE, target, source, 0, -1), EINVAL);
    CHECK_ERR(SC(SYS_SENDFILE, target, 999, 0, 8), EBADF);
    CHECK_ERR(SC(SYS_SENDFILE, 999, source, 0, 8), EBADF);
    long directory = misc_open("/var", O_RDONLY | O_DIRECTORY, 0);
    CHECK(directory >= 0);
    CHECK_ERR(SC(SYS_SENDFILE, target, directory, 0, 8), EINVAL);
    long reader = misc_open(target_path, O_RDONLY, 0);
    CHECK(reader >= 0);
    CHECK_ERR(SC(SYS_SENDFILE, reader, source, 0, 8), EBADF);

    CHECK(misc_close(reader) == 0);
    CHECK(misc_close(directory) == 0);
    CHECK(misc_close(target) == 0);
    CHECK(misc_close(source) == 0);
}

static void copy_file_ranges(void) {
    const long copy_file_range = 285;
    const int exdev = 18;
    const int efbig = 27;
    long source = misc_open(source_path, O_RDWR | O_TRUNC, 0);
    long target = misc_open(target_path, O_RDWR | O_TRUNC, 0);
    CHECK(source >= 0 && target >= 0);
    CHECK(misc_write_all(source, letters, sizeof(letters)) == (long)sizeof(letters));
    CHECK(SC(SYS_LSEEK, source, 12, 0) == 12);
    CHECK(SC(SYS_LSEEK, target, 1, 0) == 1);

    long input = 5, output = 2;
    CHECK(SC(copy_file_range, source, P(&input), target, P(&output), 10, 0) == 10);
    CHECK(input == 15 && output == 12);
    CHECK(SC(SYS_LSEEK, source, 0, 1) == 12);
    CHECK(SC(SYS_LSEEK, target, 0, 1) == 1);
    CHECK(SC(SYS_PREAD64, target, P(buffer), 12, 0) == 12);
    CHECK(buffer[0] == 0 && buffer[1] == 0 && buffer[2] == 'f' && buffer[11] == 'o');

    CHECK(SC(copy_file_range, source, 0, target, 0, 32, 0) == 14);
    CHECK(SC(SYS_LSEEK, source, 0, 1) == 26);
    CHECK(SC(SYS_LSEEK, target, 0, 1) == 15);
    CHECK(SC(copy_file_range, source, 0, target, 0, 1, 0) == 0);

    input = 0;
    output = 1;
    CHECK_ERR(SC(copy_file_range, source, P(&input), source, P(&output), 4, 0), EINVAL);
    CHECK(input == 0 && output == 1);
    output = sizeof(letters);
    CHECK(SC(copy_file_range, source, P(&input), source, P(&output), 4, 0) == 4);
    CHECK(input == 4 && output == sizeof(letters) + 4);
    CHECK(SC(SYS_PREAD64, source, P(buffer), 4, sizeof(letters)) == 4);
    CHECK(buffer[0] == 'a' && buffer[3] == 'd');
    CHECK_ERR(SC(copy_file_range, source, 1, target, 0, 1, 0), EFAULT);
    CHECK_ERR(SC(copy_file_range, source, 0, target, 0, 1, 1), EINVAL);
    CHECK(SC(SYS_FCNTL, target, F_SETFL, O_APPEND) == 0);
    CHECK_ERR(SC(copy_file_range, source, P(&input), target, 0, 1, 0), EBADF);
    CHECK(SC(SYS_FCNTL, target, F_SETFL, 0) == 0);
    output = 0x7fffffffffffffffL;
    CHECK_ERR(SC(copy_file_range, source, P(&input), target, P(&output), 1, 0), efbig);
    long cross = misc_open("/tmp/misc-copy-range", O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(cross >= 0);
    CHECK_ERR(SC(copy_file_range, source, P(&input), cross, 0, 1, 0), exdev);
    CHECK(misc_close(cross) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P("/tmp/misc-copy-range"), 0) == 0);
    CHECK(misc_close(source) == 0 && misc_close(target) == 0);
}

static void check_pipe_bytes(unsigned long length, unsigned long source_offset) {
    CHECK(misc_read(pipe_fds[0], buffer, length) == (long)length);
    for (unsigned long index = 0; index < length; ++index) {
        CHECK(buffer[index] == big[source_offset + index]);
    }
}

static void reader_closes(long source, int explicit_offset);

static void check_pipe_capacity(void) {
    enum { F_GETPIPE_SZ = 1032 };
    long sysctl = misc_open("/proc/sys/fs/pipe-max-size", O_RDONLY, 0);
    CHECK(sysctl >= 0);
    long count = misc_read(sysctl, buffer, 16);
    CHECK(count > 1 && buffer[count - 1] == '\n');
    long limit = 0;
    for (long index = 0; index < count - 1; ++index) {
        CHECK(buffer[index] >= '0' && buffer[index] <= '9');
        limit = limit * 10 + buffer[index] - '0';
    }
    CHECK(limit == 1048576);
    CHECK(misc_close(sysctl) == 0);

    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    CHECK(misc_write_all(pipe_fds[1], big, 4096) == 4096);
    CHECK(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, limit + 1) == limit * 2);
    CHECK(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, 0x80000000L) == 0x80000000L);
    CHECK_ERR(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, 0x80000001L), EINVAL);

    CHECK(SC(SYS_SETRESUID, -1, 1000, -1) == 0);
    CHECK(SC(SYS_FCNTL, pipe_fds[0], F_GETPIPE_SZ) == 0x80000000L);
    CHECK(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, limit * 2) == limit * 2);
    CHECK_ERR(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, limit * 2 + 1), EPERM);
    CHECK(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, 4096) == 4096);
    CHECK_ERR(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, limit + 1), EPERM);
    CHECK_ERR(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, 0x80000000L), EPERM);
    CHECK(SC(SYS_FCNTL, pipe_fds[1], F_GETPIPE_SZ) == 4096);
    CHECK(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, limit) == limit);
    CHECK(SC(SYS_SETRESUID, -1, 0, -1) == 0);
    check_pipe_bytes(4096, 0);
    CHECK(misc_close(pipe_fds[0]) == 0);
    CHECK(misc_close(pipe_fds[1]) == 0);
}

static void transfer_to_pipe(void) {
    long source = misc_open(big_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(source >= 0);
    CHECK(misc_write_all(source, big, sizeof(big)) == (long)sizeof(big));
    CHECK(SC(SYS_LSEEK, source, 0, 0) == 0);
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    CHECK(SC(SYS_FCNTL, pipe_fds[0], F_SETPIPE_SZ, 4096) == 4096);
    CHECK(SC(SYS_FCNTL, pipe_fds[1], F_SETPIPE_SZ, 4096) == 4096);
    CHECK(SC(SYS_FCNTL, pipe_fds[1], F_SETFL, O_NONBLOCK) == 0);

    // A full chunk is transferred, and a larger request reports a short count.
    CHECK(SC(SYS_LSEEK, source, 0, 0) == 0);
    long offset = 0;
    CHECK(SC(SYS_SENDFILE, pipe_fds[1], source, P(&offset), (long)sizeof(big)) == 4096);
    CHECK(offset == 4096);
    check_pipe_bytes(4096, 0);
    CHECK(SC(SYS_SENDFILE, pipe_fds[1], source, P(&offset), (long)sizeof(big) - 4096) == 4096);
    CHECK(offset == 8192);
    check_pipe_bytes(4096, 4096);

    // A full non-blocking pipe reports EAGAIN when nothing was written.
    CHECK(SC(SYS_SENDFILE, pipe_fds[1], source, 0, 4096) == 4096);
    CHECK_ERR(SC(SYS_SENDFILE, pipe_fds[1], source, 0, 4096), EAGAIN);
    check_pipe_bytes(4096, 0);

    // The read end of a pipe is not a destination.
    CHECK_ERR(SC(SYS_SENDFILE, pipe_fds[0], source, 0, 16), EBADF);

    CHECK(misc_close(pipe_fds[0]) == 0);
    CHECK(misc_close(pipe_fds[1]) == 0);
    reader_closes(source, 0);
    reader_closes(source, 1);
    CHECK(misc_close(source) == 0);
}

static void reader_closes(long source, int explicit_offset) {
    // Keep the process alive to inspect the result after the reader closes.
    unsigned long action[4] = {1, 0, 0, 0};
    unsigned long previous[4];
    CHECK(SC(SYS_RT_SIGACTION, 13, P(action), P(previous), 8) == 0);
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    CHECK(SC(SYS_FCNTL, pipe_fds[1], F_SETPIPE_SZ, 4096) == 4096);
    CHECK(SC(SYS_LSEEK, source, explicit_offset ? 123 : 0, 0) >= 0);
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(misc_close(pipe_fds[1]) == 0);
        CHECK(misc_read(pipe_fds[0], buffer, 1) == 1 && buffer[0] == big[0]);
        CHECK(misc_close(pipe_fds[0]) == 0);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    CHECK(misc_close(pipe_fds[0]) == 0);
    long offset = 0;
    long pointer = explicit_offset ? P(&offset) : 0;
    long count = SC(SYS_SENDFILE, pipe_fds[1], source, pointer, sizeof(big));
    CHECK(count >= 4096 && count <= 4097);
    CHECK(SC(SYS_LSEEK, source, 0, 1) == (explicit_offset ? 123 : count));
    CHECK(!explicit_offset || offset == count);
    CHECK_ERR(SC(SYS_SENDFILE, pipe_fds[1], source, pointer, 1), EPIPE);
    CHECK(SC(SYS_LSEEK, source, 0, 1) == (explicit_offset ? 123 : count));
    CHECK(!explicit_offset || offset == count);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    CHECK(misc_close(pipe_fds[1]) == 0);
    CHECK(SC(SYS_RT_SIGACTION, 13, P(previous), 0, 8) == 0);
}

static long prepare_listener(struct in_address *address) {
    long listener = SC(SYS_SOCKET, 2, 1, 0);
    CHECK(listener >= 0);
    struct in_address local = {2, {0, 0}, {127, 0, 0, 1}, {0, 0, 0, 0, 0, 0, 0, 0}};
    CHECK(SC(SYS_BIND, listener, P(&local), sizeof(local)) == 0);
    CHECK(SC(SYS_LISTEN, listener, 1) == 0);
    unsigned length = sizeof(local);
    CHECK(SC(SYS_GETSOCKNAME, listener, P(&local), P(&length)) == 0);
    *address = local;
    return listener;
}

static void transfer_to_socket(void) {
    long source = misc_open(big_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(source >= 0);
    CHECK(misc_write_all(source, letters, sizeof(letters)) == (long)sizeof(letters));
    struct in_address address;
    long listener = prepare_listener(&address);
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        long client = SC(SYS_SOCKET, 2, 1, 0);
        if (client < 0) misc_fail(__LINE__);
        if (SC(SYS_CONNECT, client, P(&address), sizeof(address)) != 0) misc_fail(__LINE__);
        unsigned long total = 0;
        while (total < sizeof(letters)) {
            long count = misc_read(client, buffer + total, sizeof(letters) - total);
            if (count <= 0) misc_fail(__LINE__);
            total += (unsigned long)count;
        }
        for (unsigned index = 0; index < sizeof(letters); ++index) {
            if (buffer[index] != letters[index]) misc_fail(__LINE__);
        }
        if (misc_close(client) != 0) misc_fail(__LINE__);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    long accepted = SC(SYS_ACCEPT, listener, 0, 0);
    CHECK(accepted >= 0);
    CHECK(SC(SYS_LSEEK, source, 0, 0) == 0);
    CHECK(SC(SYS_SENDFILE, accepted, source, 0, (long)sizeof(letters)) == (long)sizeof(letters));
    CHECK(misc_close(accepted) == 0);
    CHECK_ERR(SC(SYS_SENDFILE, accepted, source, 0, 8), EBADF);
    CHECK(misc_close(listener) == 0);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child);
    CHECK(status == 0);
    CHECK(misc_close(source) == 0);
}

static void transfer_to_local_socket(void) {
    long source = misc_open(big_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(source >= 0);
    CHECK(misc_write_all(source, big, sizeof(big)) == (long)sizeof(big));
    CHECK(SC(SYS_LSEEK, source, 0, 0) == 0);
    int peers[2];
    CHECK(SC(SYS_SOCKETPAIR, 1, 1, 0, P(peers)) == 0);
    CHECK(SC(SYS_SENDFILE, peers[0], source, 0, sizeof(letters)) == (long)sizeof(letters));
    CHECK(misc_read_all(peers[1], buffer, sizeof(letters)) == (long)sizeof(letters));
    for (unsigned index = 0; index < sizeof(letters); ++index) {
        CHECK(buffer[index] == letters[index]);
    }
    int capacity = 2304;
    CHECK(SC(SYS_SETSOCKOPT, peers[0], 1, 7, P(&capacity), sizeof(capacity)) == 0);
    CHECK(SC(SYS_FCNTL, peers[0], F_SETFL, O_NONBLOCK) == 0);
    long offset = 0;
    long count = SC(SYS_SENDFILE, peers[0], source, P(&offset), sizeof(big));
    CHECK(count > 0 && count < (long)sizeof(big) && offset == count);
    CHECK_ERR(SC(SYS_SENDFILE, peers[0], source, P(&offset), 1), EAGAIN);
    CHECK(offset == count && SC(SYS_LSEEK, source, 0, 1) == (long)sizeof(letters));
    CHECK(misc_read_all(peers[1], buffer, count) == count);
    for (long index = 0; index < count; ++index) {
        CHECK(buffer[index] == big[index]);
    }
    CHECK(misc_close(peers[0]) == 0 && misc_close(peers[1]) == 0);

    CHECK(SC(SYS_SOCKETPAIR, 1, 2 | O_NONBLOCK, 0, P(peers)) == 0);
    offset = 0;
    CHECK(SC(SYS_SETSOCKOPT, peers[0], 1, 7, P(&capacity), sizeof(capacity)) == 0);
    const int emsgsize = 90;
    CHECK_ERR(SC(SYS_SENDFILE, peers[0], source, P(&offset), sizeof(big)), emsgsize);
    CHECK(offset == 0);
    capacity = sizeof(big);
    CHECK(SC(SYS_SETSOCKOPT, peers[0], 1, 7, P(&capacity), sizeof(capacity)) == 0);
    CHECK(SC(SYS_SENDFILE, peers[0], source, P(&offset), sizeof(big)) == (long)sizeof(big));
    CHECK(offset == (long)sizeof(big) && misc_read(peers[1], buffer, sizeof(buffer)) == offset);
    for (long index = 0; index < offset; ++index) {
        CHECK(buffer[index] == big[index]);
    }
    offset = 4;
    capacity = 2304;
    CHECK(SC(SYS_SETSOCKOPT, peers[0], 1, 7, P(&capacity), sizeof(capacity)) == 0);

    long queued = 0;
    while (SC(SYS_WRITE, peers[0], P("x"), 1) == 1) {
        ++queued;
        CHECK(queued < 512);
    }
    CHECK(queued > 0);
    CHECK_ERR(SC(SYS_SENDFILE, peers[0], source, P(&offset), 1), EAGAIN);
    CHECK(offset == 4);
    CHECK(SC(SYS_FCNTL, peers[0], F_SETFL, 0) == 0);
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        for (long index = 0; index < queued; ++index) {
            CHECK(misc_read(peers[1], buffer, sizeof(buffer)) == 1 && buffer[0] == 'x');
        }
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    CHECK(SC(SYS_SENDFILE, peers[0], source, P(&offset), 1) == 1 && offset == 5);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    CHECK(misc_read(peers[1], buffer, sizeof(buffer)) == 1 && buffer[0] == big[4]);
    CHECK(misc_close(peers[0]) == 0 && misc_close(peers[1]) == 0);
    CHECK(misc_close(source) == 0);
}

static void splice_between_file_and_pipes(void) {
    long file = misc_open(target_path, O_RDWR | O_TRUNC, 0600);
    CHECK(file >= 0);
    CHECK(misc_write_all(file, letters, sizeof(letters)) == (long)sizeof(letters));
    CHECK(SC(SYS_LSEEK, file, 0, 0) == 0);

    int output[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    CHECK(SC(SYS_PIPE2, P(output), 0) == 0);
    CHECK_ERR(SC(SYS_SPLICE, pipe_fds[0], 0, output[1], 0, 1, 2), EAGAIN);

    long offset = 5;
    CHECK_ERR(SC(SYS_SPLICE, file, P(&offset), pipe_fds[1], P(&offset), 8, 0), ESPIPE);
    CHECK(offset == 5);
    CHECK_ERR(SC(SYS_SPLICE, file, P(&offset), pipe_fds[1], 0, 8, 0x10), EINVAL);
    CHECK(offset == 5);
    CHECK(SC(SYS_SPLICE, file, P(&offset), pipe_fds[1], 0, 8, 0) == 8);
    CHECK(offset == 13 && SC(SYS_LSEEK, file, 0, 1) == 0);
    CHECK_ERR(SC(SYS_SPLICE, pipe_fds[0], 0, pipe_fds[1], 0, 8, 0), EINVAL);
    CHECK_ERR(SC(SYS_SPLICE, pipe_fds[1], 0, output[1], 0, 8, 0), EBADF);
    CHECK_ERR(SC(SYS_TEE, pipe_fds[0], pipe_fds[1], 8, 0), EINVAL);
    CHECK_ERR(SC(SYS_TEE, file, output[1], 8, 0), EINVAL);
    CHECK(SC(SYS_TEE, pipe_fds[0], output[1], 3, 0) == 3);
    CHECK(misc_read(output[0], buffer, 3) == 3);
    for (unsigned i = 0; i < 3; ++i) CHECK(buffer[i] == letters[5 + i]);
    CHECK(SC(SYS_SPLICE, pipe_fds[0], 0, output[1], 0, 4, 0) == 4);

    offset = 18;
    CHECK(SC(SYS_FCNTL, file, F_SETFL, O_APPEND) == 0);
    CHECK_ERR(SC(SYS_SPLICE, output[0], 0, file, P(&offset), 4, 0), EINVAL);
    CHECK(offset == 18);
    CHECK(SC(SYS_FCNTL, file, F_SETFL, 0) == 0);
    CHECK_ERR(SC(SYS_SPLICE, output[0], 0, file, 1, 4, 0), EFAULT);
    CHECK(SC(SYS_SPLICE, output[0], 0, file, P(&offset), 4, 0) == 4);
    CHECK(offset == 22 && SC(SYS_LSEEK, file, 0, 1) == 0);

    CHECK(SC(SYS_SPLICE, pipe_fds[0], 0, file, 0, 4, 0) == 4);
    CHECK(SC(SYS_LSEEK, file, 0, 1) == 4);
    CHECK(SC(SYS_LSEEK, file, 0, 0) == 0);
    CHECK(misc_read_all(file, buffer, sizeof(letters)) == (long)sizeof(letters));
    for (unsigned index = 0; index < sizeof(letters); ++index) {
        unsigned source = index < 4 ? index + 9 : index >= 18 && index < 22 ? index - 13 : index;
        CHECK(buffer[index] == letters[source]);
    }

    CHECK(misc_close(pipe_fds[1]) == 0);
    CHECK(SC(SYS_SPLICE, pipe_fds[0], 0, output[1], 0, 1, 0) == 0);
    CHECK(misc_close(pipe_fds[0]) == 0);
    CHECK(misc_close(output[0]) == 0);
    CHECK(misc_close(output[1]) == 0);
    CHECK(misc_close(file) == 0);
}

static void splice_waits_for_pipe_data(void) {
    int output[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    CHECK(SC(SYS_PIPE2, P(output), 0) == 0);
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(misc_close(pipe_fds[0]) == 0);
        const unsigned char value = 'x';
        CHECK(misc_write_all(pipe_fds[1], &value, 1) == 1);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }

    CHECK(misc_close(pipe_fds[1]) == 0);
    CHECK(SC(SYS_SPLICE, pipe_fds[0], 0, output[1], 0, 1, 0) == 1);
    CHECK(misc_read(output[0], buffer, 1) == 1 && buffer[0] == 'x');
    CHECK(misc_close(pipe_fds[0]) == 0);
    CHECK(misc_close(output[0]) == 0);
    CHECK(misc_close(output[1]) == 0);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
}

int sendfile_main(void) {
    fill();
    SC(SYS_UNLINKAT, AT_FDCWD, P(source_path), 0);
    SC(SYS_UNLINKAT, AT_FDCWD, P(target_path), 0);
    SC(SYS_UNLINKAT, AT_FDCWD, P(big_path), 0);
    transfer_to_file();
    copy_file_ranges();
    check_pipe_capacity();
    transfer_to_pipe();
    transfer_to_socket();
    transfer_to_local_socket();
    splice_between_file_and_pipes();
    splice_waits_for_pipe_data();
    return 42;
}
