// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static void list_operations(void) {
    unsigned int list[4] = {0};
    CHECK(SC(SYS_GETGROUPS, 0, 0) == 0);
    CHECK_ERR(SC(SYS_GETGROUPS, -1L, P(list)), EINVAL);
    CHECK_ERR(SC(SYS_SETGROUPS, -1L, 0), EINVAL);
    CHECK_ERR(SC(SYS_SETGROUPS, 65537L, P(list)), EINVAL);
    CHECK_ERR(SC(SYS_SETGROUPS, 1, 8), EFAULT);

    unsigned int groups[3] = {456, 777, 888};
    CHECK(SC(SYS_SETGROUPS, 3, P(groups)) == 0);
    CHECK(SC(SYS_GETGROUPS, 0, 0) == 3);
    CHECK_ERR(SC(SYS_GETGROUPS, 2, P(list)), EINVAL);
    CHECK_ERR(SC(SYS_GETGROUPS, 3, 8), EFAULT);
    CHECK(SC(SYS_GETGROUPS, 4, P(list)) == 3);
    CHECK(list[0] == 456 && list[1] == 777 && list[2] == 888);

    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        unsigned int inherited[4] = {0};
        CHECK(SC(SYS_GETGROUPS, 4, P(inherited)) == 3);
        CHECK(inherited[0] == 456 && inherited[1] == 777 && inherited[2] == 888);
        CHECK(SC(SYS_SETRESUID, 999, 999, 999) == 0);
        CHECK_ERR(SC(SYS_SETGROUPS, 0, 0), EPERM);
        CHECK_ERR(SC(SYS_SETGROUPS, 1, P(groups)), EPERM);
        CHECK(SC(SYS_GETGROUPS, 4, P(inherited)) == 3);
        CHECK(inherited[0] == 456);
        SC(SYS_EXIT_GROUP, 42);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child);
    CHECK((status & 0x7f) == 0 && ((status >> 8) & 0xff) == 42);

    CHECK(SC(SYS_SETGROUPS, 0, 0) == 0);
    CHECK(SC(SYS_GETGROUPS, 0, 0) == 0);
}

static void exec_group_check(int expect_success) {
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        const char *argv[] = {"/var/misc-group-exec", "ok", 0};
        const char *envp[] = {0};
        long res = SC(SYS_EXECVE, P("/var/misc-group-exec"), P(argv), P(envp));
        CHECK(!expect_success && res == -EACCES);
        SC(SYS_EXIT_GROUP, 42);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child);
    CHECK((status & 0x7f) == 0 && ((status >> 8) & 0xff) == 42);
}

static void access_enforcement(void) {
    unsigned int group = 456;
    CHECK(SC(SYS_SETGROUPS, 1, P(&group)) == 0);
    CHECK(SC(SYS_SETRESUID, 999, 999, 0) == 0);
    CHECK(SC(SYS_SETRESGID, 7, 7, 0) == 0);

    long fd = misc_open("/var/misc-group", O_RDONLY, 0);
    CHECK(fd >= 0);
    CHECK(misc_close(fd) == 0);
    fd = misc_open("/var/misc-group-dir/item", O_RDONLY, 0);
    CHECK(fd >= 0);
    CHECK(misc_close(fd) == 0);
    CHECK(SC(SYS_FACCESSAT, AT_FDCWD, P("/var/misc-group"), R_OK, 0) == 0);
    exec_group_check(1);

    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
    CHECK(SC(SYS_SETGROUPS, 0, 0) == 0);
    CHECK(SC(SYS_SETRESUID, 999, 999, 0) == 0);

    CHECK_ERR(misc_open("/var/misc-group", O_RDONLY, 0), EACCES);
    CHECK_ERR(misc_open("/var/misc-group-dir/item", O_RDONLY, 0), EACCES);
    CHECK_ERR(SC(SYS_FACCESSAT, AT_FDCWD, P("/var/misc-group"), R_OK, 0), EACCES);
    exec_group_check(0);

    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
    CHECK(SC(SYS_SETRESGID, 0, 0, 0) == 0);
}

int groups_main(void) {
    list_operations();
    access_enforcement();
    return 42;
}
