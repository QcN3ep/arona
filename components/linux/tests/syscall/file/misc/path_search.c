// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "misc.h"

static const char search_dir[] = "/var/misc-search-dir";
static const char search_dir_child[] = "/var/misc-search-dir/child";
static const char search_rw[] = "/var/misc-search-rw";
static const char search_rw_child[] = "/var/misc-search-rw/child";
static const char search_link[] = "/var/misc-search-link";

static void check_open_ok(const char *path) {
    long fd = misc_open(path, O_RDONLY, 0);
    CHECK(fd >= 0);
    CHECK(misc_close(fd) == 0);
}

int path_search_main(void) {
    static struct statx info;

    // Keep real uid 0 for faccessat2(..., 0) and euid restoration while dropping effective IDs.
    CHECK(SC(SYS_SETRESGID, 0, 456, 0) == 0);
    CHECK(SC(SYS_SETRESUID, 0, 123, 0) == 0);

    CHECK_ERR(SC(SYS_OPENAT, AT_FDCWD, P(search_dir_child), O_RDONLY, 0), EACCES);
    CHECK_ERR(SC(SYS_OPENAT, AT_FDCWD, P(search_rw_child), O_RDONLY, 0), EACCES);
    CHECK_ERR(misc_statx(search_dir_child, 0, &info), EACCES);
    CHECK_ERR(misc_statx("/var/misc-search-dir/absent", 0, &info), EACCES);
    CHECK_ERR(misc_statx("/var/misc-search-rw/absent", 0, &info), EACCES);
    CHECK(misc_statx(search_rw, 0, &info) == 0);
    CHECK_ERR(misc_statx("/var/misc-search-rw/", 0, &info), EACCES);

    // O_RDONLY | O_DIRECTORY succeeds with read bits, but descending or fchdir needs X_OK.
    long dirfd = misc_open(search_rw, O_RDONLY | O_DIRECTORY, 0);
    CHECK(dirfd >= 0);
    CHECK_ERR(SC(SYS_OPENAT, dirfd, P("child"), O_RDONLY, 0), EACCES);
    long dot = SC(SYS_OPENAT, dirfd, P("."), O_RDONLY, 0);
    CHECK(dot >= 0);
    CHECK(misc_close(dot) == 0);
    CHECK_ERR(SC(SYS_OPENAT, dirfd, P("./"), O_RDONLY, 0), EACCES);
    CHECK_ERR(SC(SYS_FCHDIR, dirfd), EACCES);
    CHECK(misc_close(dirfd) == 0);

    CHECK_ERR(SC(SYS_CHDIR, P(search_rw)), EACCES);
    CHECK_ERR(misc_open(search_link, O_RDONLY, 0), EACCES);
    CHECK_ERR(SC(SYS_MKDIRAT, AT_FDCWD, P("/var/misc-search-rw/sub"), 0755), EACCES);
    CHECK_ERR(SC(SYS_UNLINKAT, AT_FDCWD, P(search_rw_child), 0), EACCES);
    CHECK_ERR(
        SC(SYS_FACCESSAT2, AT_FDCWD, P(search_rw_child), R_OK, AT_EACCESS), EACCES);
    // Without AT_EACCESS, real uid 0 permits traversing search_dir.
    CHECK(SC(SYS_FACCESSAT2, AT_FDCWD, P(search_dir_child), F_OK, 0) == 0);

    // Restore root effective identity and confirm traversal and chdir/fchdir succeed.
    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
    CHECK(SC(SYS_SETRESGID, 0, 0, 0) == 0);
    check_open_ok(search_dir_child);
    check_open_ok(search_link);
    CHECK(SC(SYS_CHDIR, P(search_rw)) == 0);
    long root_dirfd = misc_open(search_dir, O_RDONLY | O_DIRECTORY, 0);
    CHECK(root_dirfd >= 0);
    CHECK(SC(SYS_FCHDIR, root_dirfd) == 0);
    CHECK(misc_close(root_dirfd) == 0);
    CHECK(SC(SYS_CHDIR, P("/var")) == 0);
    return 42;
}
