// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static void check_root_opens(void) {
    long fd = misc_open("/var/misc-none", O_RDONLY, 0);
    CHECK(fd >= 0);
    CHECK(misc_close(fd) == 0);

    fd = misc_open("/var/misc-dir-root", O_RDONLY | O_DIRECTORY, 0);
    CHECK(fd >= 0);
    CHECK(misc_close(fd) == 0);

    fd = misc_open("/dev/console", O_RDONLY, 0);
    CHECK(fd >= 0);
    CHECK(misc_close(fd) == 0);
}

static void check_regular_dac(void) {
    long fd = misc_open("/var/misc-owner", O_RDONLY, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);
    fd = misc_open("/var/misc-owner", O_WRONLY, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);
    fd = misc_open("/var/misc-owner", O_RDWR, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);

    fd = misc_open("/var/misc-group", O_RDONLY, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);
    CHECK_ERR(misc_open("/var/misc-group", O_WRONLY, 0), EACCES);
    CHECK_ERR(misc_open("/var/misc-group", O_RDWR, 0), EACCES);

    fd = misc_open("/var/misc-other", O_RDONLY, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);
    CHECK_ERR(misc_open("/var/misc-other", O_WRONLY, 0), EACCES);
    CHECK_ERR(misc_open("/var/misc-other", O_RDWR, 0), EACCES);

    CHECK_ERR(misc_open("/var/misc-root", O_RDONLY, 0), EACCES);
    CHECK_ERR(misc_open("/var/misc-root", O_WRONLY, 0), EACCES);
    CHECK_ERR(misc_open("/var/misc-root", O_RDWR, 0), EACCES);

    CHECK_ERR(misc_open("/var/misc-none", O_RDONLY, 0), EACCES);
    fd = misc_open("/var/misc-none", O_PATH, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);
}

static void check_trunc_and_create(void) {
    char buf[8];
    long fd = misc_open("/var/misc-ro", O_RDONLY, 0);
    CHECK(fd >= 0);
    CHECK(misc_read(fd, buf, sizeof(buf)) == 4);
    CHECK(buf[0] == 'k' && buf[1] == 'e' && buf[2] == 'e' && buf[3] == 'p');
    CHECK(misc_close(fd) == 0);

    CHECK_ERR(misc_open("/var/misc-ro", O_WRONLY, 0), EACCES);
    CHECK_ERR(misc_open("/var/misc-ro", O_RDWR, 0), EACCES);
    CHECK_ERR(misc_open("/var/misc-ro", O_RDONLY | O_TRUNC, 0), EACCES);
    CHECK_ERR(misc_open("/var/misc-ro", O_CREAT | O_RDWR, 0600), EACCES);

    fd = misc_open("/var/misc-ro", O_RDONLY, 0);
    CHECK(fd >= 0);
    CHECK(misc_read(fd, buf, sizeof(buf)) == 4);
    CHECK(buf[0] == 'k' && buf[1] == 'e' && buf[2] == 'e' && buf[3] == 'p');
    CHECK(misc_close(fd) == 0);

    fd = misc_open("/var/misc-wo", O_WRONLY, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);
    CHECK_ERR(misc_open("/var/misc-wo", O_RDONLY, 0), EACCES);

    CHECK_ERR(misc_open("/var/misc-create-zero", O_CREAT | O_RDWR, 0), EACCES);
    fd = misc_open("/var/misc-create-owned/zero", O_CREAT | O_RDWR, 0);
    CHECK(fd >= 0);
    CHECK(misc_write(fd, "ok", 2) == 2);
    CHECK(SC(SYS_LSEEK, fd, 0, 0) == 0);
    CHECK(misc_read(fd, buf, 2) == 2);
    CHECK(buf[0] == 'o' && buf[1] == 'k');
    CHECK(misc_close(fd) == 0);
}

static void check_special_and_precedence(void) {
    CHECK_ERR(misc_open("/var/misc-dir-root", O_RDONLY | O_DIRECTORY, 0), EACCES);
    CHECK_ERR(misc_open("/var/misc-dir-root", O_WRONLY, 0), EISDIR);
    long fd = misc_open("/var/misc-dir-root", O_PATH | O_DIRECTORY, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);

    fd = misc_open("/dev/null", O_RDWR, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);
    CHECK_ERR(misc_open("/dev/console", O_RDONLY, 0), EACCES);

    fd = misc_open("/proc/self/stat", O_RDONLY, 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);
    CHECK_ERR(misc_open("/proc/self/stat", O_WRONLY, 0), EACCES);

    CHECK_ERR(misc_open("/var/misc-private", O_RDONLY | O_NOFOLLOW, 0), ELOOP);
    CHECK_ERR(misc_open("/var/misc-root", O_RDONLY | O_DIRECTORY, 0), ENOTDIR);
    CHECK_ERR(misc_open("/var/misc-ro", O_CREAT | O_EXCL | O_RDWR, 0600), EEXIST);
}

static void check_exec(void) {
    const char *argv[] = {"/var/misc-exec-root", "ok", 0};
    CHECK_ERR(SC(SYS_EXECVE, P("/var/misc-exec-root"), P(argv), 0), EACCES);

    long child = SC(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
        CHECK(SC(SYS_SETRESGID, 0, 0, 0) == 0);
        SC(SYS_EXECVE, P("/var/misc-exec-root"), P(argv), 0);
        misc_fail(__LINE__);
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child);
    CHECK(status == (42 << 8));
}

int open_access_main(void) {
    check_root_opens();
    CHECK(SC(SYS_SETRESGID, 0, 456, 0) == 0);
    CHECK(SC(SYS_SETRESUID, 0, 123, 0) == 0);

    check_regular_dac();
    check_trunc_and_create();
    check_special_and_precedence();
    check_exec();

    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
    CHECK(SC(SYS_SETRESGID, 0, 0, 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P("/var/misc-create-owned/zero"), 0) == 0);
    return 42;
}
