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

static void test_large_directory(void) {
    static unsigned char entries[16384];
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P("/var/misc-dir-page"), 0700) == 0);
    long dir = misc_open("/var/misc-dir-page", O_RDONLY | O_DIRECTORY, 0);
    CHECK(dir >= 0);
    for (unsigned index = 0; index < 140; ++index) {
        char name[] = "entry-0000-padding";
        name[7] = '0' + index / 100;
        name[8] = '0' + index / 10 % 10;
        name[9] = '0' + index % 10;
        long fd = SC(SYS_OPENAT, dir, P(name), O_CREAT | O_RDWR, 0600);
        CHECK(fd >= 0);
        CHECK(misc_close(fd) == 0);
    }
    long length = SC(SYS_GETDENTS64, dir, P(entries), sizeof(entries));
    CHECK(length > 4096 && length <= (long)sizeof(entries));
    unsigned count = 0;
    for (long offset = 0; offset < length; ++count) {
        unsigned short size = entries[offset + 16] | (entries[offset + 17] << 8);
        CHECK(size >= 24 && offset + size <= length);
        offset += size;
    }
    CHECK(count == 142);
    CHECK(SC(SYS_GETDENTS64, dir, P(entries), sizeof(entries)) == 0);
    for (unsigned index = 0; index < 140; ++index) {
        char name[] = "entry-0000-padding";
        name[7] = '0' + index / 100;
        name[8] = '0' + index / 10 % 10;
        name[9] = '0' + index % 10;
        CHECK(SC(SYS_UNLINKAT, dir, P(name), 0) == 0);
    }
    CHECK(misc_close(dir) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P("/var/misc-dir-page"), 0x200) == 0);
}

static void test_memfd(void) {
    const long memfd_create = 279;
    long fd = SC(memfd_create, P("a/b"), 1);
    CHECK(fd >= 0);
    CHECK(SC(SYS_FCNTL, fd, F_GETFD, 0) == 1);
    CHECK((SC(SYS_FCNTL, fd, F_GETFL, 0) & 3) == O_RDWR);

    struct stat info;
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0);
    CHECK(info.links == 0 && info.size == 0 && (info.mode & 0170777) == 0100777);
    CHECK(SC(SYS_FTRUNCATE, fd, 4096) == 0);
    char *mapping = (char *)SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_SHARED, fd, 0);
    CHECK((long)mapping > 0 && mapping[0] == 0);
    mapping[0] = 'm';
    char value;
    CHECK(misc_read(fd, &value, 1) == 1 && value == 'm');

    long separate = SC(memfd_create, P("a/b"), 0);
    CHECK(separate >= 0 && SC(SYS_FSTAT, separate, P(&info)) == 0 && info.size == 0);
    CHECK(misc_close(separate) == 0);
    CHECK(misc_close(fd) == 0);
    CHECK(mapping[0] == 'm');
    CHECK(SC(SYS_MUNMAP, P(mapping), 4096) == 0);

    char long_name[251];
    for (unsigned i = 0; i < sizeof(long_name) - 1; ++i) {
        long_name[i] = 'a';
    }
    long_name[250] = 0;
    CHECK_ERR(SC(memfd_create, P(long_name), 0), EINVAL);
    long_name[249] = 0;
    fd = SC(memfd_create, P(long_name), 0);
    CHECK(fd >= 0 && misc_close(fd) == 0);
    CHECK_ERR(SC(memfd_create, P("valid"), 0x20), EINVAL);
}

static void test_memfd_seals(void) {
    const long memfd_create = 279;
    const long add_seals = 1033;
    const long get_seals = 1034;
    const long seal_seals = 1;
    const long seal_shrink = 2;
    const long seal_grow = 4;
    const long seal_write = 8;

    long fd = SC(memfd_create, P("sealed"), 2);
    CHECK(fd >= 0);
    long duplicate = SC(SYS_DUP, fd);
    CHECK(duplicate >= 0 && SC(SYS_FCNTL, duplicate, get_seals, 0) == 0);
    CHECK(SC(SYS_FTRUNCATE, fd, 4096) == 0);
    CHECK(SC(SYS_FCNTL, fd, add_seals, seal_shrink | seal_grow) == 0);
    CHECK(SC(SYS_FCNTL, duplicate, get_seals, 0) == (seal_shrink | seal_grow));
    CHECK_ERR(SC(SYS_FTRUNCATE, fd, 0), EPERM);
    CHECK_ERR(SC(SYS_FTRUNCATE, fd, 8192), EPERM);
    CHECK(SC(SYS_PWRITE64, fd, P("ab"), 2, 4095) == 1);
    CHECK_ERR(SC(SYS_PWRITE64, fd, P("x"), 1, 4096), EPERM);
    struct stat info;
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0 && info.size == 4096);

    char *shared = (char *)SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_SHARED, fd, 0);
    CHECK((long)shared > 0);
    CHECK_ERR(SC(SYS_FCNTL, fd, add_seals, seal_write), 16);
    shared[0] = 's';
    CHECK(SC(SYS_MUNMAP, P(shared), 4096) == 0);
    CHECK(SC(SYS_FCNTL, fd, add_seals, seal_write | seal_seals) == 0);
    CHECK(SC(SYS_FCNTL, duplicate, get_seals, 0) == 15);
    CHECK_ERR(SC(SYS_FCNTL, duplicate, add_seals, 0), EPERM);
    CHECK_ERR(SC(SYS_WRITE, duplicate, P("x"), 1), EPERM);
    CHECK_ERR(SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_SHARED, fd, 0), EPERM);

    shared = (char *)SC(SYS_MMAP, 0, 4096, PROT_READ, MAP_SHARED, fd, 0);
    CHECK((long)shared > 0 && shared[0] == 's' && shared[4095] == 'a');
    CHECK_ERR(SC(SYS_MPROTECT, P(shared), 4096, PROT_READ_WRITE), EACCES);
    char *private = (char *)SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_PRIVATE, fd, 0);
    CHECK((long)private > 0 && private[0] == 's');
    private[0] = 'p';
    CHECK(shared[0] == 's');
    CHECK(SC(SYS_MUNMAP, P(private), 4096) == 0);
    CHECK(SC(SYS_MUNMAP, P(shared), 4096) == 0);
    CHECK(misc_close(duplicate) == 0 && misc_close(fd) == 0);

    fd = SC(memfd_create, P("default"), 0);
    CHECK(fd >= 0 && SC(SYS_FCNTL, fd, get_seals, 0) == seal_seals);
    CHECK_ERR(SC(SYS_FCNTL, fd, add_seals, seal_write), EPERM);
    CHECK(misc_close(fd) == 0);
}

static void proc_fd_path(char *path, long fd) {
    char prefix[] = "/proc/self/fd/";
    unsigned i = 0;
    while (prefix[i]) {
        path[i] = prefix[i];
        ++i;
    }
    char digits[20];
    unsigned count = 0;
    do {
        digits[count++] = (char)('0' + fd % 10);
        fd /= 10;
    } while (fd);
    while (count) path[i++] = digits[--count];
    path[i] = 0;
}

static void test_proc_fd_reopen(void) {
    const char *name = "/var/misc-procfd";
    long original = misc_open(name, O_CREAT | O_RDWR, 0600);
    CHECK(original >= 0);
    CHECK(misc_write_all(original, "abc", 3) == 3);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(name), 0) == 0);
    char path[40];
    proc_fd_path(path, original);
    long reopened = misc_open(path, O_RDONLY, 0);
    CHECK(reopened >= 0);
    char value;
    CHECK(misc_read(reopened, &value, 1) == 1 && value == 'a');
    CHECK(SC(SYS_LSEEK, original, 0, 1) == 3);
    CHECK_ERR(SC(SYS_WRITE, reopened, P("z"), 1), EBADF);
    struct stat first, second;
    CHECK(SC(SYS_FSTAT, original, P(&first)) == 0);
    CHECK(SC(SYS_FSTAT, reopened, P(&second)) == 0);
    CHECK(first.inode == second.inode);
    CHECK(first.links == 0);
    CHECK(second.links == 0);

    long path_fd = misc_open(path, O_PATH, 0);
    CHECK(path_fd >= 0);
    CHECK_ERR(SC(SYS_ACCEPT, path_fd, 0, 0), EBADF);
    CHECK(SC(SYS_FSTAT, path_fd, P(&second)) == 0);
    CHECK(first.inode == second.inode);
    CHECK_ERR(SC(SYS_READ, path_fd, P(&value), 1), EBADF);
    CHECK(misc_close(path_fd) == 0);
    path_fd = misc_open(path, O_PATH | O_NOFOLLOW, 0);
    CHECK(path_fd >= 0 && SC(SYS_FSTAT, path_fd, P(&second)) == 0);
    CHECK((second.mode & 0170000) == 0120000);
    CHECK(misc_close(path_fd) == 0);

    long truncated = misc_open(path, O_WRONLY | O_TRUNC, 0);
    CHECK(truncated >= 0 && misc_close(truncated) == 0);
    CHECK(SC(SYS_FSTAT, original, P(&first)) == 0 && first.size == 0);
    CHECK(misc_close(original) == 0);
    CHECK_ERR(misc_open(path, O_RDONLY, 0), ENOENT);
    CHECK(misc_close(reopened) == 0);

    original = SC(279, P("procfd"), 2);
    CHECK(original >= 0);
    proc_fd_path(path, original);
    reopened = misc_open(path, O_RDWR, 0);
    CHECK(reopened >= 0);
    CHECK(SC(SYS_FCNTL, reopened, 1033, 8) == 0);
    CHECK(SC(SYS_FCNTL, original, 1034, 0) == 8);
    CHECK_ERR(SC(SYS_WRITE, original, P("x"), 1), EPERM);
    CHECK(misc_close(reopened) == 0 && misc_close(original) == 0);
}

static void test_memory_file_allocation(void) {
    const long fallocate = 47;
    const long keep_size = 1;
    const long punch_hole = 2;
    long fd = SC(279, P("allocation"), 2);
    CHECK(fd >= 0);
    CHECK(SC(fallocate, fd, keep_size, 8192, 4096) == 0);
    struct stat info;
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0 && info.size == 0 && info.blocks == 8);
    CHECK(SC(fallocate, fd, 0, 0, 12288) == 0);
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0 && info.size == 12288 && info.blocks == 24);
    CHECK(SC(SYS_PWRITE64, fd, P("ab"), 2, 4095) == 2);
    CHECK(SC(SYS_PWRITE64, fd, P("cd"), 2, 8191) == 2);

    char *mapping = (char *)SC(SYS_MMAP, 0, 12288, PROT_READ_WRITE, MAP_SHARED, fd, 0);
    CHECK((long)mapping > 0 && mapping[4096] == 'b');
    CHECK(SC(fallocate, fd, keep_size | punch_hole, 4096, 4097) == 0);
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0 && info.size == 12288 && info.blocks == 16);
    CHECK(mapping[4095] == 'a' && mapping[4096] == 0 && mapping[8191] == 0);
    CHECK(mapping[8192] == 0);
    CHECK(SC(SYS_MUNMAP, P(mapping), 12288) == 0);

    CHECK(SC(SYS_FCNTL, fd, 1033, 4 | 8) == 0);
    CHECK_ERR(SC(fallocate, fd, 0, 12288, 4096), EPERM);
    CHECK_ERR(SC(fallocate, fd, keep_size | punch_hole, 0, 4096), EPERM);
    CHECK_ERR(SC(fallocate, fd, 0, 0, 0), EINVAL);
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0 && info.size == 12288);
    CHECK(misc_close(fd) == 0);

    const char *limited = "/tmp/misc-fallocate";
    fd = misc_open(limited, O_CREAT | O_RDWR, 0600);
    CHECK(fd >= 0);
    CHECK(SC(SYS_WRITE, fd, P("x"), 1) == 1);
    CHECK_ERR(SC(fallocate, fd, 0, 0, 131072), 28);
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0 && info.size == 1);
    char value;
    CHECK(SC(SYS_PREAD64, fd, P(&value), 1, 0) == 1 && value == 'x');
    CHECK(misc_close(fd) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(limited), 0) == 0);
}

static void test_disk_file_allocation(void) {
    const long fallocate = 47;
    const char *name = "/var/misc-disk-fallocate";
    long fd = misc_open(name, O_CREAT | O_RDWR, 0600);
    CHECK(fd >= 0);
    CHECK(SC(fallocate, fd, 1, 8192, 4096) == 0);
    struct stat info;
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0 && info.size == 0 && info.blocks >= 8);
    CHECK(SC(fallocate, fd, 0, 8192, 4096) == 0);
    CHECK(SC(SYS_PWRITE64, fd, P("x"), 1, 8192) == 1);
    CHECK(misc_close(fd) == 0);
    fd = misc_open(name, O_RDONLY, 0);
    CHECK(fd >= 0);
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0 && info.size == 12288 && info.blocks >= 8);
    char bytes[2];
    CHECK(SC(SYS_PREAD64, fd, P(bytes), 2, 8191) == 2);
    CHECK(bytes[0] == 0 && bytes[1] == 'x');
    CHECK(misc_close(fd) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(name), 0) == 0);
}

static void test_make_node(const char *directory) {
    const unsigned character = 0020000;
    const unsigned block = 0060000;
    const unsigned regular = 0100000;
    const unsigned socket = 0140000;
    const unsigned zero = 0x105;
    const unsigned unknown = 0x1237f456;
    const char *name = "misc-special-node";
    long dir = misc_open(directory, O_RDONLY | O_DIRECTORY, 0);
    CHECK(dir >= 0);
    long old_umask = SC(SYS_UMASK, 0077);
    CHECK(old_umask >= 0);

    CHECK(SC(SYS_MKNODAT, dir, P(name), character | 0666, zero) == 0);
    CHECK_ERR(SC(SYS_MKNODAT, dir, P(name), regular | 0666, 0), EEXIST);
    long fd = SC(SYS_OPENAT, dir, P(name), O_RDWR, 0);
    CHECK(fd >= 0);
    CHECK(SC(SYS_SETRESUID, 0, 123, 0) == 0);
    CHECK_ERR(SC(SYS_OPENAT, dir, P(name), O_RDONLY, 0), EACCES);
    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
    char bytes[] = {1, 2};
    CHECK(misc_read(fd, bytes, sizeof(bytes)) == sizeof(bytes));
    CHECK(bytes[0] == 0 && bytes[1] == 0);
    CHECK(misc_write_all(fd, "xy", 2) == 2);
    struct stat info, path_info;
    CHECK(SC(SYS_FSTAT, fd, P(&info)) == 0);
    CHECK(info.mode == (character | 0600) && info.special == zero);
    long path = SC(SYS_OPENAT, dir, P(name), O_PATH, 0);
    CHECK(path >= 0);
    CHECK(SC(SYS_FSTAT, path, P(&path_info)) == 0);
    CHECK(info.inode == path_info.inode && info.device == path_info.device);
    CHECK(path_info.special == zero && path_info.mode == info.mode);
    CHECK(SC(SYS_UNLINKAT, dir, P(name), 0) == 0);
    CHECK(SC(SYS_FSTAT, path, P(&path_info)) == 0 && path_info.links == 0);
    CHECK(misc_close(path) == 0 && misc_close(fd) == 0);

    CHECK(SC(SYS_MKNODAT, dir, P(name), block | 0600, unknown) == 0);
    CHECK_ERR(SC(SYS_OPENAT, dir, P(name), O_RDONLY, 0), ENXIO);
    path = SC(SYS_OPENAT, dir, P(name), O_PATH, 0);
    CHECK(path >= 0);
    CHECK(SC(SYS_FSTAT, path, P(&info)) == 0);
    CHECK(info.mode == (block | 0600) && info.special == unknown);
    CHECK(misc_close(path) == 0);
    CHECK(SC(SYS_UNLINKAT, dir, P(name), 0) == 0);

    CHECK(SC(SYS_MKNODAT, dir, P(name), socket | 0600, 0) == 0);
    CHECK_ERR(SC(SYS_OPENAT, dir, P(name), O_RDONLY, 0), ENXIO);
    path = SC(SYS_OPENAT, dir, P(name), O_PATH, 0);
    CHECK(path >= 0 && SC(SYS_FSTAT, path, P(&info)) == 0);
    CHECK(info.mode == (socket | 0600) && info.special == 0);
    CHECK(misc_close(path) == 0);
    CHECK(SC(SYS_UNLINKAT, dir, P(name), 0) == 0);

    CHECK(SC(SYS_MKNODAT, dir, P(name), 0666, unknown) == 0);
    fd = SC(SYS_OPENAT, dir, P(name), O_RDWR, 0);
    CHECK(fd >= 0 && SC(SYS_FSTAT, fd, P(&info)) == 0);
    CHECK(info.mode == (regular | 0600) && info.special == 0);
    CHECK(misc_close(fd) == 0);
    CHECK(SC(SYS_UNLINKAT, dir, P(name), 0) == 0);
    CHECK_ERR(SC(SYS_MKNODAT, dir, P("misc-special-node/"), regular | 0600, 0), ENOENT);
    CHECK(SC(SYS_UMASK, old_umask) == 0077);
    CHECK(misc_close(dir) == 0);
}

static void test_make_node_permissions(void) {
    const char *directory = "/tmp/misc-mknod-permissions";
    const char *name = "/tmp/misc-mknod-permissions/file";
    CHECK(SC(SYS_MKDIRAT, AT_FDCWD, P(directory), 0755) == 0);
    CHECK(SC(SYS_SETRESUID, 0, 123, 0) == 0);
    CHECK_ERR(SC(SYS_MKNODAT, AT_FDCWD, P(name), 0100600, 0), EACCES);
    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);
    CHECK(SC(SYS_FCHMODAT, AT_FDCWD, P(directory), 0777) == 0);

    CHECK(SC(SYS_SETRESUID, 0, 123, 0) == 0);
    CHECK_ERR(SC(SYS_MKNODAT, AT_FDCWD, P(name), 0020600, 0x103), EPERM);
    CHECK(SC(SYS_MKNODAT, AT_FDCWD, P(name), 0100600, 0) == 0);
    long fd = misc_open(name, O_RDONLY, 0);
    struct stat info;
    CHECK(fd >= 0 && SC(SYS_FSTAT, fd, P(&info)) == 0);
    CHECK(info.uid == 123 && info.mode == 0100600);
    CHECK(misc_close(fd) == 0);
    CHECK(SC(SYS_SETRESUID, 0, 0, 0) == 0);

    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(name), 0) == 0);
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(directory), 0x200) == 0);
}

static void test_fifo(const char *name) {
    const unsigned mode = 0010600;
    char byte = 0;
    struct stat before, after;
    CHECK(SC(SYS_MKNODAT, AT_FDCWD, P(name), mode, 0) == 0);
    CHECK_ERR(misc_open(name, O_WRONLY | O_NONBLOCK, 0), ENXIO);
    long reader = misc_open(name, O_RDONLY | O_NONBLOCK, 0);
    CHECK(reader >= 0 && misc_read(reader, &byte, 1) == 0);
    CHECK(SC(SYS_FSTAT, reader, P(&before)) == 0 && before.mode == mode);
    CHECK_ERR(SC(SYS_LSEEK, reader, 0, 0), ESPIPE);
    long writer = misc_open(name, O_WRONLY | O_NONBLOCK, 0);
    CHECK(writer >= 0);
    CHECK_ERR(misc_read(reader, &byte, 1), EAGAIN);
    long inherited = SC(SYS_DUP, reader);
    CHECK(inherited >= 0 && misc_close(reader) == 0);
    CHECK(misc_write_all(writer, "x", 1) == 1);

    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(name), 0) == 0);
    CHECK(SC(SYS_MKNODAT, AT_FDCWD, P(name), mode, 0) == 0);
    CHECK_ERR(misc_open(name, O_WRONLY | O_NONBLOCK, 0), ENXIO);
    long both = misc_open(name, O_RDWR | O_NONBLOCK, 0);
    CHECK(both >= 0);
    CHECK(SC(SYS_FSTAT, both, P(&after)) == 0 && after.inode != before.inode);
    CHECK(SC(SYS_FSTAT, inherited, P(&before)) == 0 && before.links == 0);
    CHECK_ERR(misc_read(both, &byte, 1), EAGAIN);
    CHECK(misc_read(inherited, &byte, 1) == 1 && byte == 'x');
    CHECK(misc_close(writer) == 0 && misc_read(inherited, &byte, 1) == 0);
    CHECK(misc_close(inherited) == 0);
    CHECK(misc_write_all(both, "y", 1) == 1);
    CHECK(misc_read(both, &byte, 1) == 1 && byte == 'y');
    CHECK(misc_close(both) == 0);

    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        // Stay on the write side until the parent opens the other end.
        long fd = misc_open(name, O_WRONLY, 0);
        CHECK(fd >= 0 && misc_write_all(fd, "z", 1) == 1);
        CHECK(misc_close(fd) == 0);
        SC(SYS_EXIT_GROUP, 42);
        for (;;) {}
    }
    reader = misc_open(name, O_RDONLY, 0);
    CHECK(reader >= 0 && misc_read(reader, &byte, 1) == 1 && byte == 'z');
    CHECK(misc_close(reader) == 0);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == (42 << 8));
    CHECK(SC(SYS_UNLINKAT, AT_FDCWD, P(name), 0) == 0);
}

int open_flags_main(void) {
    cleanup_paths();
    test_large_directory();
    test_tmpfile();
    test_memfd();
    test_memfd_seals();
    test_proc_fd_reopen();
    test_memory_file_allocation();
    test_disk_file_allocation();
    test_make_node("/tmp");
    test_make_node("/var");
    test_make_node_permissions();
    test_fifo("/tmp/misc-fifo");
    test_fifo("/var/misc-fifo");
    test_async();
    test_sync();
    cleanup_paths();
    return 42;
}
