// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// MBR partition block devices exposed as /dev/vda, /dev/vda1, and /dev/vda2.

extern long block_syscall(long number, const long arguments[6]);
#define P(value) ((long)(value))
#define SC(number, ...) block_syscall(number, (long[6]){__VA_ARGS__})
#define CHECK(condition) do { if (!(condition)) block_fail(__LINE__); } while (0)

#define AT_FDCWD (-100)
#define O_RDONLY 0
#define O_WRONLY 1
#define O_RDWR 2
#define O_CREAT 0x40
#define O_EXCL 0x80
#define O_TRUNC 0x200
#define SEEK_SET 0
#define SEEK_END 2
#define BLKGETSIZE64 0x80081272
#define BLKSSZGET 0x1268
#define S_IFMT 0170000
#define S_IFBLK 0060000
#define S_IFCHR 0020000
#define ENOENT 2
#define EACCES 13
#define EBUSY 16
#define EEXIST 17
#define ENXIO 6
#define EROFS 30
#define BLKROGET 0x125e
#define LOOP_SET_FD 0x4c00
#define LOOP_CLR_FD 0x4c01
#define LOOP_GET_STATUS64 0x4c05
#define LOOP_CHANGE_FD 0x4c06
#define LOOP_SET_CAPACITY 0x4c07
#define LOOP_CONFIGURE 0x4c0a
#define LOOP_CTL_ADD 0x4c80
#define LOOP_CTL_REMOVE 0x4c81
#define LOOP_CTL_GET_FREE 0x4c82
#define LO_FLAGS_READ_ONLY 1
#define LO_FLAGS_AUTOCLEAR 4
#define MS_RDONLY 1
#define MS_REMOUNT 32
#define MS_NOSYMFOLLOW 256
#define ST_NOSYMFOLLOW 0x2000
#define ELOOP 40
#define EINVAL 22
#define ENOSPC 28

struct stat {
    unsigned long device, inode;
    unsigned mode, links, uid, gid;
    unsigned long rdev, pad;
    long size;
    int block_size, block_padding;
    long blocks;
    long accessed_seconds, accessed_nanoseconds;
    long modified_seconds, modified_nanoseconds;
    long changed_seconds, changed_nanoseconds;
    long reserved[2];
};

static char buffer[4096];

static unsigned long read_le32(const char *bytes) {
    return (unsigned char)bytes[0] | (unsigned char)bytes[1] << 8
        | (unsigned char)bytes[2] << 16 | (unsigned long)(unsigned char)bytes[3] << 24;
}

static unsigned long read_le64(const char *bytes) {
    return read_le32(bytes) | read_le32(bytes + 4) << 32;
}

static void write_text(const char *text, unsigned long length) {
    SC(64, 1, P(text), length);
}

static void block_fail(unsigned line) {
    char text[] = "Block assertion line 0000\n";
    for (unsigned i = 0; i < 4; ++i) {
        text[sizeof(text) - 3 - i] = '0' + line % 10;
        line /= 10;
    }
    write_text(text, sizeof(text) - 1);
    SC(94, 1);
    for (;;) {}
}

static long open_path(const char *path, int flags) {
    return SC(56, AT_FDCWD, P(path), flags, 0);
}

static unsigned long device_size(long fd) {
    unsigned long size = 0;
    CHECK(SC(29, fd, BLKGETSIZE64, P(&size)) == 0);
    unsigned long signed_request_size = 0;
    CHECK(SC(29, fd, (long)(int)BLKGETSIZE64, P(&signed_request_size)) == 0);
    CHECK(signed_request_size == size);
    return size;
}

static void check_basic(const char *path, unsigned long size, unsigned long start) {
    long fd = open_path(path, O_RDONLY);
    CHECK(fd >= 0);
    CHECK(device_size(fd) == size);
    int sector = 0;
    CHECK(SC(29, fd, BLKSSZGET, P(&sector)) == 0);
    CHECK(sector == 512);
    struct stat info;
    CHECK(SC(80, fd, P(&info)) == 0);
    CHECK((info.mode & S_IFMT) == S_IFBLK);
    CHECK(SC(63, fd, P(buffer), 8) == 8);
    CHECK(SC(67, fd, P(buffer), 8, 0) == 8);
    if (start == 0) {
        CHECK(buffer[0] == 'A');
    } else {
        CHECK(buffer[0] == 'A' && buffer[7] == (start == 0x200000 ? '2' : '1'));
    }
    CHECK(SC(57, fd) == 0);
}

struct loop_info64 {
    unsigned long device, inode, rdevice, offset, limit;
    unsigned number, encryption, key_size, flags;
    char name[64], crypt_name[64], key[32];
    unsigned long init[2];
};

struct loop_config {
    unsigned fd, block_size;
    struct loop_info64 info;
    unsigned long reserved[8];
};

enum {
    DISK_READS = 0, DISK_READ_SECTORS = 2, DISK_WRITES = 4, DISK_WRITE_SECTORS = 6,
    DISK_ACTIVE = 8, DISK_BUSY_MS = 9, DISK_WEIGHTED_MS = 10, DISK_FLUSHES = 15,
    DISK_FIELDS = 17,
};

static void read_disk_stats(long fd, unsigned long stats[DISK_FIELDS]) {
    char text[512];
    long length = SC(67, fd, P(text), sizeof(text), 0);
    CHECK(length > 0 && length < (long)sizeof(text) && text[length - 1] == '\n');
    long index = 0;
    for (unsigned field = 0; field < DISK_FIELDS; ++field) {
        while (index < length && text[index] == ' ')
            ++index;
        CHECK(index < length && text[index] >= '0' && text[index] <= '9');
        unsigned long value = 0;
        while (index < length && text[index] >= '0' && text[index] <= '9')
            value = value * 10 + text[index++] - '0';
        stats[field] = value;
    }
    CHECK(index == length - 1);
}

static void check_loop_attribute(const char *path, const char *expected, unsigned length) {
    long fd = open_path(path, O_RDONLY);
    CHECK(fd >= 0);
    char text[128];
    CHECK(SC(63, fd, P(text), sizeof(text)) == length);
    for (unsigned i = 0; i < length; ++i)
        CHECK(text[i] == expected[i]);
    CHECK(SC(57, fd) == 0);
}

static void check_loop(void) {
    const char *path = "/tmp/arona-loop-data";
    long control = open_path("/dev/loop-control", O_RDWR);
    CHECK(control >= 0);
    struct stat info;
    CHECK(SC(80, control, P(&info)) == 0);
    CHECK((info.mode & S_IFMT) == S_IFCHR && info.rdev == ((10 << 8) | 237));
    CHECK(SC(29, control, LOOP_CTL_GET_FREE, 0) >= 0);
    CHECK(SC(29, control, LOOP_CTL_ADD, 471) == 471);
    CHECK(SC(29, control, LOOP_CTL_ADD, 471) == -EEXIST);
    const char *stat_path = "/sys/block/loop471/stat";
    long stats_fd = open_path(stat_path, O_RDONLY);
    CHECK(stats_fd >= 0);
    struct stat stats_info;
    CHECK(SC(80, stats_fd, P(&stats_info)) == 0);
    unsigned long before[DISK_FIELDS], after[DISK_FIELDS];
    read_disk_stats(stats_fd, before);
    for (unsigned field = 0; field < DISK_FIELDS; ++field)
        CHECK(before[field] == 0);

    long loop = open_path("/dev/loop471", O_RDWR);
    CHECK(loop >= 0);
    CHECK(SC(80, loop, P(&info)) == 0);
    CHECK((info.mode & S_IFMT) == S_IFBLK && info.rdev == ((7 << 8) | 215 | (1 << 20)));
    CHECK(SC(29, control, LOOP_CTL_REMOVE, 471) == -EBUSY);
    struct loop_info64 status;
    CHECK(SC(29, loop, LOOP_GET_STATUS64, P(&status)) == -ENXIO);

    long image = SC(56, AT_FDCWD, P(path), O_RDWR | O_CREAT | O_EXCL, 0600);
    CHECK(image >= 0 && SC(80, image, P(&info)) == 0);
    for (unsigned i = 0; i < 3072; ++i)
        buffer[i] = (char)(i % 199);
    CHECK(SC(64, image, P(buffer), 3072) == 3072);
    long inspect = open_path(path, O_RDONLY);
    CHECK(inspect >= 0);
    static struct loop_config config = {
        .block_size = 1000,
        .info = { .offset = 512, .limit = 1536, .name = "data-window" },
    };
    config.fd = (unsigned)image;
    CHECK(SC(29, loop, LOOP_CONFIGURE, P(&config)) == -EINVAL);
    CHECK(SC(29, loop, LOOP_GET_STATUS64, P(&status)) == -ENXIO);
    config.block_size = 1024;
    CHECK(SC(29, loop, LOOP_CONFIGURE, P(&config)) == 0);
    CHECK(SC(29, loop, LOOP_SET_FD, image) == -EBUSY);
    CHECK(SC(29, loop, LOOP_CHANGE_FD, image) == -EINVAL);
    check_loop_attribute("/sys/block/loop471/size", "3\n", 2);
    check_loop_attribute("/sys/block/loop471/loop/offset", "512\n", 4);
    check_loop_attribute("/sys/block/loop471/loop/sizelimit", "1536\n", 5);
    CHECK(SC(46, image, 1536) == 0);
    CHECK(device_size(loop) == 1536);
    CHECK(SC(29, loop, LOOP_SET_CAPACITY, 0) == 0);
    CHECK(device_size(loop) == 1024);
    check_loop_attribute("/sys/block/loop471/size", "2\n", 2);
    CHECK(SC(68, loop, P("abcd"), 4, 1022) == 2);
    CHECK(SC(68, loop, P("x"), 1, 1024) == -ENOSPC);
    CHECK(SC(46, image, 3072) == 0);
    CHECK(SC(29, loop, LOOP_SET_CAPACITY, 0) == 0);
    CHECK(SC(57, image) == 0);
    CHECK(SC(35, AT_FDCWD, P(path), 0) == 0);

    CHECK(SC(29, loop, LOOP_GET_STATUS64, P(&status)) == 0);
    CHECK(status.number == 471 && status.device == info.device && status.inode == info.inode);
    CHECK(status.offset == 512 && status.limit == 1536 && status.flags == 0);
    CHECK(status.name[0] == 'd' && status.name[10] == 'w' && status.name[11] == 0);
    CHECK(device_size(loop) == 1536 && SC(62, loop, 0, SEEK_END) == 1536);
    CHECK(open_path("/dev/loop471", O_WRONLY | O_CREAT | O_EXCL) == -EEXIST);
    int block_size = 0;
    CHECK(SC(29, loop, BLKSSZGET, P(&block_size)) == 0 && block_size == 1024);
    CHECK(SC(67, loop, P(buffer), 8, 1532) == 4);
    for (unsigned i = 0; i < 4; ++i)
        CHECK(buffer[i] == 0);
    CHECK(SC(67, loop, P(buffer), 4, 1022) == 4);
    CHECK(buffer[0] == 'a' && buffer[1] == 'b' && buffer[2] == 0 && buffer[3] == 0);
    CHECK(SC(67, loop, P(buffer), 8, 1536) == 0);
    long writer = open_path("/dev/loop471", O_WRONLY | O_CREAT | O_TRUNC);
    CHECK(writer >= 0 && device_size(writer) == 1536);
    CHECK(SC(68, writer, P("abc"), 3, 7) == 3);
    CHECK(SC(57, writer) == 0);
    CHECK(SC(82, loop) == 0);
    CHECK(SC(67, inspect, P(buffer), 5, 518) == 5);
    CHECK((unsigned char)buffer[0] == 518 % 199 && (unsigned char)buffer[4] == 522 % 199);
    CHECK(buffer[1] == 'a' && buffer[2] == 'b' && buffer[3] == 'c');
    read_disk_stats(stats_fd, before);
    CHECK(SC(67, loop, P(buffer), 512, 512) == 512);
    CHECK(SC(68, loop, P(buffer), 512, 512) == 512);
    CHECK(SC(82, loop) == 0);
    read_disk_stats(stats_fd, after);
    CHECK(after[DISK_ACTIVE] == 0 && after[DISK_BUSY_MS] >= before[DISK_BUSY_MS]);
    CHECK(after[DISK_WEIGHTED_MS] >= after[DISK_BUSY_MS]);
    CHECK(after[DISK_READS] == before[DISK_READS] + 1);
    CHECK(after[DISK_WRITES] == before[DISK_WRITES] + 1);
    CHECK(after[DISK_READ_SECTORS] == before[DISK_READ_SECTORS] + 1);
    CHECK(after[DISK_WRITE_SECTORS] == before[DISK_WRITE_SECTORS] + 1);
    CHECK(after[DISK_FLUSHES] == before[DISK_FLUSHES] + 1);

    long second = open_path("/dev/loop471", O_RDWR);
    CHECK(second >= 0);
    CHECK(SC(29, loop, LOOP_CLR_FD, 0) == 0);
    CHECK(SC(57, loop) == 0);
    CHECK(SC(29, second, LOOP_GET_STATUS64, P(&status)) == 0);
    CHECK(status.flags == LO_FLAGS_AUTOCLEAR && device_size(second) == 1536);
    CHECK(SC(57, second) == 0);
    loop = open_path("/dev/loop471", O_RDWR);
    CHECK(loop >= 0);
    CHECK(SC(29, loop, LOOP_GET_STATUS64, P(&status)) == -ENXIO);
    CHECK(SC(29, loop, LOOP_SET_FD, inspect) == 0);
    CHECK(SC(57, inspect) == 0);
    int read_only = 0;
    CHECK(SC(29, loop, BLKROGET, P(&read_only)) == 0 && read_only == 1);
    CHECK(SC(29, loop, LOOP_GET_STATUS64, P(&status)) == 0 && status.flags == LO_FLAGS_READ_ONLY);
    CHECK(SC(68, loop, P("x"), 1, 0) == -EROFS);
    read_disk_stats(stats_fd, before);
    CHECK(before[DISK_WRITES] == after[DISK_WRITES]);
    CHECK(before[DISK_WRITE_SECTORS] == after[DISK_WRITE_SECTORS]);
    const char *replacement_path = "/tmp/arona-loop-replacement";
    long replacement = SC(56, AT_FDCWD, P(replacement_path), O_CREAT | O_RDWR, 0600);
    CHECK(replacement >= 0);
    CHECK(SC(46, replacement, 512) == 0);
    CHECK(SC(29, loop, LOOP_CHANGE_FD, replacement) == -EINVAL);
    CHECK(device_size(loop) == 3072);
    CHECK(SC(46, replacement, 3072) == 0);
    CHECK(SC(68, replacement, P("new"), 3, 0) == 3);
    CHECK(SC(29, loop, LOOP_CHANGE_FD, replacement) == 0);
    CHECK(SC(57, replacement) == 0);
    CHECK(SC(67, loop, P(buffer), 3, 0) == 3);
    CHECK(buffer[0] == 'n' && buffer[1] == 'e' && buffer[2] == 'w');
    check_loop_attribute("/sys/block/loop471/ro", "1\n", 2);
    check_loop_attribute("/sys/block/loop471/loop/backing_file",
                         "/tmp/arona-loop-replacement\n", sizeof("/tmp/arona-loop-replacement\n") - 1);
    CHECK(SC(35, AT_FDCWD, P(replacement_path), 0) == 0);
    CHECK(SC(29, loop, LOOP_CLR_FD, 0) == 0);
    CHECK(SC(57, loop) == 0);
    CHECK(SC(29, control, LOOP_CTL_REMOVE, 471) == 471);
    CHECK(open_path("/dev/loop471", O_RDWR) == -ENOENT);
    CHECK(open_path(stat_path, O_RDONLY) == -ENOENT);
    CHECK(SC(29, control, LOOP_CTL_ADD, 471) == 471);
    long replacement_stats = open_path(stat_path, O_RDONLY);
    CHECK(replacement_stats >= 0);
    CHECK(SC(80, replacement_stats, P(&info)) == 0 && info.inode != stats_info.inode);
    read_disk_stats(replacement_stats, after);
    for (unsigned field = 0; field < DISK_FIELDS; ++field)
        CHECK(after[field] == 0);
    read_disk_stats(stats_fd, after);
    CHECK(after[DISK_WRITE_SECTORS] == before[DISK_WRITE_SECTORS]);
    CHECK(SC(57, replacement_stats) == 0 && SC(57, stats_fd) == 0);
    CHECK(SC(29, control, LOOP_CTL_REMOVE, 471) == 471);
    CHECK(SC(57, control) == 0);
}

static void check_image_attributes(long file, int indirect) {
    struct stat info;
    CHECK(SC(80, file, P(&info)) == 0);
    CHECK((info.mode & 0777) == 0640);
    CHECK(info.accessed_seconds == 1000 && info.modified_seconds == 2000);
    CHECK(info.accessed_nanoseconds == (indirect ? 0 : 123456789));
    CHECK(info.modified_nanoseconds == (indirect ? 0 : 987654321));
    if (indirect)
        CHECK(info.changed_nanoseconds == 0);
}

static int mount_table_contains(const char *path, const char *entry) {
    long file = open_path(path, O_RDONLY);
    CHECK(file >= 0);
    long count = SC(63, file, P(buffer), sizeof(buffer));
    CHECK(count > 0 && SC(57, file) == 0);
    for (long start = 0; start < count; ++start) {
        long offset = 0;
        while (entry[offset] && start + offset < count && buffer[start + offset] == entry[offset])
            ++offset;
        if (!entry[offset])
            return 1;
    }
    return 0;
}

static long prepare_loop_context(const char *filesystem, const char *source, const char *access) {
    long context = SC(430, P(filesystem), 0);
    CHECK(context >= 0);
    CHECK(SC(431, context, 1, P("source"), P(source), 0) == 0);
    if (access)
        CHECK(SC(431, context, 0, P(access), 0, 0) == 0);
    CHECK(SC(431, context, 6, 0, 0, 0) == 0);
    return context;
}

static long loop_mount_fd(long context, unsigned long magic, int read_only) {
    long mount = SC(432, context, 1, 0);
    CHECK(mount >= 0 && SC(25, mount, 1) == 1);
    CHECK(SC(57, context) == 0);
    unsigned long stats[15];
    CHECK(SC(44, mount, P(stats)) == 0 && stats[0] == magic);
    CHECK((stats[10] & MS_RDONLY) == (unsigned long)read_only);
    return mount;
}

static void attach_loop_context(const char *filesystem, const char *source, const char *target) {
    long context = prepare_loop_context(filesystem, source, 0);
    CHECK(open_path(source, O_RDWR | O_EXCL) == -EBUSY);
    CHECK(SC(57, context) == 0);
    CHECK(SC(39, P(target), 0) == -EINVAL);

    long available = open_path(source, O_RDWR | O_EXCL);
    CHECK(available >= 0 && SC(57, available) == 0);
    context = prepare_loop_context(filesystem, source, 0);
    long mount = loop_mount_fd(context, 0xef53, 0);
    CHECK(SC(429, mount, P(""), AT_FDCWD, P("/tmp/loop-missing-target"), 4) == -ENOENT);
    CHECK(open_path(source, O_RDWR | O_EXCL) == -EBUSY);
    CHECK(SC(429, mount, P(""), AT_FDCWD, P(target), 4) == 0);
    CHECK(SC(39, P(target), 0) == -EBUSY);
    CHECK(SC(57, mount) == 0);
}

static void mount_loop_image(const char *image_path, const char *filesystem, int indirect,
                             const char *mount_entry, const char *mount_info) {
    const char *target = "/tmp/loop-mount";
    const char *inside = "/tmp/loop-mount/persistent";
    const char *alias = "/tmp/loop-alias";
    long image = open_path(image_path, O_RDWR);
    long device = open_path("/dev/loop0", O_RDWR);
    CHECK(image >= 0 && device >= 0);
    CHECK(SC(34, AT_FDCWD, P(target), 0700) == 0);
    CHECK(SC(36, P("/dev/loop0"), AT_FDCWD, P(alias)) == 0);
    CHECK(SC(29, device, LOOP_SET_FD, image) == 0);
    CHECK(SC(57, image) == 0);
    long exclusive = open_path(alias, O_RDWR | O_EXCL);
    CHECK(exclusive >= 0);
    long copy = SC(23, exclusive);
    CHECK(copy >= 0 && SC(57, exclusive) == 0);
    CHECK(open_path("/dev/loop0", O_RDONLY | O_EXCL) == -EBUSY);
    CHECK(SC(40, P(alias), P(target), P(filesystem), 0, 0) == -EBUSY);
    CHECK(SC(57, copy) == 0);
    const char *wrong_type = indirect ? "ext4" : "ext2";
    CHECK(SC(40, P(alias), P(target), P(wrong_type), 0, 0) == -EINVAL);
    CHECK(open_path(inside, O_RDONLY) == -ENOENT);
    CHECK(SC(29, device, LOOP_SET_CAPACITY, 0) == 0);
    long stats_fd = open_path("/sys/block/loop0/stat", O_RDONLY);
    unsigned long before[DISK_FIELDS], mounted[DISK_FIELDS], written[DISK_FIELDS];
    CHECK(stats_fd >= 0);
    read_disk_stats(stats_fd, before);
    attach_loop_context(filesystem, alias, target);
    read_disk_stats(stats_fd, mounted);
    CHECK(mounted[DISK_READS] > before[DISK_READS]);
    CHECK(mounted[DISK_READ_SECTORS] > before[DISK_READ_SECTORS]);
    CHECK(mount_table_contains("/proc/mounts", mount_entry));
    CHECK(open_path(alias, O_RDWR | O_EXCL) == -EBUSY);
    CHECK(SC(29, device, LOOP_SET_CAPACITY, 0) == -EBUSY);
    long file = SC(56, AT_FDCWD, P(inside), O_RDWR | O_CREAT, 0600);
    CHECK(file >= 0);
    CHECK(SC(64, file, P("loop"), 4) == 4);
    if (indirect) {
        CHECK(SC(68, file, P("single"), 6, 12 * 1024) == 6);
        CHECK(SC(68, file, P("double"), 6, (12 + 256) * 1024) == 6);
        long triple = (12 + 256 + 65536) * 1024;
        CHECK(SC(68, file, P("triple"), 6, triple) == 6);
        CHECK(SC(68, file, P("tail"), 4, triple + 1024) == 4);
        CHECK(SC(82, file) == 0);
        CHECK(SC(46, file, triple + 6) == 0);
    }
    CHECK(SC(indirect ? 82 : 83, file) == 0);
    read_disk_stats(stats_fd, written);
    CHECK(written[DISK_WRITES] > mounted[DISK_WRITES]);
    CHECK(written[DISK_WRITE_SECTORS] > mounted[DISK_WRITE_SECTORS]);
    CHECK(written[DISK_BUSY_MS] >= mounted[DISK_BUSY_MS]);
    CHECK(SC(57, stats_fd) == 0);
    const long times[2][2] = {{1000, 123456789}, {2000, 987654321}};
    CHECK(SC(88, AT_FDCWD, P(inside), P(times), 0) == 0);
    CHECK(SC(53, AT_FDCWD, P(inside), 0640) == 0);
    check_image_attributes(file, indirect);
    const char *link = "/tmp/loop-mount/link";
    CHECK(SC(36, P("persistent"), AT_FDCWD, P(link)) == 0);
    CHECK(SC(40, 0, P(target), 0, MS_REMOUNT | MS_NOSYMFOLLOW, 0) == 0);
    CHECK(open_path(link, O_RDONLY) == -ELOOP);
    unsigned long stats[15];
    CHECK(SC(44, file, P(stats)) == 0 && (stats[10] & ST_NOSYMFOLLOW));
    CHECK(SC(40, 0, P(target), 0, MS_REMOUNT, 0) == 0);
    long through_link = open_path(link, O_RDONLY);
    CHECK(through_link >= 0 && SC(57, through_link) == 0);
    CHECK(SC(35, AT_FDCWD, P(link), 0) == 0);
    CHECK(SC(39, P(target), 0) == -EBUSY);
    CHECK(SC(57, file) == 0);
    CHECK(SC(29, device, LOOP_CLR_FD, 0) == 0);
    CHECK(SC(57, device) == 0);
    CHECK(SC(39, P(target), 0) == 0);
    CHECK(!mount_table_contains("/proc/mounts", " /tmp/loop-mount "));

    device = open_path("/dev/loop0", O_RDWR);
    CHECK(device >= 0);
    struct loop_info64 info;
    CHECK(SC(29, device, LOOP_GET_STATUS64, P(&info)) == -ENXIO);
    image = open_path(image_path, indirect ? O_RDONLY : O_RDWR);
    CHECK(image >= 0);
    CHECK(SC(29, device, LOOP_SET_FD, image) == 0);
    CHECK(SC(57, image) == 0);
    CHECK(SC(40, P(alias), P(target), P(filesystem), MS_RDONLY, 0) == 0);
    CHECK(mount_table_contains("/proc/self/mountinfo", mount_info));
    CHECK(open_path(inside, O_RDWR) == -EROFS);
    file = open_path(inside, O_RDONLY);
    CHECK(file >= 0);
    check_image_attributes(file, indirect);
    CHECK(SC(63, file, P(buffer), 4) == 4);
    CHECK(buffer[0] == 'l' && buffer[1] == 'o' && buffer[2] == 'o' && buffer[3] == 'p');
    if (indirect) {
        CHECK(SC(67, file, P(buffer), 6, 12 * 1024) == 6 && buffer[0] == 's');
        CHECK(SC(67, file, P(buffer), 6, (12 + 256) * 1024) == 6 && buffer[0] == 'd');
        long triple = (12 + 256 + 65536) * 1024;
        CHECK(SC(67, file, P(buffer), 6, triple) == 6 && buffer[0] == 't');
        CHECK(SC(67, file, P(buffer), 1, triple + 6) == 0);
        CHECK(SC(67, file, P(buffer), 6, 13 * 1024) == 6 && buffer[0] == 0 && buffer[5] == 0);
    }
    CHECK(SC(57, file) == 0);
    CHECK(SC(39, P(target), 0) == 0);
    CHECK(SC(29, device, LOOP_CLR_FD, 0) == 0);
    CHECK(SC(57, device) == 0);
    CHECK(SC(35, AT_FDCWD, P(alias), 0) == 0);
    CHECK(SC(35, AT_FDCWD, P(target), 0x200) == 0);
}

static void fat_image_mode(void) {
    const char *target = "/tmp/loop-mount";
    const char *inside = "/tmp/loop-mount/mode";
    const char *node = "/dev/loop0";
    long image = open_path("/var/loop.fat32", O_RDWR);
    long device = open_path(node, O_RDWR);
    CHECK(image >= 0 && device >= 0);
    CHECK(SC(29, device, LOOP_SET_FD, image) == 0);
    CHECK(SC(57, image) == 0);
    CHECK(SC(34, AT_FDCWD, P(target), 0700) == 0);
    long mount = loop_mount_fd(prepare_loop_context("vfat", node, "rw"), 0x4d44, 0);
    CHECK(SC(429, mount, P(""), AT_FDCWD, P(target), 4) == 0);
    CHECK(SC(57, mount) == 0);
    CHECK(mount_table_contains("/proc/mounts", "/dev/loop0 /tmp/loop-mount vfat rw,"));
    long file = SC(56, AT_FDCWD, P(inside), O_RDWR | O_CREAT, 0644);
    CHECK(file >= 0);
    CHECK(SC(64, file, P("fat"), 3) == 3);
    CHECK(SC(82, file) == 0);
    struct stat before, after;
    CHECK(SC(80, file, P(&before)) == 0 && (before.mode & 0777) == 0644);
    CHECK(SC(53, AT_FDCWD, P(inside), 0700) == 0);
    CHECK(SC(80, file, P(&after)) == 0 && after.mode == before.mode);
    CHECK(SC(52, file, 0444) == 0);
    CHECK(SC(80, file, P(&after)) == 0 && (after.mode & 0777) == 0444);
    CHECK(after.changed_seconds == before.changed_seconds);
    CHECK(after.changed_nanoseconds == before.changed_nanoseconds);
    CHECK(SC(57, file) == 0);
    CHECK(open_path(inside, O_RDWR) == -EROFS);
    CHECK(SC(53, AT_FDCWD, P(inside), 0644) == 0);
    file = open_path(inside, O_RDWR);
    CHECK(file >= 0 && SC(57, file) == 0);
    CHECK(SC(39, P(target), 0) == 0);
    CHECK(open_path(inside, O_RDONLY) == -ENOENT);
    CHECK(SC(29, device, LOOP_CLR_FD, 0) == 0);

    image = open_path("/var/loop.fat32", O_RDWR);
    CHECK(image >= 0 && SC(29, device, LOOP_SET_FD, image) == 0);
    CHECK(SC(57, image) == 0);
    mount = loop_mount_fd(prepare_loop_context("vfat", node, "ro"), 0x4d44, 1);
    CHECK(SC(429, mount, P(""), AT_FDCWD, P(target), 4) == 0);
    CHECK(SC(57, mount) == 0);
    CHECK(open_path(inside, O_RDWR) == -EROFS);
    CHECK(SC(39, P(target), 0) == 0);
    CHECK(SC(29, device, LOOP_CLR_FD, 0) == 0);

    image = open_path("/var/loop.fat32", O_RDONLY);
    CHECK(image >= 0 && SC(29, device, LOOP_SET_FD, image) == 0);
    CHECK(SC(57, image) == 0);
    long context = SC(430, P("vfat"), 0);
    CHECK(context >= 0);
    CHECK(SC(431, context, 1, P("source"), P(node), 0) == 0);
    CHECK(SC(431, context, 0, P("rw"), 0, 0) == 0);
    CHECK(SC(431, context, 6, 0, 0, 0) == -EACCES);
    CHECK(SC(432, context, 0, 0) == -EBUSY);
    CHECK(SC(57, context) == 0);

    mount = loop_mount_fd(prepare_loop_context("vfat", node, 0), 0x4d44, 1);
    CHECK(SC(429, mount, P(""), AT_FDCWD, P(target), 4) == 0);
    CHECK(SC(57, mount) == 0);
    CHECK(mount_table_contains("/proc/mounts", "/dev/loop0 /tmp/loop-mount vfat ro,"));
    CHECK(open_path(inside, O_RDWR) == -EROFS);
    file = open_path(inside, O_RDONLY);
    CHECK(file >= 0 && SC(63, file, P(buffer), 3) == 3);
    CHECK(buffer[0] == 'f' && buffer[1] == 'a' && buffer[2] == 't');
    CHECK(SC(57, file) == 0);
    CHECK(SC(39, P(target), 0) == 0);
    CHECK(open_path(inside, O_RDONLY) == -ENOENT);
    CHECK(SC(29, device, LOOP_CLR_FD, 0) == 0);
    CHECK(SC(57, device) == 0);
    CHECK(SC(35, AT_FDCWD, P(target), 0x200) == 0);
}

#define MOUNT_EXT_IMAGE(type, indirect) \
    mount_loop_image("/var/loop." type, type, indirect, "/dev/loop0 /tmp/loop-mount " type " rw,", \
                     " / /tmp/loop-mount ro,relatime - " type " /dev/loop0 ro\n")

void block_main(const unsigned long *stack) {
    if (stack[0] > 1) {
        check_loop();
        MOUNT_EXT_IMAGE("ext4", 0);
        MOUNT_EXT_IMAGE("ext2", 1);
        MOUNT_EXT_IMAGE("ext3", 1);
        fat_image_mode();
        SC(94, 42);
        return;
    }
    long whole = open_path("/dev/vda", O_RDONLY);
    CHECK(whole >= 0);
    CHECK(device_size(whole) == 0x400000UL);
    int sector = 0;
    CHECK(SC(29, whole, BLKSSZGET, P(&sector)) == 0);
    CHECK(sector == 512);
    CHECK(SC(67, whole, P(buffer), 512, 0) == 512);
    CHECK((unsigned char)buffer[510] == 0x55 && (unsigned char)buffer[511] == 0xaa);
    CHECK(read_le32(&buffer[446 + 8]) == 2048);
    CHECK(read_le32(&buffer[446 + 12]) == 2048);
    CHECK(read_le32(&buffer[462 + 8]) == 4096);
    CHECK(read_le32(&buffer[462 + 12]) == 4096);

    long first = open_path("/dev/vda1", O_RDONLY);
    long second = open_path("/dev/vda2", O_RDWR | O_CREAT | O_TRUNC);
    CHECK(first >= 0 && second >= 0);
    CHECK(device_size(first) == 0x100000UL);
    CHECK(device_size(second) == 0x200000UL);
    CHECK(SC(57, first) == 0);

    struct stat info;
    CHECK(SC(80, second, P(&info)) == 0);
    CHECK((info.mode & S_IFMT) == S_IFBLK);
    CHECK(SC(67, second, P(buffer), 8, 0) == 8);
    CHECK(read_le64(buffer) == 0x32502d414e4f5241UL);

    CHECK(SC(68, second, P("BLK-WRITE"), 9, 4096) == 9);
    CHECK(SC(67, second, P(buffer), 9, 4096) == 9);
    CHECK(read_le64(buffer) == 0x544952572d4b4c42UL && buffer[8] == 'E');

    // Partial writes preserve the untouched bytes in both adjacent sectors.
    for (unsigned index = 0; index < 1024; ++index) buffer[index] = (char)(index * 7 + 3);
    CHECK(SC(68, second, P(buffer), 1024, 8192) == 1024);
    CHECK(SC(68, second, P("PATCH"), 5, 8192 + 510) == 5);
    CHECK(SC(67, second, P(buffer), 1024, 8192) == 1024);
    for (unsigned index = 0; index < 1024; ++index) {
        CHECK((unsigned char)buffer[index] == (index >= 510 && index < 515
            ? (unsigned char)"PATCH"[index - 510] : (unsigned char)(index * 7 + 3)));
    }

    long position = SC(62, second, 510, SEEK_SET);
    CHECK(position == 510);
    CHECK(SC(67, second, P(buffer), 4, 510) == 4);

    CHECK(SC(62, second, 0x200000, SEEK_SET) == 0x200000);
    CHECK(SC(62, second, 0x200001, SEEK_SET) == -EINVAL);
    CHECK(SC(62, second, -1, SEEK_SET) == -EINVAL);
    CHECK(SC(67, second, P(buffer), 16, 0x200000) == 0);
    CHECK(SC(68, second, P("write"), 8, 0x1ffffe) == -EINVAL);
    CHECK(SC(62, second, 0, SEEK_END) == 0x200000);

    long missing = open_path("/dev/vda3", O_RDONLY);
    CHECK(missing == -ENOENT);
    CHECK(SC(57, second) == 0);

    long reopened = open_path("/dev/vda2", O_RDONLY);
    CHECK(reopened >= 0);
    CHECK(SC(67, reopened, P(buffer), 9, 4096) == 9);
    CHECK(read_le64(buffer) == 0x544952572d4b4c42UL);
    CHECK(SC(57, reopened) == 0);

    first = open_path("/dev/vda1", O_RDONLY);
    CHECK(first >= 0);
    CHECK(SC(67, first, P(buffer), 8, 0) == 8);
    CHECK(read_le64(buffer) == 0x31502d414e4f5241UL);
    CHECK(SC(57, first) == 0);
    CHECK(SC(57, whole) == 0);

    check_basic("/dev/vda", 0x400000UL, 0);
    check_basic("/dev/vda1", 0x100000UL, 0x100000UL);
    check_basic("/dev/vda2", 0x200000UL, 0x200000UL);

    write_text("Linux block tests passed\n", 25);
    SC(94, 42);
    for (;;) {}
}
