// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static const char path[] = "/var/misc-chmod";
static const char link_path[] = "/var/misc-chmod-link";
static const char dir_path[] = "/var/misc-chmod-dir";
static const char tmp_path[] = "/tmp/misc-chmod-tmp";
static const char owned_path[] = "/var/misc-chmod-owned";
static const char owned_dir_path[] = "/var/misc-chmod-dir-owned";

static void remove_path(const char *name, long flags) {
    long result = SC(SYS_UNLINKAT, AT_FDCWD, P(name), flags);
    CHECK(result == 0 || result == -ENOENT);
}

static void check_mode(const char *target, long flags, unsigned short expected) {
    struct statx info;
    CHECK(misc_statx(target, flags, &info) == 0);
    CHECK((info.mode & 07777) == expected);
}

static void test_basic_and_flags(void) {
    static struct statx before, after;
    long fd = misc_open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0);
    CHECK(misc_statx(path, 0, &before) == 0);

    // fchmod masks to 07777 and preserves file type and updates ctime.
    CHECK(SC(SYS_FCHMOD, fd, 0107755) == 0);
    CHECK(misc_statx(path, 0, &after) == 0);
    CHECK((after.mode & 0177777) == 0107755);
    CHECK(after.changed.seconds > 0);

    // fchmodat ignores any fourth argument and follows symbolic links.
    CHECK(SC(SYS_FCHMODAT, AT_FDCWD, P(path), 0640, 0x1234) == 0);
    check_mode(path, 0, 0640);

    long var_dir = misc_open("/var", O_RDONLY | O_DIRECTORY, 0);
    CHECK(var_dir >= 0);
    CHECK(SC(SYS_FCHMODAT, var_dir, P("misc-chmod"), 0644) == 0);
    check_mode(path, 0, 0644);
    CHECK_ERR(SC(SYS_FCHMODAT, fd, P("misc-chmod"), 0600), ENOTDIR);

    CHECK(SC(SYS_SYMLINKAT, P(path), AT_FDCWD, P(link_path)) == 0);
    CHECK(SC(SYS_FCHMODAT, AT_FDCWD, P(link_path), 0604) == 0);
    check_mode(path, 0, 0604);
    CHECK_ERR(SC(SYS_FCHMODAT2, AT_FDCWD, P(link_path), 0600, AT_SYMLINK_NOFOLLOW), EOPNOTSUPP);
    check_mode(path, 0, 0604);
    CHECK(SC(SYS_FCHMODAT2, AT_FDCWD, P(path), 0640, AT_SYMLINK_NOFOLLOW) == 0);
    check_mode(path, 0, 0640);

    // AT_EMPTY_PATH operates on regular, directory, and O_PATH descriptors.
    CHECK(SC(SYS_FCHMODAT2, fd, P(""), 0600, AT_EMPTY_PATH) == 0);
    check_mode(path, 0, 0600);
    long opath_file = misc_open(path, O_PATH, 0);
    CHECK(opath_file >= 0);
    CHECK_ERR(SC(SYS_FCHMOD, opath_file, 0644), EBADF);
    check_mode(path, 0, 0600);
    CHECK(SC(SYS_FCHMODAT2, opath_file, P(""), 0644, AT_EMPTY_PATH) == 0);
    check_mode(path, 0, 0644);
    long opath_link = misc_open(link_path, O_PATH | O_NOFOLLOW, 0);
    CHECK(opath_link >= 0);
    CHECK_ERR(SC(SYS_FCHMODAT2, opath_link, P(""), 0600, AT_EMPTY_PATH), EOPNOTSUPP);
    check_mode(path, 0, 0644);

    // Directories on ext4 and tmpfs accept permission updates.
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(dir_path), 0755) == 0);
    CHECK(SC(SYS_FCHMODAT2, AT_FDCWD, P(dir_path), 02750, 0) == 0);
    check_mode(dir_path, 0, 02750);
    long dir_fd = misc_open(dir_path, O_RDONLY | O_DIRECTORY, 0);
    CHECK(dir_fd >= 0);
    CHECK(SC(SYS_FCHMOD, dir_fd, 0755) == 0);
    check_mode(dir_path, 0, 0755);

    long tmp_fd = misc_open(tmp_path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(tmp_fd >= 0);
    CHECK(SC(SYS_FCHMOD, tmp_fd, 0644) == 0);
    check_mode(tmp_path, 0, 0644);

    CHECK(misc_close(tmp_fd) == 0);
    CHECK(misc_close(dir_fd) == 0);
    CHECK(misc_close(opath_link) == 0);
    CHECK(misc_close(opath_file) == 0);
    CHECK(misc_close(var_dir) == 0);
    CHECK(misc_close(fd) == 0);
}

static void test_credentials(void) {
    CHECK(SC(SYS_SETRESGID, 0, 456, 0) == 0);
    CHECK(SC(SYS_SETRESUID, 0, 123, 0) == 0);

    // Owner outside the file group strips S_ISGID on a regular file, not on a directory.
    CHECK(SC(SYS_FCHMODAT2, AT_FDCWD, P(owned_path), 02755, 0) == 0);
    check_mode(owned_path, 0, 00755);
    CHECK(SC(SYS_FCHMODAT2, AT_FDCWD, P(owned_dir_path), 02755, 0) == 0);
    check_mode(owned_dir_path, 0, 02755);

    // Non-owner is rejected with EPERM and the mode remains intact.
    CHECK_ERR(SC(SYS_FCHMODAT, AT_FDCWD, P(tmp_path), 0777), EPERM);
    check_mode(tmp_path, 0, 0644);
    long tmp_fd = misc_open(tmp_path, O_RDONLY, 0);
    CHECK(tmp_fd >= 0);
    CHECK_ERR(SC(SYS_FCHMOD, tmp_fd, 0777), EPERM);
    check_mode(tmp_path, 0, 0644);
    CHECK(misc_close(tmp_fd) == 0);

    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
    CHECK(SC(SYS_SETRESGID, 0, 0, 0) == 0);
}

static void test_errors(void) {
    int pipe_fds[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    CHECK_ERR(SC(SYS_FCHMOD, pipe_fds[0], 0600), EINVAL);
    CHECK(misc_close(pipe_fds[0]) == 0);
    CHECK(misc_close(pipe_fds[1]) == 0);

    CHECK_ERR(SC(SYS_FCHMOD, 999, 0600), EBADF);
    CHECK_ERR(SC(SYS_FCHMOD, -1, 0600), EBADF);
    CHECK_ERR(SC(SYS_FCHMODAT2, AT_FDCWD, P(path), 0600, 8), EINVAL);
    check_mode(path, 0, 0644);

    CHECK_ERR(SC(SYS_FCHMODAT, AT_FDCWD, P("/var/misc-chmod-missing"), 0600), ENOENT);
    CHECK_ERR(SC(SYS_FCHMODAT, AT_FDCWD, P(""), 0600), ENOENT);
    CHECK_ERR(SC(SYS_FCHMODAT2, AT_FDCWD, P(""), 0600, 0), ENOENT);
    CHECK_ERR(SC(SYS_FCHMODAT2, 999, P(""), 0600, AT_EMPTY_PATH), EBADF);
    CHECK_ERR(SC(SYS_FCHMODAT, AT_FDCWD, 8, 0600), EFAULT);

    // Read-only boot archive and virtual filesystems report EROFS; absent virtual nodes report ENOENT.
    CHECK_ERR(SC(SYS_FCHMODAT, AT_FDCWD, P("/etc/linux-data"), 0600), EROFS);
    CHECK_ERR(SC(SYS_FCHMODAT, AT_FDCWD, P("/proc/version"), 0600), EROFS);
    CHECK_ERR(SC(SYS_FCHMODAT, AT_FDCWD, P("/proc/nonexistent"), 0600), ENOENT);
    long proc_fd = misc_open("/proc/version", O_RDONLY, 0);
    CHECK(proc_fd >= 0);
    CHECK_ERR(SC(SYS_FCHMOD, proc_fd, 0600), EROFS);
    CHECK(misc_close(proc_fd) == 0);
    long opath_proc = misc_open("/proc/version", O_PATH, 0);
    CHECK(opath_proc >= 0);
    CHECK_ERR(SC(SYS_FCHMOD, opath_proc, 0600), EBADF);
    CHECK_ERR(SC(SYS_FCHMODAT2, opath_proc, P(""), 0600, AT_EMPTY_PATH), EROFS);
    CHECK(misc_close(opath_proc) == 0);
}

int chmod_main(void) {
    remove_path(link_path, 0);
    remove_path(dir_path, 0x200);
    remove_path(path, 0);
    remove_path(tmp_path, 0);

    test_basic_and_flags();
    test_credentials();
    test_errors();

    remove_path(link_path, 0);
    remove_path(dir_path, 0x200);
    remove_path(path, 0);
    remove_path(tmp_path, 0);
    remove_path(owned_path, 0);
    remove_path(owned_dir_path, 0x200);
    return 42;
}
