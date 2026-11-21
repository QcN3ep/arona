// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static const char path[] = "/var/misc-chown";
static const char link_path[] = "/var/misc-chown-link";
static const char dir_path[] = "/var/misc-chown-dir";
static const char tmp_path[] = "/tmp/misc-chown-tmp";
static const char suid1_path[] = "/var/misc-chown-suid1";
static const char suid2_path[] = "/var/misc-chown-suid2";
static const char nosuid_path[] = "/var/misc-chown-nosuid";

static void remove_path(const char *name, long flags) {
    long result = SC(SYS_UNLINKAT, AT_FDCWD, P(name), flags);
    CHECK(result == 0 || result == -ENOENT);
}

static void check_owner(const char *target, long flags, unsigned uid, unsigned gid, unsigned mode) {
    struct statx info;
    CHECK(misc_statx(target, flags, &info) == 0);
    CHECK(info.uid == uid && info.gid == gid);
    if (mode != (unsigned)-1) {
        CHECK((info.mode & 07777) == mode);
    }
}

static void test_basic_and_symlinks(void) {
    long fd = misc_open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    CHECK(fd >= 0);

    // Root updates uid, gid, or leaves -1 untouched.
    CHECK(SC(SYS_FCHOWN, fd, 100, (unsigned)-1) == 0);
    check_owner(path, 0, 100, 0, 0644);
    CHECK(SC(SYS_FCHOWN, fd, (unsigned)-1, 200) == 0);
    check_owner(path, 0, 100, 200, 0644);
    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(path), 10, 20, 0) == 0);
    check_owner(path, 0, 10, 20, 0644);

    long var_dir = misc_open("/var", O_RDONLY | O_DIRECTORY, 0);
    CHECK(var_dir >= 0);
    CHECK(SC(SYS_FCHOWNAT, var_dir, P("misc-chown"), 30, 40, 0) == 0);
    check_owner(path, 0, 30, 40, 0644);

    // AT_SYMLINK_NOFOLLOW changes the symlink itself; without it the target changes.
    CHECK(SC(SYS_SYMLINKAT, P(path), AT_FDCWD, P(link_path)) == 0);
    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(link_path), 300, 400, AT_SYMLINK_NOFOLLOW) == 0);
    check_owner(link_path, AT_SYMLINK_NOFOLLOW, 300, 400, (unsigned)-1);
    check_owner(path, 0, 30, 40, 0644);

    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(link_path), 500, 600, 0) == 0);
    check_owner(link_path, AT_SYMLINK_NOFOLLOW, 300, 400, (unsigned)-1);
    check_owner(path, 0, 500, 600, 0644);

    long opath_link = misc_open(link_path, O_PATH | O_NOFOLLOW, 0);
    CHECK(opath_link >= 0);
    CHECK_ERR(SC(SYS_FCHOWN, opath_link, 1, 1), EBADF);
    check_owner(link_path, AT_SYMLINK_NOFOLLOW, 300, 400, (unsigned)-1);
    CHECK(SC(SYS_FCHOWNAT, opath_link, P(""), 700, 800, AT_EMPTY_PATH) == 0);
    check_owner(link_path, AT_SYMLINK_NOFOLLOW, 700, 800, (unsigned)-1);

    long opath_file = misc_open(path, O_PATH, 0);
    CHECK(opath_file >= 0);
    CHECK(SC(SYS_FCHOWNAT, opath_file, P(""), 10, 20, AT_EMPTY_PATH) == 0);
    check_owner(path, 0, 10, 20, 0644);

    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(dir_path), 0755) == 0);
    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(dir_path), 11, 22, 0) == 0);
    check_owner(dir_path, 0, 11, 22, 0755);

    long tmp_fd = misc_open(tmp_path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    CHECK(tmp_fd >= 0);
    CHECK(SC(SYS_FCHOWN, tmp_fd, 33, 44) == 0);
    check_owner(tmp_path, 0, 33, 44, 0644);

    CHECK(misc_close(tmp_fd) == 0);
    CHECK(misc_close(opath_file) == 0);
    CHECK(misc_close(opath_link) == 0);
    CHECK(misc_close(var_dir) == 0);
    CHECK(misc_close(fd) == 0);
}

static void test_special_bits_and_credentials(void) {
    // Clearing S_ISUID / S_ISGID depends on execute bits when owner or group changes.
    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(suid1_path), (unsigned)-1, (unsigned)-1, 0) == 0);
    check_owner(suid1_path, 0, 10, 20, 06755);
    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(suid1_path), 11, 21, 0) == 0);
    check_owner(suid1_path, 0, 11, 21, 00755);

    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(suid2_path), 12, 22, 0) == 0);
    check_owner(suid2_path, 0, 12, 22, 02744);

    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(nosuid_path), 123, 777, 0) == 0);
    check_owner(nosuid_path, 0, 123, 777, 06644);

    // Unprivileged owner may only change group to own egid and cannot change uid.
    CHECK(SC(SYS_SETRESGID, 0, 456, 0) == 0);
    CHECK(SC(SYS_SETRESUID, 0, 123, 0) == 0);
    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, P(nosuid_path), 124, (unsigned)-1, 0), EPERM);
    check_owner(nosuid_path, 0, 123, 777, 06644);
    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, P(nosuid_path), 123, 888, 0), EPERM);
    check_owner(nosuid_path, 0, 123, 777, 06644);
    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(nosuid_path), 123, 456, 0) == 0);
    check_owner(nosuid_path, 0, 123, 456, 06644);

    // Non-owner cannot change uid or gid, while (-1, -1) remains a no-op.
    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, P(tmp_path), 123, 456, 0), EPERM);
    check_owner(tmp_path, 0, 33, 44, 0644);
    CHECK(SC(SYS_FCHOWNAT, AT_FDCWD, P(tmp_path), (unsigned)-1, (unsigned)-1, 0) == 0);
    check_owner(tmp_path, 0, 33, 44, 0644);

    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
    CHECK(SC(SYS_SETRESGID, 0, 0, 0) == 0);
}

static void test_errors(void) {
    int pipe_fds[2];
    CHECK(SC(SYS_PIPE2, P(pipe_fds), 0) == 0);
    CHECK_ERR(SC(SYS_FCHOWN, pipe_fds[0], 0, 0), EINVAL);
    CHECK(misc_close(pipe_fds[0]) == 0);
    CHECK(misc_close(pipe_fds[1]) == 0);

    CHECK_ERR(SC(SYS_FCHOWN, 999, 0, 0), EBADF);
    CHECK_ERR(SC(SYS_FCHOWN, -1, 0, 0), EBADF);
    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, P(path), 0, 0, 8), EINVAL);
    check_owner(path, 0, 10, 20, 0644);

    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, P("/var/misc-chown-missing"), 0, 0, 0), ENOENT);
    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, P(""), 0, 0, 0), ENOENT);
    CHECK_ERR(SC(SYS_FCHOWNAT, 999, P(""), 0, 0, AT_EMPTY_PATH), EBADF);
    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, 8, 0, 0, 0), EFAULT);

    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, P("/etc/linux-data"), 0, 0, 0), EROFS);
    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, P("/proc/version"), 0, 0, 0), EROFS);
    CHECK_ERR(SC(SYS_FCHOWNAT, AT_FDCWD, P("/proc/nonexistent"), 0, 0, 0), ENOENT);
}

int chown_main(void) {
    remove_path(link_path, 0);
    remove_path(dir_path, 0x200);
    remove_path(path, 0);
    remove_path(tmp_path, 0);

    test_basic_and_symlinks();
    test_special_bits_and_credentials();
    test_errors();

    remove_path(link_path, 0);
    remove_path(dir_path, 0x200);
    remove_path(path, 0);
    remove_path(tmp_path, 0);
    remove_path(suid1_path, 0);
    remove_path(suid2_path, 0);
    remove_path(nosuid_path, 0);
    return 42;
}
