// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// Exercise the Linux namespace through paths, directory handles, and mounts.

extern long vfs_syscall(long number, const long arguments[6]);
#define P(value) ((long)(value))
#define SC(number, ...) vfs_syscall(number, (long[6]){__VA_ARGS__})
#define CHECK(condition) do { if (!(condition)) fail(__LINE__); } while (0)
#define AT_FDCWD (-100)
#define AT_EMPTY_PATH 0x1000
#define AT_SYMLINK_NOFOLLOW 0x100
#define AT_NO_AUTOMOUNT 0x800
#define AT_RECURSIVE 0x8000
#define AT_SYMLINK_FOLLOW 0x400
#define O_RDWR 2
#define O_CREAT 0x40
#define O_TRUNC 0x200
#define O_DIRECTORY 0x10000
#define O_NOFOLLOW 0x20000
#define O_PATH 0x200000
#define OPEN_TREE 428
#define MOVE_MOUNT 429
#define FSOPEN 430
#define FSCONFIG 431
#define FSMOUNT 432
#define FSPICK 433
#define OPEN_TREE_CLONE 1
#define OPEN_TREE_CLOEXEC 0x80000
#define OPEN_BY_HANDLE_AT 265
#define NAME_TO_HANDLE_AT 264
#define EPERM 1
#define ENOENT 2
#define EBADF 9
#define EACCES 13
#define EFAULT 14
#define EBUSY 16
#define ENODEV 19
#define EROFS 30
#define ENOTDIR 20
#define EINVAL 22
#define ELOOP 40
#define EOVERFLOW 75
#define EOPNOTSUPP 95
#define ESTALE 116

struct stat {
    unsigned long device, inode;
    unsigned mode, links, uid, gid;
    unsigned long rdev, pad;
    long size;
    int block_size, pad2;
    long blocks;
    long times[6];
    unsigned unused[2];
};
struct statfs { unsigned long kind, block_size, blocks, free, available, files, free_files, id, name_length, fragment, flags, spare[4]; };
static unsigned char buffer[4096];

static void fail(unsigned line) {
    char text[] = "VFS assertion line 0000\n";
    for (int index = 22; index >= 19; --index) { text[index] = '0' + line % 10; line /= 10; }
    SC(64, 1, P(text), sizeof(text) - 1);
    SC(94, 1);
    for (;;) {}
}
static int equal(const char *a, const char *b) { while (*a && *a == *b) { a++; b++; } return *a == *b; }
static int contains(const char *text, long length, const char *needle) {
    for (long i = 0; i < length; i++) { long j = 0; while (i + j < length && needle[j] && text[i+j] == needle[j]) j++; if (!needle[j]) return 1; }
    return 0;
}
static long openat(long directory, const char *path, long flags) { return SC(56, directory, P(path), flags, 0600); }
static long open(const char *path, long flags) { long fd = openat(AT_FDCWD, path, flags); CHECK(fd >= 0); return fd; }
static void close(long fd) { CHECK(SC(57, fd) == 0); }
static struct stat statat(long directory, const char *path, int flags) { struct stat info; CHECK(SC(79, directory, P(path), P(&info), flags) == 0); return info; }
static struct stat fstat(long fd) { struct stat info; CHECK(SC(80, fd, P(&info)) == 0); return info; }
static int entry(long fd, const char *name, int kind, unsigned long inode) {
    CHECK(SC(62, fd, 0, 0) == 0);
    for (;;) {
        long count = SC(61, fd, P(buffer), 128);
        CHECK(count >= 0);
        if (!count) return 0;
        long offset = 0;
        while (offset < count) {
            unsigned short length = buffer[offset + 16] | (buffer[offset + 17] << 8);
            CHECK(length >= 24 && offset + length <= count);
            if (equal((char *)buffer + offset + 19, name)) {
                unsigned long found = 0;
                for (int i = 0; i < 8; i++) found |= (unsigned long)buffer[offset + i] << (i * 8);
                CHECK(buffer[offset + 18] == kind);
                CHECK(found == inode);
                return 1;
            }
            offset += length;
        }
    }
}
static void directories(void) {
    long root = open("/", 0);
    struct stat root_info = fstat(root);
    CHECK((root_info.mode & 0170000) == 0040000);
    long path_root = open("/", O_PATH);
    CHECK(fstat(path_root).inode == root_info.inode);
    CHECK(statat(path_root, "dev", 0).inode == statat(root, "dev", 0).inode);
    CHECK(openat(AT_FDCWD, "/", 1) == -21);
    close(path_root);
    for (const char **path = (const char *[]){"dev", "proc", "sys", 0}; *path; path++) {
        struct stat info = statat(root, *path, 0);
        CHECK((info.mode & 0170000) == 0040000);
        CHECK(entry(root, *path, 4, info.inode));
    }
    long dev = open("/dev", O_DIRECTORY);
    CHECK(SC(34, AT_FDCWD, P("/"), 0755) == -17);
    CHECK(SC(34, AT_FDCWD, P("/dev"), 0755) == -17);
    CHECK(SC(35, AT_FDCWD, P("/dev"), 0x200) == -16);
    CHECK(SC(49, P("/dev")) == 0);
    char cwd[128];
    CHECK(SC(17, P(cwd), sizeof(cwd)) == 5 && equal(cwd, "/dev"));
    long null = open("./null", 2);
    struct stat info = statat(dev, "null", 0), actual = fstat(null);
    CHECK(info.inode == actual.inode && info.device == actual.device && info.rdev == actual.rdev);
    CHECK((info.mode & 0170000) == 0020000);
    CHECK(entry(dev, "null", 2, info.inode));
    CHECK(SC(64, null, P("x"), 1) == 1 && SC(63, null, P(buffer), 1) == 0);
    close(null);
    CHECK(SC(50, root) == 0);
    long shm = openat(dev, "shm", O_DIRECTORY); CHECK(shm >= 0);
    CHECK(SC(50, shm) == 0);
    CHECK(SC(49, P("..")) == 0);
    CHECK(SC(17, P(cwd), sizeof(cwd)) == 5 && equal(cwd, "/dev"));
    info = statat(dev, "shm", 0);
    CHECK(entry(dev, "shm", 4, info.inode));
    CHECK(SC(49, P("/")) == 0);
    close(shm); close(dev); close(root);
}
static void links(void) {
    long proc = open("/proc", O_DIRECTORY);
    struct stat info = statat(proc, "self", 0x100);
    CHECK((info.mode & 0170000) == 0120000);
    CHECK(entry(proc, "self", 10, info.inode));
    CHECK(SC(78, proc, P("self"), P(buffer), sizeof(buffer)) > 0);
    buffer[0] = 0xff;
    CHECK(SC(78, proc, P(""), P(buffer), sizeof(buffer)) == -2);
    CHECK(SC(78, AT_FDCWD, P(""), P(buffer), sizeof(buffer)) == -2);
    CHECK(SC(78, -1, P(""), P(buffer), sizeof(buffer)) == -9);
    CHECK(buffer[0] == 0xff);
    long self = openat(proc, "self", O_DIRECTORY); CHECK(self >= 0);
    info = statat(self, "stat", 0);
    CHECK(entry(self, "stat", 8, info.inode));
    long stat = openat(self, "stat", 0); CHECK(stat >= 0); CHECK(SC(63, stat, P(buffer), sizeof(buffer)) > 0); close(stat);
    CHECK(SC(49, P("/proc/self")) == 0);
    long exe = open("exe", O_PATH | 0x20000);
    struct stat link = fstat(exe);
    CHECK((link.mode & 0170000) == 0120000);
    long length = SC(78, exe, P(""), P(buffer), sizeof(buffer));
    CHECK(length == 14 && contains((char *)buffer, length, "/bin/linux-vfs"));
    close(exe);
    CHECK(openat(self, "exe", 0x20000) == -40);
    CHECK(openat(self, "stat/child", 0) == -20);
    CHECK(openat(self, "absent", 0) == -2);
    CHECK(SC(49, P("/")) == 0);
    CHECK(SC(36, P("/proc/self/stat"), AT_FDCWD, P("/tmp/vfs-proc")) == 0);
    stat = open("/tmp/vfs-proc", 0); CHECK(SC(63, stat, P(buffer), sizeof(buffer)) > 0); close(stat);
    CHECK(SC(36, P("/dev"), AT_FDCWD, P("/tmp/vfs-dev")) == 0);
    long null = open("/tmp/vfs-dev/../dev/null", 2); close(null);
    CHECK(SC(36, P("vfs-cycle"), AT_FDCWD, P("/tmp/vfs-cycle")) == 0);
    CHECK(openat(AT_FDCWD, "/tmp/vfs-cycle", 0) == -40);
    for (const char **path = (const char *[]){"/tmp/vfs-proc", "/tmp/vfs-dev", "/tmp/vfs-cycle", 0}; *path; path++) CHECK(SC(35, AT_FDCWD, P(*path), 0) == 0);
    close(self); close(proc);
}
static void directory_state(void) {
    long proc = open("/proc", O_DIRECTORY);
    CHECK(SC(61, proc, P(buffer), 1) == -22);
    CHECK(SC(61, proc, P(buffer), 24) == 24);
    CHECK(equal((char *)buffer + 19, "."));
    long alias = SC(23, proc); CHECK(alias >= 0);
    CHECK(SC(61, alias, P(buffer), 24) == 24);
    CHECK(equal((char *)buffer + 19, ".."));
    close(alias);
    long child = SC(220, 17, 0, 0, 0, 0); CHECK(child >= 0);
    if (child == 0) { SC(93, 0); for (;;) {} }
    char name[24]; char digits[24]; int count = 0;
    for (long id = child; id; id /= 10) digits[count++] = '0' + id % 10;
    for (int i = 0; i < count; i++) name[i] = digits[count - i - 1];
    name[count] = 0;
    struct stat info = statat(proc, name, 0);
    CHECK(entry(proc, name, 4, info.inode));
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(62, proc, 0, 0) == 0);
    CHECK(SC(79, proc, P(name), P(&info), 0) == -2);
    CHECK(!entry(proc, name, 4, 0));
    long path = openat(proc, "self/stat", O_PATH | 3 | 0x80000000);
    CHECK(path >= 0);
    CHECK(SC(63, path, P(buffer), 1) == -9);
    info = fstat(path); CHECK((info.mode & 0170000) == 0100000);
    struct statfs stats; CHECK(SC(44, path, P(&stats)) == 0 && stats.kind == 0x9fa0);
    close(path);
    CHECK(openat(proc, "self/stat/", 0) == -20);
    close(proc);
}
static void native_handles(void) {
    CHECK(SC(34, AT_FDCWD, P("/tmp/vfs-dir/"), 0700) == 0);
    long dir = open("/tmp/vfs-dir", O_DIRECTORY);
    CHECK(SC(38, AT_FDCWD, P("/tmp/vfs-dir"), AT_FDCWD, P("/tmp/vfs-renamed")) == 0);
    CHECK(SC(50, dir) == 0);
    char cwd[128]; CHECK(SC(17, P(cwd), sizeof(cwd)) > 0 && equal(cwd, "/tmp/vfs-renamed"));
    long file = openat(dir, "file", 2 | 0x40); CHECK(file >= 0); close(file);
    file = open("/tmp/vfs-renamed/file", 0); close(file);
    CHECK(SC(35, dir, P("file"), 0) == 0);
    CHECK(SC(49, P("/")) == 0); close(dir);
    CHECK(SC(35, AT_FDCWD, P("/tmp/vfs-renamed"), 0x200) == 0);
}
static unsigned long decimal(const unsigned char **cursor, const unsigned char *end) {
    unsigned long result = 0;
    CHECK(*cursor < end && **cursor >= '0' && **cursor <= '9');
    while (*cursor < end && **cursor >= '0' && **cursor <= '9')
        result = result * 10 + *(*cursor)++ - '0';
    return result;
}
static unsigned long mount_id(long length, const char *mountpoint, unsigned long *parent) {
    const unsigned char *end = buffer + length;
    for (const unsigned char *line = buffer; line < end;) {
        const unsigned char *next = line;
        while (next < end && *next != '\n') next++;
        if (contains((const char *)line, next - line, mountpoint)) {
            unsigned long id = decimal(&line, next);
            CHECK(line < next && *line++ == ' ');
            *parent = decimal(&line, next);
            return id;
        }
        if (next == end) break;
        line = next + 1;
    }
    fail(__LINE__);
    return 0;
}
static void mounts(void) {
    struct statfs a, b;
    long root = open("/", O_DIRECTORY);
    CHECK(SC(43, P("/"), P(&a)) == 0 && a.files > 0 && a.free_files == 0);
    CHECK(SC(44, root, P(&b)) == 0 && b.files == a.files);
    close(root);
    for (const char **path = (const char *[]){"/proc", "/sys", "/dev", "/dev/pts", "/dev/mqueue", "/dev/shm", "/dev/hugepages", 0}; *path; path++) {
        long fd = open(*path, O_DIRECTORY);
        CHECK(SC(43, P(*path), P(&a)) == 0);
        CHECK(SC(44, fd, P(&b)) == 0);
        CHECK(a.kind == b.kind && a.id == b.id && a.block_size == b.block_size);
        close(fd);
    }
    CHECK(SC(34, AT_FDCWD, P("/tmp/vfs-mount"), 0700) == 0);
    CHECK(SC(40, P("vfs label\\raw"), P("/tmp/vfs-mount"), P("tmpfs"), 0, 0) == 0);
    long fd = open("/proc/mounts", 0);
    long count = SC(63, fd, P(buffer), sizeof(buffer)); CHECK(count > 0);
    CHECK(contains((char *)buffer, count, "vfs\\040label\\134raw /tmp/vfs-mount tmpfs rw,"));
    CHECK(contains((char *)buffer, count, " /var ext4 "));
    CHECK(contains((char *)buffer, count, " /dev/shm tmpfs "));
    close(fd);
    fd = open("/proc/self/mountinfo", 0);
    count = SC(63, fd, P(buffer), sizeof(buffer)); CHECK(count > 0);
    unsigned long parent, tmp_parent;
    unsigned long id = mount_id(count, " / /tmp/vfs-mount rw,relatime - tmpfs vfs\\040label\\134raw rw", &parent);
    CHECK(id != parent && parent == mount_id(count, " / /tmp rw,", &tmp_parent));
    CHECK(contains((char *)buffer, count, " / /proc ro,relatime - proc proc ro\n"));
    close(fd);
    long tmp = open("/tmp", O_DIRECTORY);
    struct stat info = statat(tmp, "vfs-mount", 0);
    CHECK(entry(tmp, "vfs-mount", 4, info.inode)); close(tmp);
    CHECK(SC(40, P("replacement"), P("/tmp/vfs-mount"), P("tmpfs"), 33, 0) == 0);
    fd = open("/proc/self/mountinfo", 0);
    count = SC(63, fd, P(buffer), sizeof(buffer)); CHECK(count > 0);
    CHECK(mount_id(count, " / /tmp/vfs-mount ro,relatime - tmpfs vfs\\040label\\134raw ro", &parent) == id);
    close(fd);
    CHECK(SC(39, P("/tmp/vfs-mount"), 0) == 0);
    fd = open("/proc/mounts", 0); count = SC(63, fd, P(buffer), sizeof(buffer)); CHECK(count > 0);
    CHECK(!contains((char *)buffer, count, " /tmp/vfs-mount tmpfs ")); close(fd);
    CHECK(SC(35, AT_FDCWD, P("/tmp/vfs-mount"), 0x200) == 0);
}
struct file_handle { unsigned bytes; int type; unsigned char data[128]; };

static void symlink_handle(long mount, int mount_id, const struct file_handle *target) {
    struct file_handle link = {sizeof(link.data), 0, {0}};
    struct file_handle followed = {sizeof(followed.data), 0, {0}};
    int id = 0;
    CHECK(SC(36, P("original"), mount, P("link")) == 0);
    CHECK(SC(NAME_TO_HANDLE_AT, mount, P("link"), P(&link), P(&id), 0) == 0 && id == mount_id);
    CHECK(SC(NAME_TO_HANDLE_AT, mount, P("link"), P(&followed), P(&id), AT_SYMLINK_FOLLOW) == 0);
    CHECK(id == mount_id && followed.bytes == target->bytes && followed.type == target->type);
    for (unsigned i = 0; i < followed.bytes; ++i) CHECK(followed.data[i] == target->data[i]);
    CHECK(SC(OPEN_BY_HANDLE_AT, mount, P(&link), 0) == -ELOOP);
    CHECK(SC(OPEN_BY_HANDLE_AT, mount, P(&link), O_RDWR | O_NOFOLLOW | O_TRUNC) == -ELOOP);
    CHECK(SC(OPEN_BY_HANDLE_AT, mount, P(&link), O_PATH | O_DIRECTORY) == -ENOTDIR);
    long fd = SC(OPEN_BY_HANDLE_AT, mount, P(&link), O_PATH | O_NOFOLLOW);
    CHECK(fd >= 0);
    struct stat info;
    CHECK(SC(80, fd, P(&info)) == 0 && (info.mode & 0170000) == 0120000);
    CHECK(SC(63, fd, P(buffer), 8) == -EBADF);
    CHECK(SC(35, mount, P("link"), 0) == 0);
    CHECK(SC(OPEN_BY_HANDLE_AT, mount, P(&link), O_PATH) == -ESTALE);
    CHECK(SC(78, fd, P(""), P(buffer), sizeof(buffer)) == 8);
    buffer[8] = 0;
    CHECK(equal((char *)buffer, "original"));
    close(fd);
}

static void inode_handles(void) {
    const char *directory = "/tmp/vfs-handle";
    const char *source = "/tmp/vfs-handle/original";
    const char *renamed = "/tmp/vfs-handle/renamed";
    struct file_handle file = {0};
    struct file_handle from_fd = {sizeof(from_fd.data), 0, {0}};
    struct file_handle dir = {sizeof(dir.data), 0, {0}};
    int mount_id = 0, other_id = 0;
    CHECK(SC(34, AT_FDCWD, P(directory), 0700) == 0);
    CHECK(SC(40, P("tmpfs"), P(directory), P("tmpfs"), 0, 0) == 0);
    long mount = open(directory, O_PATH | O_DIRECTORY);
    long other = open("/tmp", O_PATH | O_DIRECTORY);
    long first = SC(56, AT_FDCWD, P(source), O_RDWR | O_CREAT, 0600);
    CHECK(mount >= 0 && other >= 0 && first >= 0);
    CHECK(SC(64, first, P("data"), 4) == 4);
    CHECK(SC(NAME_TO_HANDLE_AT, AT_FDCWD, P(source), P(&file), P(&mount_id), 0) == -EOVERFLOW);
    CHECK(file.bytes > 0 && file.bytes <= sizeof(file.data));
    CHECK(SC(NAME_TO_HANDLE_AT, AT_FDCWD, P(source), P(&file), P(&mount_id), 0) == 0);
    CHECK(SC(NAME_TO_HANDLE_AT, first, P(""), P(&from_fd), P(&other_id), AT_EMPTY_PATH) == 0);
    CHECK(mount_id == other_id && file.bytes == from_fd.bytes && file.type == from_fd.type);
    for (unsigned i = 0; i < file.bytes; ++i) CHECK(file.data[i] == from_fd.data[i]);
    symlink_handle(mount, mount_id, &file);
    CHECK(SC(NAME_TO_HANDLE_AT, AT_FDCWD, P(directory), P(&dir), P(&other_id), 0) == 0 && mount_id == other_id);
    long directory_fd = SC(OPEN_BY_HANDLE_AT, mount, P(&dir), O_DIRECTORY);
    CHECK(directory_fd >= 0);
    close(directory_fd);
    CHECK(SC(OPEN_BY_HANDLE_AT, other, P(&file), 0) == -ESTALE);
    CHECK(SC(OPEN_BY_HANDLE_AT, mount, P(&file), O_DIRECTORY) == -ENOTDIR);
    CHECK(SC(OPEN_BY_HANDLE_AT, mount, P(&file), O_CREAT) == -EINVAL);
    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(146, 1000) == 0);
        CHECK(SC(OPEN_BY_HANDLE_AT, mount, P(&file), 0) == -EPERM);
        SC(94, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(276, AT_FDCWD, P(source), AT_FDCWD, P(renamed), 0) == 0);
    long reopened = SC(OPEN_BY_HANDLE_AT, mount, P(&file), 0);
    CHECK(reopened >= 0 && SC(63, reopened, P(buffer), 4) == 4);
    CHECK(buffer[0] == 'd' && buffer[3] == 'a');
    long truncated = SC(OPEN_BY_HANDLE_AT, mount, P(&file), O_RDWR | O_TRUNC);
    CHECK(truncated >= 0 && SC(63, truncated, P(buffer), 1) == 0);
    close(truncated);
    CHECK(SC(35, AT_FDCWD, P(renamed), 0) == 0);
    CHECK(SC(OPEN_BY_HANDLE_AT, mount, P(&file), 0) == -ESTALE);
    close(first);
    close(reopened);
    first = SC(56, AT_FDCWD, P(source), O_RDWR | O_CREAT, 0600);
    CHECK(first >= 0 && SC(OPEN_BY_HANDLE_AT, mount, P(&file), 0) == -ESTALE);
    close(first);
    close(mount);
    close(other);
    CHECK(SC(39, P(directory), 0) == 0);
    CHECK(SC(35, AT_FDCWD, P(directory), 0x200) == 0);
}

static void mount_symlink_policy(void) {
    const long remount = 32, no_symlink_follow = 256, status_flag = 0x2000;
    const char *mount = "/tmp/vfs-link-mount";
    const char *link = "/tmp/vfs-link-mount/link";
    const char *target = "/tmp/vfs-link-mount/target";
    const char *outside = "/tmp/vfs-outside-link";
    CHECK(SC(34, AT_FDCWD, P(mount), 0700) == 0);
    CHECK(SC(40, P("tmpfs"), P(mount), P("tmpfs"), no_symlink_follow, 0) == 0);
    long file = SC(56, AT_FDCWD, P(target), O_CREAT | O_RDWR, 0600);
    CHECK(file >= 0);
    CHECK(SC(36, P("target"), AT_FDCWD, P(link)) == 0);
    CHECK(SC(36, P(target), AT_FDCWD, P(outside)) == 0);
    CHECK(SC(56, AT_FDCWD, P(link), 0, 0) == -ELOOP);
    long through_outside = open(outside, 0);
    CHECK(through_outside >= 0);
    close(through_outside);
    struct stat info = statat(AT_FDCWD, link, 0x100);
    CHECK((info.mode & 0170000) == 0120000);
    CHECK(SC(78, AT_FDCWD, P(link), P(buffer), sizeof(buffer)) == 6);
    buffer[6] = 0;
    CHECK(equal((char *)buffer, "target"));
    struct statfs stats;
    CHECK(SC(43, P(mount), P(&stats)) == 0 && (stats.flags & status_flag));
    CHECK(SC(44, file, P(&stats)) == 0 && (stats.flags & status_flag));
    CHECK(SC(40, 0, P(mount), 0, remount, 0) == 0);
    CHECK(SC(44, file, P(&stats)) == 0 && !(stats.flags & status_flag));
    long through_link = open(link, 0);
    CHECK(through_link >= 0);
    close(through_link);
    CHECK(SC(40, 0, P(mount), 0, remount | no_symlink_follow, 0) == 0);
    CHECK(SC(56, AT_FDCWD, P(link), 0, 0) == -ELOOP);
    close(file);
    CHECK(SC(35, AT_FDCWD, P(outside), 0) == 0);
    CHECK(SC(39, P(mount), 0) == 0);
    CHECK(SC(35, AT_FDCWD, P(mount), 0x200) == 0);
}

static void open_tree_references(void) {
    const char *mount = "/tmp/vfs-open-tree";
    CHECK(SC(34, AT_FDCWD, P(mount), 0755) == 0);
    CHECK(SC(40, P("none"), P(mount), P("tmpfs"), 0, 0) == 0);
    CHECK(SC(OPEN_TREE, AT_FDCWD, P(mount), AT_RECURSIVE) == -EINVAL);
    CHECK(SC(OPEN_TREE, AT_FDCWD, P(mount), OPEN_TREE_CLONE) == -EOPNOTSUPP);
    CHECK(SC(OPEN_TREE, -1, P("invalid"), OPEN_TREE_CLONE) == -EBADF);
    CHECK(SC(OPEN_TREE, AT_FDCWD, P("/tmp/vfs-open-tree/missing"), OPEN_TREE_CLONE) == -ENOENT);
    CHECK(SC(OPEN_TREE, AT_FDCWD, P(mount), 2) == -EINVAL);
    CHECK(SC(OPEN_TREE, AT_FDCWD, P(""), 0) == -ENOENT);
    CHECK(SC(OPEN_TREE, AT_FDCWD, 0, AT_EMPTY_PATH) == -EFAULT);
    CHECK(SC(OPEN_TREE, -1, P(""), AT_EMPTY_PATH) == -EBADF);

    long directory = open(mount, O_DIRECTORY);
    long root = SC(OPEN_TREE, directory, P(""), AT_EMPTY_PATH | OPEN_TREE_CLOEXEC);
    CHECK(root >= 0 && SC(25, root, 1) == 1 && SC(25, root, 3) == O_PATH);
    CHECK(fstat(root).inode == fstat(directory).inode);
    close(directory);
    long by_path = SC(OPEN_TREE, -1, P(mount), 0);
    CHECK(by_path >= 0 && fstat(by_path).device == fstat(root).device);
    close(by_path);
    CHECK(SC(39, P(mount), 0) == -EBUSY);
    CHECK(SC(OPEN_TREE, root, P("missing"), 0) == -ENOENT);
    long file = openat(root, "file", O_CREAT | O_RDWR);
    CHECK(file >= 0 && SC(64, file, P("data"), 4) == 4);
    CHECK(SC(36, P("file"), root, P("link")) == 0);
    CHECK(SC(34, root, P("private"), 0700) == 0);
    CHECK(SC(147, -1, 1000, -1) == 0);
    CHECK(SC(OPEN_TREE, AT_FDCWD, P(mount), OPEN_TREE_CLONE) == -EPERM);
    CHECK(SC(OPEN_TREE, AT_FDCWD, P("/tmp/vfs-open-tree/private/missing"), 0) == -EACCES);
    long accessible = SC(OPEN_TREE, root, P("file"), 0);
    CHECK(accessible >= 0);
    close(accessible);
    CHECK(SC(147, -1, 0, -1) == 0);

    long reference = SC(OPEN_TREE, root, P("link"), AT_NO_AUTOMOUNT);
    long link = SC(OPEN_TREE, root, P("link"), AT_SYMLINK_NOFOLLOW);
    CHECK(reference >= 0 && link >= 0);
    long empty = SC(OPEN_TREE, file, P(""), AT_EMPTY_PATH);
    CHECK(empty >= 0 && SC(25, empty, 3) == O_PATH);
    struct stat info = fstat(file);
    CHECK(fstat(reference).inode == info.inode && fstat(empty).inode == info.inode);
    CHECK((fstat(link).mode & 0170000) == 0120000);
    CHECK(SC(63, reference, P(buffer), 1) == -EBADF);
    CHECK(openat(reference, ".", 0) == -ENOTDIR);

    close(file);
    CHECK(SC(35, root, P("file"), 0) == 0);
    CHECK(fstat(reference).links == 0 && fstat(empty).size == 4);
    close(link);
    close(root);
    CHECK(SC(39, P(mount), 0) == -EBUSY);
    close(reference);
    close(empty);
    CHECK(SC(39, P(mount), 0) == 0);
    CHECK(SC(35, AT_FDCWD, P(mount), 0x200) == 0);
}

static void inotify_unmount(void) {
    enum { init1 = 26, add_watch = 27, access = 1, unmount = 0x2000, ignored = 0x8000 };
    const long nonblocking = 0x800, again = 11;
    const char *mount = "/tmp/vfs-notify-mount";
    const char *file = "/tmp/vfs-notify-mount/file";
    CHECK(SC(34, AT_FDCWD, P(mount), 0700) == 0);
    CHECK(SC(40, P("tmpfs"), P(mount), P("tmpfs"), 0, 0) == 0);
    long fd = open(file, O_CREAT | O_RDWR);
    long notify = SC(init1, nonblocking);
    CHECK(notify >= 0);
    long watch = SC(add_watch, notify, P(file), access);
    CHECK(watch > 0);
    struct { int watch; unsigned mask, cookie, length; } events[2];
    CHECK(SC(39, P(mount), 0) == -EBUSY);
    CHECK(SC(63, notify, P(events), sizeof(events)) == -again);
    close(fd);
    CHECK(SC(39, P(mount), 0) == 0);
    CHECK(SC(63, notify, P(events), sizeof(events)) == sizeof(events));
    CHECK(events[0].watch == watch && events[0].mask == unmount);
    CHECK(events[1].watch == watch && events[1].mask == ignored);
    CHECK(events[0].cookie == 0 && events[0].length == 0);
    CHECK(events[1].cookie == 0 && events[1].length == 0);
    close(notify);
    CHECK(SC(35, AT_FDCWD, P(mount), 0x200) == 0);
}

static void mount_context(void) {
    const long set_flag = 0, set_string = 1, set_binary = 2, set_path = 3;
    const long set_path_empty = 4, set_fd = 5, create = 6, reconfigure = 7;
    const long cloexec = 1, from_empty = 4, no_symlink_follow = 0x200000;
    const char *path = "/tmp/vfs-detached";
    const char *file_path = "/tmp/vfs-detached/file";
    CHECK(SC(FSOPEN, P("invalid-filesystem"), 0) == -ENODEV);
    CHECK(SC(FSOPEN, P("tmpfs"), 2) == -EINVAL);
    CHECK(SC(34, AT_FDCWD, P(path), 0700) == 0);
    struct stat original = statat(AT_FDCWD, path, 0);
    long context = SC(FSOPEN, P("tmpfs"), cloexec);
    CHECK(context >= 0 && SC(25, context, 1) == 1);
    CHECK(SC(FSMOUNT, context, 0, 0) == -EBUSY);
    CHECK(SC(FSCONFIG, -1, set_flag, P("ro"), 0, 0) == -EINVAL);
    CHECK(SC(FSCONFIG, 12345, set_flag, P("ro"), 0, 0) == -EBADF);
    CHECK(SC(FSCONFIG, context, set_binary, P("size"), P("1"), 0) == -EINVAL);
    CHECK(SC(FSCONFIG, context, set_binary, P("size"), P("1"), 1) == -EOPNOTSUPP);
    CHECK(SC(FSCONFIG, context, set_path, P("source"), P(path), -1) == -EINVAL);
    CHECK(SC(FSCONFIG, context, set_path, P("source"), P(path), AT_FDCWD) == -EOPNOTSUPP);
    CHECK(SC(FSCONFIG, context, set_path_empty, P("source"), 0, AT_FDCWD) == -EINVAL);
    CHECK(SC(FSCONFIG, context, set_path_empty, P("source"), P(""), AT_FDCWD) == -EOPNOTSUPP);
    CHECK(SC(FSCONFIG, context, set_fd, P("source"), 0, -1) == -EINVAL);
    CHECK(SC(FSCONFIG, context, set_fd, P("source"), 0, context) == -EOPNOTSUPP);
    CHECK(SC(FSCONFIG, context, reconfigure, P("size"), 0, 0) == -EINVAL);
    CHECK(SC(FSCONFIG, context, 100, 0, 0, 0) == -EOPNOTSUPP);
    CHECK(SC(FSCONFIG, context, set_flag, P("ro"), 0, 0) == 0);
    CHECK(SC(FSCONFIG, context, set_flag, P("rw"), P("invalid"), 0) == -EINVAL);
    CHECK(SC(FSCONFIG, context, set_string, P("unknown"), P("bad"), 0) == -EINVAL);
    CHECK(SC(FSCONFIG, context, set_string, P("size"), P("64k"), 0) == 0);
    CHECK(SC(FSCONFIG, context, set_string, P("mode"), P("0750"), 0) == 0);
    CHECK(SC(FSCONFIG, context, set_string, P("source"), P("detached-test"), 0) == 0);
    CHECK(SC(FSCONFIG, context, create, 0, 0, 0) == 0);
    CHECK(SC(FSCONFIG, context, set_string, P("size"), P("32k"), 0) == -EBUSY);
    CHECK(SC(FSMOUNT, context, 0, 2) == -EINVAL);
    long mount = SC(FSMOUNT, context, cloexec, no_symlink_follow);
    CHECK(mount >= 0 && SC(25, mount, 1) == 1);
    CHECK(SC(FSMOUNT, context, 0, 0) == -EBUSY);
    close(context);

    struct stat detached = fstat(mount);
    CHECK(detached.device != original.device && (detached.mode & 0777) == 0750);
    struct statfs stats;
    CHECK(SC(44, mount, P(&stats)) == 0 && stats.kind == 0x01021994);
    CHECK(stats.blocks == 16 && (stats.flags & 0x2001) == 0x2001);
    CHECK(statat(AT_FDCWD, path, 0).device == original.device);
    CHECK(SC(MOVE_MOUNT, mount, P(""), AT_FDCWD, P("/tmp/vfs-missing-target"), from_empty) == -ENOENT);
    CHECK(SC(MOVE_MOUNT, mount, P(""), AT_FDCWD, P(path), from_empty | 0x1000) == -EINVAL);
    CHECK(statat(AT_FDCWD, path, 0).device == original.device);
    const unsigned to_empty = 0x40;
    CHECK(SC(MOVE_MOUNT, mount, P(""), -1, P(""), from_empty | to_empty) == -EBADF);
    long target = open(path, O_PATH | O_DIRECTORY);
    CHECK(SC(MOVE_MOUNT, mount, P(""), target, P(""), from_empty) == -ENOENT);
    CHECK(SC(MOVE_MOUNT, mount, P(""), target, P(""), from_empty | to_empty) == 0);
    CHECK(fstat(target).device == original.device);
    close(target);
    struct stat attached = statat(AT_FDCWD, path, 0);
    CHECK(attached.device == detached.device && attached.inode == detached.inode);
    CHECK(SC(MOVE_MOUNT, mount, P(""), AT_FDCWD, P(path), from_empty) == -EBUSY);
    CHECK(openat(AT_FDCWD, file_path, O_RDWR | O_CREAT) == -EROFS);
    CHECK(SC(39, P(path), 0) == -EBUSY);
    close(mount);
    long mounts = open("/proc/mounts", 0);
    long count = SC(63, mounts, P(buffer), sizeof(buffer));
    CHECK(count > 0 && contains((char *)buffer, count, "detached-test /tmp/vfs-detached tmpfs ro,"));
    close(mounts);
    CHECK(SC(39, P(path), 0) == 0);
    CHECK(statat(AT_FDCWD, path, 0).device == original.device);
    context = SC(FSOPEN, P("tmpfs"), 0);
    CHECK(context >= 0);
    CHECK(SC(FSCONFIG, context, set_flag, P("ro"), 0, 0) == 0);
    CHECK(SC(FSCONFIG, context, set_flag, P("rw"), 0, 0) == 0);
    CHECK(SC(FSCONFIG, context, set_string, P("uid"), P("1234"), 0) == 0);
    CHECK(SC(FSCONFIG, context, set_string, P("gid"), P("5678"), 0) == 0);
    CHECK(SC(FSCONFIG, context, create, 0, 0, 0) == 0);
    mount = SC(FSMOUNT, context, 0, 0);
    CHECK(mount >= 0);
    CHECK(SC(MOVE_MOUNT, mount, P(""), AT_FDCWD, P(path), from_empty) == 0);
    close(context);
    close(mount);
    attached = statat(AT_FDCWD, path, 0);
    CHECK(attached.device != detached.device && attached.uid == 1234 && attached.gid == 5678);
    long file = openat(AT_FDCWD, file_path, O_RDWR | O_CREAT);
    CHECK(file >= 0 && SC(64, file, P("live"), 4) == 4);
    close(file);
    CHECK(SC(39, P(path), 0) == 0);
    CHECK(openat(AT_FDCWD, file_path, O_RDWR) == -ENOENT);
    CHECK(SC(35, AT_FDCWD, P(path), 0x200) == 0);
}

static void reconfigure_tmpfs(void) {
    const char *path = "/tmp/vfs-reconfigure";
    const char *link = "/tmp/vfs-reconfigure-link";
    const long set_flag = 0, set_string = 1, reconfigure = 7;
    const long cloexec = 1, nofollow = 2, no_automount = 4, empty = 8;
    long archive = SC(FSPICK, AT_FDCWD, P("/"), 0);
    CHECK(archive >= 0);
    CHECK(SC(FSCONFIG, archive, reconfigure, 0, 0, 0) == 0);
    CHECK(SC(FSCONFIG, archive, set_flag, P("ro"), 0, 0) == 0);
    CHECK(SC(FSCONFIG, archive, reconfigure, 0, 0, 0) == 0);
    CHECK(SC(FSCONFIG, archive, set_flag, P("rw"), 0, 0) == 0);
    CHECK(SC(FSCONFIG, archive, reconfigure, 0, 0, 0) == -EROFS);
    close(archive);
    CHECK(SC(34, AT_FDCWD, P(path), 0755) == 0);
    CHECK(SC(40, P("none"), P(path), P("tmpfs"), 0, P("size=16k")) == 0);
    CHECK(SC(36, P(path), AT_FDCWD, P(link)) == 0);
    CHECK(SC(FSPICK, -1, P("invalid"), 0) == -EBADF);
    CHECK(SC(FSPICK, AT_FDCWD, P("/tmp/vfs-reconfigure/missing"), 0) == -ENOENT);
    CHECK(SC(FSPICK, AT_FDCWD, P(path), 16) == -EINVAL);
    CHECK(SC(FSPICK, AT_FDCWD, P(link), nofollow) == -EINVAL);
    CHECK(SC(147, -1, 1000, -1) == 0);
    CHECK(SC(FSPICK, AT_FDCWD, P(path), 0) == -EPERM);
    CHECK(SC(147, -1, 0, -1) == 0);
    long context = SC(FSPICK, AT_FDCWD, P(link), cloexec | no_automount);
    CHECK(context >= 0 && SC(25, context, 1) == 1);
    CHECK(SC(FSMOUNT, context, 0, 0) == -EBUSY);
    CHECK(SC(FSCONFIG, context, set_string, P("size"), P("32k"), 0) == 0);
    unsigned mode = statat(AT_FDCWD, path, 0).mode;
    CHECK(SC(FSCONFIG, context, set_string, P("mode"), P("0500"), 0) == 0);
    struct statfs stats;
    CHECK(SC(43, P(path), P(&stats)) == 0 && stats.blocks == 4);
    CHECK(SC(FSCONFIG, context, reconfigure, 0, 0, 0) == 0);
    CHECK(SC(43, P(path), P(&stats)) == 0 && stats.blocks == 8);
    CHECK(statat(AT_FDCWD, path, 0).mode == mode);

    long root = open(path, O_PATH | O_DIRECTORY);
    long writer = openat(root, "file", O_CREAT | O_RDWR);
    CHECK(writer >= 0 && SC(64, writer, P(buffer), sizeof(buffer)) == sizeof(buffer));
    CHECK(SC(64, writer, P(buffer), sizeof(buffer)) == sizeof(buffer));
    CHECK(SC(FSCONFIG, context, set_string, P("size"), P("4k"), 0) == 0);
    CHECK(SC(FSCONFIG, context, reconfigure, 0, 0, 0) == -EINVAL);
    CHECK(SC(43, P(path), P(&stats)) == 0 && stats.blocks == 8);
    close(context);
    CHECK(SC(FSPICK, writer, P(""), empty) == -EINVAL);
    context = SC(FSPICK, root, P(""), empty);
    CHECK(context >= 0);
    CHECK(SC(FSCONFIG, context, set_flag, P("ro"), 0, 0) == 0);
    CHECK(SC(FSCONFIG, context, reconfigure, 0, 0, 0) == -EBUSY);
    close(context);
    close(writer);
    context = SC(FSPICK, root, P(""), empty);
    CHECK(context >= 0);
    close(root);
    CHECK(SC(FSCONFIG, context, set_flag, P("ro"), 0, 0) == 0);
    CHECK(SC(FSCONFIG, context, reconfigure, 0, 0, 0) == 0);
    CHECK(SC(43, P(path), P(&stats)) == 0 && (stats.flags & 1));
    CHECK(SC(FSCONFIG, context, set_flag, P("rw"), 0, 0) == 0);
    CHECK(SC(FSCONFIG, context, reconfigure, 0, 0, 0) == 0);
    CHECK(SC(43, P(path), P(&stats)) == 0 && !(stats.flags & 1));
    CHECK(SC(39, P(path), 0) == -EBUSY);
    close(context);
    CHECK(SC(39, P(path), 0) == 0);
    CHECK(SC(35, AT_FDCWD, P(link), 0) == 0);
    CHECK(SC(35, AT_FDCWD, P(path), 0x200) == 0);
}

static void sparse_seek(void) {
    const char *path = "/dev/shm/vfs-sparse";
    const long page = 4096, data = 3, hole = 4;
    const long keep_size = 1, punch = 2, enxio = 6;
    long fd = SC(56, AT_FDCWD, P(path), O_CREAT | O_RDWR, 0600);
    CHECK(fd >= 0 && SC(46, fd, 18 * page) == 0);
    CHECK(SC(67, fd, P(buffer), sizeof(buffer), 0) == sizeof(buffer));
    CHECK(SC(62, fd, 0, data) == -enxio);
    CHECK(SC(62, fd, 0, hole) == 0);
    CHECK(SC(68, fd, P("x"), 1, page + 17) == 1);
    CHECK(SC(68, fd, P("\0"), 1, 17 * page + 5) == 1);
    CHECK(SC(62, fd, 0, data) == page);
    CHECK(SC(62, fd, page + 17, data) == page + 17);
    CHECK(SC(62, fd, page + 17, hole) == 2 * page);
    CHECK(SC(62, fd, 2 * page, data) == 17 * page);
    CHECK(SC(62, fd, 17 * page, hole) == 18 * page);
    CHECK(SC(62, fd, 18 * page, hole) == -enxio);
    CHECK(SC(62, fd, -1, data) == -enxio);
    CHECK(SC(62, fd, 0, 1) == 18 * page);

    CHECK(SC(47, fd, keep_size, 4 * page, page) == 0);
    CHECK(SC(62, fd, 2 * page, data) == 17 * page);
    CHECK(SC(68, fd, P("a"), 1, 4 * page + 1) == 1);
    CHECK(SC(62, fd, 2 * page, data) == 4 * page);
    CHECK(SC(47, fd, keep_size | punch, 4 * page + 1, page - 2) == 0);
    CHECK(SC(62, fd, 2 * page, data) == 4 * page);
    CHECK(SC(47, fd, keep_size | punch, 4 * page, page) == 0);
    CHECK(SC(62, fd, 2 * page, data) == 17 * page);

    long address = SC(222, 0, 18 * page, 3, 1, fd, 0);
    CHECK(address > 0);
    volatile char *mapped = (volatile char *)address;
    CHECK(mapped[7 * page] == 0);
    mapped[9 * page] = 'm';
    CHECK(SC(62, fd, 2 * page, data) == 7 * page);
    CHECK(SC(62, fd, 7 * page, hole) == 8 * page);
    CHECK(SC(62, fd, 8 * page, data) == 9 * page);
    CHECK(SC(215, address, 18 * page) == 0);
    CHECK(SC(46, fd, 3 * page) == 0 && SC(46, fd, 18 * page) == 0);
    CHECK(SC(62, fd, 2 * page, data) == -enxio);
    CHECK(SC(35, AT_FDCWD, P(path), 0) == 0);
    close(fd);
}

static void execution(void) {
    long child = SC(220, 17, 0, 0, 0, 0); CHECK(child >= 0);
    if (child == 0) {
        const char *args[] = {"linux-vfs", "again", 0};
        SC(221, P("bin/linux-vfs"), P(args), 0);
        fail(__LINE__);
    }
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child && status == (42 << 8));
}
int vfs_main(const char *mode) {
    if (mode && equal(mode, "done")) return 42;
    if (mode && equal(mode, "again")) {
        const char *args[] = {"linux-vfs", "done", 0};
        SC(221, P("/proc/self/exe"), P(args), 0);
        fail(__LINE__);
    }
    directories(); links(); directory_state(); native_handles(); mounts(); inode_handles();
    inotify_unmount();
    mount_symlink_policy(); open_tree_references(); mount_context(); reconfigure_tmpfs(); sparse_seek(); execution();
    return 42;
}
