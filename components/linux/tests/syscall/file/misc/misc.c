// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

extern int access_main(void);
extern int groups_main(void);
extern int chmod_main(void);
extern int chown_main(void);
extern int open_access_main(void);
extern int path_search_main(void);
extern int utimens_main(void);
extern int sync_main(void);
extern int sendfile_main(void);
extern int rlimit_main(void);
extern int console_main(void);
extern int basic_compat_main(void);
extern int text_busy_hold_main(void);
extern int futex_wake_op_main(void);
extern int open_flags_main(void);
extern int epoll_main(void);

void misc_fail(unsigned long line) {
    char text[] = "Fs misc assertion line 0000\n";
    unsigned newline = sizeof(text) - 2;
    for (unsigned index = 1; index <= 4; ++index) {
        text[newline - index] = (char)('0' + line % 10);
        line /= 10;
    }
    SC(SYS_WRITE, 1, P(text), sizeof(text) - 1);
    SC(SYS_EXIT_GROUP, 1);
    for (;;) {}
}

long misc_write_all(long fd, const void *buffer, unsigned long length) {
    const unsigned char *bytes = buffer;
    unsigned long done = 0;
    while (done < length) {
        long count = misc_write(fd, bytes + done, length - done);
        if (count <= 0) return count;
        done += (unsigned long)count;
    }
    return (long)done;
}

long misc_read_all(long fd, void *buffer, unsigned long length) {
    unsigned char *bytes = buffer;
    unsigned long done = 0;
    while (done < length) {
        long count = misc_read(fd, bytes + done, length - done);
        if (count <= 0) return count;
        done += (unsigned long)count;
    }
    return (long)done;
}

long misc_open(const char *path, long flags, long mode) {
    return SC(SYS_OPENAT, AT_FDCWD, P(path), flags, mode);
}

long misc_read(long fd, void *buffer, unsigned long length) {
    return SC(SYS_READ, fd, P(buffer), length);
}

long misc_write(long fd, const void *buffer, unsigned long length) {
    return SC(SYS_WRITE, fd, P(buffer), length);
}

long misc_close(long fd) {
    return SC(SYS_CLOSE, fd);
}

long misc_statx(const char *path, long flags, void *info) {
    return SC(SYS_STATX, AT_FDCWD, P(path), flags, 0x7ff, P(info));
}

long misc_ioctl(long fd, long command, void *argument) {
    return SC(SYS_IOCTL, fd, command, P(argument));
}

static int same(const char *left, const char *right) {
    while (*left != 0 && *left == *right) {
        ++left;
        ++right;
    }
    return *left == *right;
}

int misc_main(const char *mode) {
    if (same(mode, "access")) return access_main();
    if (same(mode, "groups")) return groups_main();
    if (same(mode, "chmod")) return chmod_main();
    if (same(mode, "chown")) return chown_main();
    if (same(mode, "open-access")) return open_access_main();
    if (same(mode, "ok")) return 42;
    if (same(mode, "path-search")) return path_search_main();
    if (same(mode, "utimens")) return utimens_main();
    if (same(mode, "sync")) return sync_main();
    if (same(mode, "sendfile")) return sendfile_main();
    if (same(mode, "rlimit")) return rlimit_main();
    if (same(mode, "console")) return console_main();
    if (same(mode, "basic-compat")) return basic_compat_main();
    if (same(mode, "text-busy-hold")) return text_busy_hold_main();
    if (same(mode, "futex-wake-op")) return futex_wake_op_main();
    if (same(mode, "open-flags")) return open_flags_main();
    if (same(mode, "epoll")) return epoll_main();
    return 1;
}
