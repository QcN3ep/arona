// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static const char file_path[] = "/var/misc-open-flags";
static const char link_path[] = "/var/misc-open-flags-link";
static const char sync_path[] = "/var/misc-open-flags-sync";
static unsigned char dir_buf[1024];

static void cleanup_paths(void) {
    long r1 = SC(SYS_UNLINKAT, AT_FDCWD, P(file_path), 0);
    CHECK(r1 == 0 || r1 == -ENOENT);
    long r2 = SC(SYS_UNLINKAT, AT_FDCWD, P(link_path), 0);
    CHECK(r2 == 0 || r2 == -ENOENT);
    long r3 = SC(SYS_UNLINKAT, AT_FDCWD, P(sync_path), 0);
    CHECK(r3 == 0 || r3 == -ENOENT);
}

static int starts_with(const char *text, const char *prefix) {
    while (*prefix != 0) {
        if (*text != *prefix) {
            return 0;
        }
        ++text;
        ++prefix;
    }
    return 1;
}

static void check_no_tmp_entries(long dirfd) {
    CHECK(SC(SYS_LSEEK, dirfd, 0, 0) == 0);
    for (;;) {
        long count = SC(SYS_GETDENTS64, dirfd, P(dir_buf), sizeof(dir_buf));
        CHECK(count >= 0);
        if (count == 0) {
            break;
        }
        long offset = 0;
        while (offset < count) {
            unsigned short reclen = (unsigned short)(dir_buf[offset + 16] | (dir_buf[offset + 17] << 8));
            CHECK(reclen >= 24 && offset + reclen <= count);
            const char *name = (const char *)(dir_buf + offset + 19);
            CHECK(!starts_with(name, ".arona-tmp-"));
            offset += reclen;
        }
    }
}

static void test_tmpfile(void) {
    static struct stat info;
    char buf[16];

    long dirfd = misc_open("/var", O_RDONLY | O_DIRECTORY, 0);
    CHECK(dirfd >= 0);

    // O_TMPFILE | O_RDWR creates an anonymous unlinked file and respects umask.
    long old_umask = SC(SYS_UMASK, 0077);
    CHECK(old_umask >= 0);
    long fd = misc_open("/var", O_TMPFILE | O_RDWR, 0666);
    CHECK(fd >= 0);
    CHECK(SC(SYS_UMASK, old_umask) == 0077);

    long fl = SC(SYS_FCNTL, fd, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_TMPFILE) == O_TMPFILE && (fl & 3) == O_RDWR);

    CHECK(misc_write_all(fd, "tmpdata", 7) == 7);
    CHECK(SC(SYS_LSEEK, fd, 0, 0) == 0);
    CHECK(misc_read(fd, buf, 7) == 7);
    CHECK(buf[0] == 't' && buf[6] == 'a');

    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0);
    CHECK((info.mode & 0170777) == 0100600);
    CHECK(info.links == 0);
    CHECK(info.size == 7);
    check_no_tmp_entries(dirfd);
    CHECK(misc_close(fd) == 0);

    // O_TMPFILE | O_WRONLY and O_TMPFILE | O_RDWR | O_EXCL via dirfd + "." and symlink.
    fd = SC(SYS_OPENAT, dirfd, P("."), O_TMPFILE | O_WRONLY, 0600);
    CHECK(fd >= 0);
    fl = SC(SYS_FCNTL, fd, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_TMPFILE) == O_TMPFILE && (fl & 3) == O_WRONLY);
    CHECK(misc_write_all(fd, "wronly", 6) == 6);
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0);
    CHECK(info.links == 0 && info.size == 6);
    CHECK(misc_close(fd) == 0);

    fd = misc_open("/var", O_TMPFILE | O_RDWR | O_EXCL, 0600);
    CHECK(fd >= 0);
    fl = SC(SYS_FCNTL, fd, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_TMPFILE) == O_TMPFILE && (fl & O_EXCL) == 0);
    CHECK(misc_close(fd) == 0);

    CHECK(SC(SYS_SYMLINKAT, P("/var"), AT_FDCWD, P(link_path)) == 0);
    fd = misc_open(link_path, O_TMPFILE | O_RDWR, 0600);
    CHECK(fd >= 0);
    CHECK(misc_write_all(fd, "sym", 3) == 3);
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0);
    CHECK(info.links == 0 && info.size == 3);
    CHECK(misc_close(fd) == 0);
    CHECK_ERR(misc_open(link_path, O_TMPFILE | O_RDWR | O_NOFOLLOW, 0600), ELOOP);

    // Error paths for O_TMPFILE.
    long reg = misc_open(file_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(reg >= 0);
    CHECK(misc_close(reg) == 0);

    CHECK_ERR(misc_open("/var", O_TMPFILE | O_RDONLY, 0600), EINVAL);
    CHECK_ERR(misc_open("/var", O_TMPFILE | O_RDWR | O_CREAT, 0600), EINVAL);
    CHECK_ERR(misc_open("/var", 0x400000 | O_RDWR, 0600), EINVAL);
    CHECK_ERR(misc_open(file_path, O_TMPFILE | O_RDWR, 0600), ENOTDIR);
    CHECK_ERR(misc_open("/proc", O_TMPFILE | O_RDWR, 0600), EOPNOTSUPP);
    CHECK_ERR(misc_open("/var/misc-open-flags-missing", O_TMPFILE | O_RDWR, 0600), ENOENT);
    CHECK(misc_close(dirfd) == 0);
}

static void test_async(void) {
    long reg = misc_open(file_path, O_RDWR | O_ASYNC, 0);
    CHECK(reg >= 0);
    long fl = SC(SYS_FCNTL, reg, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_ASYNC) != 0);
    CHECK(SC(SYS_FCNTL, reg, F_SETFL, fl & ~O_ASYNC) == 0);
    fl = SC(SYS_FCNTL, reg, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_ASYNC) == 0);
    CHECK(SC(SYS_FCNTL, reg, F_SETFL, fl | O_ASYNC) == 0);
    fl = SC(SYS_FCNTL, reg, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_ASYNC) != 0);
    CHECK(misc_close(reg) == 0);

    long null_fd = misc_open("/dev/null", O_RDWR | O_ASYNC, 0);
    CHECK(null_fd >= 0);
    fl = SC(SYS_FCNTL, null_fd, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_ASYNC) != 0);
    CHECK(SC(SYS_FCNTL, null_fd, F_SETFL, fl & ~O_ASYNC) == 0);
    fl = SC(SYS_FCNTL, null_fd, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_ASYNC) == 0);
    CHECK(SC(SYS_FCNTL, null_fd, F_SETFL, fl | O_ASYNC) == 0);
    fl = SC(SYS_FCNTL, null_fd, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_ASYNC) != 0);
    CHECK(misc_close(null_fd) == 0);
}

static void test_sync(void) {
    char buf[8];
    long fd = misc_open(sync_path, O_SYNC | O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0);
    long fl = SC(SYS_FCNTL, fd, F_GETFL, 0);
    CHECK(fl >= 0 && (fl & O_SYNC) == O_SYNC);
    CHECK(misc_write_all(fd, "synced", 6) == 6);
    CHECK(SC(SYS_LSEEK, fd, 0, 0) == 0);
    CHECK(misc_read(fd, buf, 6) == 6);
    CHECK(buf[0] == 's' && buf[5] == 'd');
    CHECK(misc_close(fd) == 0);
}

int open_flags_main(void) {
    cleanup_paths();
    test_tmpfile();
    test_async();
    test_sync();
    cleanup_paths();
    return 42;
}
