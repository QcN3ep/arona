// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static const char path[] = "/var/misc-chmod";
static const char link_path[] = "/var/misc-chmod-link";
static const char dir_path[] = "/var/misc-chmod-dir";
static const char tmp_path[] = "/tmp/misc-chmod-tmp";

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

static void check_created(const char *target, unsigned short mode) {
    struct statx info;
    CHECK(misc_statx(target, 0, &info) == 0);
    CHECK(info.uid == 123);
    CHECK(info.gid == 777);
    CHECK((info.mode & 07777) == mode);
}

static void test_credentials(const char *parent, const char *file, const char *directory) {
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(parent), 0755) == 0);
    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(parent), 0, 777, 0) == 0);
    CHECK(SC(SYS_FCHMODAT, AT_FDCWD, P(parent), 02777) == 0);

    CHECK(SC(SYS_SETRESGID, 0, 456, 0) == 0);
    CHECK(SC(SYS_SETRESUID, 0, 123, 0) == 0);
    long saved_umask = SC(SYS_UMASK, 0022);

    long fd = misc_open(file, O_CREAT | O_EXCL | O_RDWR, 02777);
    CHECK(fd >= 0);
    CHECK(misc_close(fd) == 0);
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(directory), 0777) == 0);
    check_created(file, 00755);
    check_created(directory, 02755);

    // An owner outside the inode group cannot set S_ISGID on either inode type.
    CHECK(SC(SYS_FCHMODAT2, AT_FDCWD, P(file), 02755, 0) == 0);
    check_created(file, 00755);
    CHECK(SC(SYS_FCHMODAT2, AT_FDCWD, P(directory), 02755, 0) == 0);
    check_created(directory, 00755);

    // Opening an existing inode with O_CREAT leaves its attributes intact.
    fd = misc_open(tmp_path, O_RDONLY | O_CREAT, 0777);
    CHECK(fd >= 0);
    CHECK_ERR(SC(SYS_FCHMODAT, AT_FDCWD, P(tmp_path), 0777), EPERM);
    CHECK_ERR(SC(SYS_FCHMOD, fd, 0777), EPERM);
    check_mode(tmp_path, 0, 0644);
    CHECK(misc_close(fd) == 0);

    CHECK(SC(SYS_UMASK, saved_umask) == 0022);
    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
    CHECK(SC(SYS_SETRESGID, 0, 0, 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(file), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(directory), 0x200) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(parent), 0x200) == 0);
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
    test_basic_and_flags();
    test_credentials("/var/misc-chmod-owned", "/var/misc-chmod-owned/file",
                     "/var/misc-chmod-owned/dir");
    test_credentials("/tmp/misc-chmod-owned", "/tmp/misc-chmod-owned/file",
                     "/tmp/misc-chmod-owned/dir");
    test_errors();

    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(link_path), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(dir_path), 0x200) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(path), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(tmp_path), 0) == 0);
    return 42;
}
