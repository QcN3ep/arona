// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// Guest scenarios for `/proc` statistics: maps, smaps, cpuinfo, meminfo, uptime, exe,
// and per-process cmdline, stat, and per-thread names.

extern long test_syscall(long number, const long arguments[6]);

#define P(value) ((long)(value))
#define SC(number, ...) test_syscall(number, (long[6]){__VA_ARGS__})
#define CHECK(condition) do { if (!(condition)) proc_fail(__LINE__); } while (0)

struct timespec {
    long seconds;
    long nanoseconds;
};

// REFERENCE: https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/include/uapi/asm-generic/stat.h?h=v6.12
struct stat {
    unsigned long device;
    unsigned long inode;
    unsigned int mode;
    unsigned int links;
    unsigned int uid;
    unsigned int gid;
    unsigned long special;
    unsigned long pad;
    long size;
    int block_size;
    int pad2;
    long blocks;
    long accessed_seconds;
    unsigned long accessed_nanoseconds;
    long modified_seconds;
    unsigned long modified_nanoseconds;
    long changed_seconds;
    unsigned long changed_nanoseconds;
    unsigned int unused0;
    unsigned int unused1;
};
_Static_assert(sizeof(struct stat) == 128, "unexpected stat layout");

static char page[4096];
static char link_target[512];
static char path[64];

void proc_fail(unsigned line) {
    char text[] = "Live assertion line 0000\n";
    for (int index = 23; index >= 20; --index) {
        text[index] = '0' + line % 10;
        line /= 10;
    }
    SC(64, 1, P(text), sizeof(text) - 1);
    SC(94, 3);
    for (;;) {}
}

static unsigned long text_length(const char *text) {
    unsigned long length = 0;
    while (text[length]) length++;
    return length;
}

static int text_equals(const char *left, const char *right) {
    while (*left && *left == *right) {
        left++;
        right++;
    }
    return *left == *right;
}

static int range_equals(const char *text, long length, const char *value) {
    long index = 0;
    while (index < length && value[index] && text[index] == value[index]) index++;
    return index == length && value[index] == 0;
}

static long find(const char *haystack, long length, const char *needle, long needle_length) {
    for (long start = 0; start + needle_length <= length; ++start) {
        long index = 0;
        while (index < needle_length && haystack[start + index] == needle[index]) index++;
        if (index == needle_length) return start;
    }
    return -1;
}

static long find_text(const char *haystack, long length, const char *needle) {
    return find(haystack, length, needle, (long)text_length(needle));
}

void proc_check_status_fields(const char *status, long length) {
    const char *name = "Name:\tlinux-test\n";
    CHECK(find_text(status, length, name) == 0);
    CHECK(find_text(status, length, "\nThreads:\t1\n") >= 0);
}

static long first_number(const char *text, long length) {
    long index = 0;
    while (index < length && (text[index] < '0' || text[index] > '9')) index++;
    long value = 0;
    while (index < length && text[index] >= '0' && text[index] <= '9') {
        value = value * 10 + (text[index] - '0');
        index++;
    }
    return value;
}

static long open_path(const char *name) { return SC(56, -100, P(name), 0, 0); }

static long read_fd(long fd, void *buffer, long length) {
    return SC(63, fd, P(buffer), length);
}

static void close_fd(long fd) { CHECK(SC(57, fd) == 0); }

static long read_file(const char *name, long *length) {
    long fd = open_path(name);
    CHECK(fd >= 0);
    *length = read_fd(fd, page, sizeof(page));
    CHECK(*length > 0);
    return fd;
}

static void test_exe_link(void) {
    long length = SC(78, -100, P("/proc/self/exe"), P(link_target), sizeof(link_target));
    CHECK(length > 0);
    CHECK(range_equals(link_target, length, "/bin/linux-test"));
    CHECK(link_target[length] == 0);
    CHECK(SC(78, -100, P("/proc/self/exe"), P(link_target), 8) == 8);
    CHECK(SC(78, -100, P("/proc/self/exe"), P(link_target), 0) == -22);
    CHECK(SC(78, -100, P("/proc/self/absent-exe"), P(link_target), sizeof(link_target)) == -2);
    CHECK(SC(78, -100, P("/proc/self/maps"), P(link_target), 16) == -22);
}

static void test_maps(void) {
    long length;
    long fd = read_file("/proc/self/maps", &length);
    CHECK(length > 32);
    CHECK(page[8] == '-');
    CHECK(page[17] == ' ');
    CHECK(page[21] == 'p');
    CHECK(page[31] == ' ');
    CHECK(find_text(page, length, "/bin/") >= 0);
    long end = SC(62, fd, 0, 2);
    CHECK(end == length);
    struct stat info;
    CHECK(SC(80, fd, P(&info)) == 0);
    CHECK(info.size == end);
    CHECK(SC(63, fd, P(page), 16) == 0);
    CHECK(SC(64, fd, P("x"), 1) == -30);
    close_fd(fd);
}

static void test_smaps(void) {
    long length;
    long fd = read_file("/proc/self/smaps", &length);
    CHECK(find_text(page, length, "Size:") >= 0);
    CHECK(find_text(page, length, "Rss:") >= 0);
    CHECK(find_text(page, length, "/bin/") >= 0);
    close_fd(fd);
}

static void check_mapping(const char *name, unsigned long address, const char *permissions) {
    const char digits[] = "0123456789abcdef";
    char prefix[2 * sizeof(address) + 1];
    unsigned index = sizeof(prefix) - 1;
    prefix[index] = '-';
    do {
        prefix[--index] = digits[address & 15];
        address >>= 4;
    } while (address || sizeof(prefix) - 1 - index < 8);
    long length;
    long fd = read_file(name, &length);
    close_fd(fd);
    unsigned prefix_length = sizeof(prefix) - index;
    for (long line = 0; line < length;) {
        long end = line;
        while (end < length && page[end] != '\n') ++end;
        if (end - line >= prefix_length && find(page + line, prefix_length, prefix + index, prefix_length) == 0) {
            long field = line + prefix_length;
            while (field < end && page[field] != ' ') ++field;
            CHECK(field + 5 <= end && range_equals(page + field + 1, 4, permissions));
            return;
        }
        line = end + 1;
    }
    CHECK(0);
}

static void test_mapping_permissions(void) {
    const long page_size = 4096;
    const long anonymous = 0x20, fixed = 0x10, private = 2, shared = 1;
    const long write = 2, read_write = 3;
    long start = SC(222, 0, page_size * 3, write, anonymous | private, -1, 0);
    CHECK(start > 0);
    long middle = start + page_size;
    long last = middle + page_size;
    CHECK(SC(222, middle, page_size, write, anonymous | shared | fixed, -1, 0) == middle);
    CHECK(SC(226, last, page_size, read_write) == 0);
    check_mapping("/proc/self/maps", start, "-w-p");
    check_mapping("/proc/self/maps", middle, "-w-s");
    check_mapping("/proc/self/maps", last, "rw-p");
    check_mapping("/proc/self/smaps", middle, "-w-s");
    CHECK(SC(226, middle, page_size, read_write) == 0);
    check_mapping("/proc/self/maps", middle, "rw-s");
    check_mapping("/proc/self/maps", last, "rw-p");
    long destination = SC(222, 0, page_size, 0, anonymous | private, -1, 0);
    CHECK(destination > 0);
    CHECK(SC(216, middle, page_size, page_size, 3, destination) == destination);
    check_mapping("/proc/self/maps", destination, "rw-s");
    CHECK(SC(215, destination, page_size) == 0);
    CHECK(SC(215, start, page_size * 3) == 0);

    long file = SC(279, P("maps"), 0);
    CHECK(file >= 0 && SC(46, file, page_size) == 0);
    start = SC(222, 0, page_size * 2, write, shared, file, 0);
    CHECK(start > 0);
    check_mapping("/proc/self/maps", start, "-w-s");
    CHECK(SC(215, start, page_size * 2) == 0);
    close_fd(file);
}

static void test_cpuinfo(void) {
    long length;
    long fd = read_file("/proc/cpuinfo", &length);
#if defined(__riscv)
    const char *prefix = "processor\t: 0\nhart\t\t: ";
#elif defined(__loongarch__)
    const char *prefix = "processor\t\t: 0\nglobal_id\t\t: ";
#endif
    CHECK(find_text(page, length, prefix) == 0);
    long offset = (long)text_length(prefix);
    CHECK(page[offset] >= '0' && page[offset] <= '9');
    while (offset < length && page[offset] >= '0' && page[offset] <= '9') offset++;
    CHECK(range_equals(page + offset, length - offset, "\n\n"));
    close_fd(fd);
}

static void test_meminfo(void) {
    long length;
    long fd = read_file("/proc/meminfo", &length);
    CHECK(range_equals(page, 9, "MemTotal:"));
    CHECK(first_number(page + 9, length - 9) > 0);
    CHECK(find_text(page, length, "MemFree:") >= 0);
    CHECK(find_text(page, length, "MemAvailable:") >= 0);
    close_fd(fd);
}

static void test_uptime(void) {
    long length;
    long fd = read_file("/proc/uptime", &length);
    CHECK(page[length - 1] == '\n');
    long dot = find_text(page, length, ".");
    long space = find_text(page, length, " ");
    CHECK(dot > 0);
    CHECK(space > dot);
    CHECK(range_equals(page + length - 5, 5, "0.00\n"));
    close_fd(fd);
}

static void test_stat_self(void) {
    long length;
    long fd = read_file("/proc/self/stat", &length);
    CHECK(first_number(page, length) == SC(172));
    CHECK(find_text(page, length, "linux-test") >= 0);
    long close = find_text(page, length, ") ");
    CHECK(close >= 0);
    char state = page[close + 2];
    CHECK(state == 'R' || state == 'S' || state == 'T' || state == 'Z');
    close_fd(fd);
}

static char *append_id(char *out, long pid) {
    if (pid == 0) {
        *out++ = '0';
    } else {
        char digits[24];
        int count = 0;
        unsigned long value = (unsigned long)pid;
        while (value) {
            digits[count++] = (char)('0' + value % 10);
            value /= 10;
        }
        while (count) *out++ = digits[--count];
    }
    *out = 0;
    return out;
}

static char *build_pid_path(char *out, long pid, const char *suffix) {
    const char *prefix = "/proc/";
    while (*prefix) *out++ = *prefix++;
    out = append_id(out, pid);
    while (*suffix) *out++ = *suffix++;
    *out = 0;
    return out;
}

static void check_comm(const char *name, const char *expected) {
    long length;
    long fd = read_file(name, &length);
    CHECK(page[length - 1] == '\n');
    CHECK(range_equals(page, length - 1, expected));
    close_fd(fd);
}

static void test_comm(void) {
    char name[17];
    CHECK(SC(167, 16, P(name)) == 0);
    CHECK(text_equals(name, "linux-test"));
    CHECK(SC(167, 15, P("task-name-0123456789")) == 0);
    CHECK(SC(167, 15, 0) == -14);
    CHECK(SC(167, 16, 0) == -14);
    name[16] = 'X';
    CHECK(SC(167, 16, P(name)) == 0);
    CHECK(text_equals(name, "task-name-01234"));
    CHECK(name[16] == 'X');
    check_comm("/proc/self/comm", name);
    char *end = build_pid_path(path, SC(172), "/task/");
    end = append_id(end, SC(178));
    const char *suffix = "/comm";
    while ((*end++ = *suffix++)) {}
    check_comm(path, name);

    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(167, 16, P(name)) == 0);
        CHECK(text_equals(name, "task-name-01234"));
        CHECK(SC(167, 15, P("child")) == 0);
        check_comm("/proc/self/comm", "child");
        CHECK(SC(149, 120, 121, 122) == 0);
        CHECK(SC(147, 210, 211, 212) == 0);
        long length;
        long fd = read_file("/proc/self/status", &length);
        CHECK(find_text(page, length, "\nUid:\t210\t211\t212\t211\n") >= 0);
        CHECK(find_text(page, length, "\nGid:\t120\t121\t122\t121\n") >= 0);
        close_fd(fd);
        SC(94, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child);
    CHECK(status == 0);
    check_comm("/proc/self/comm", "task-name-01234");
}

static void check_no_new_privs(const char *name, int expected) {
    char status[512];
    long fd = open_path(name);
    CHECK(fd >= 0);
    long length = read_fd(fd, status, sizeof(status));
    const char *line = expected ? "\nNoNewPrivs:\t1\n" : "\nNoNewPrivs:\t0\n";
    CHECK(length > 0 && find_text(status, length, line) >= 0);
    close_fd(fd);
}

void proc_check_thread_no_new_privs(void) {
    CHECK(SC(167, 38, 1, 0, 0, 0) == 0);
    check_no_new_privs("/proc/thread-self/status", 1);
    check_no_new_privs("/proc/self/status", 0);
}

static void test_no_new_privs_status(void) {
    check_no_new_privs("/proc/self/status", 0);
    check_no_new_privs("/proc/thread-self/status", 0);
    CHECK(SC(167, 38, 1, 0, 0, 0) == 0);
    check_no_new_privs("/proc/self/status", 1);
    check_no_new_privs("/proc/thread-self/status", 1);
}

void proc_check_task(long owner, long tid) {
    char *end = build_pid_path(path, owner, "/task");
    long dir = open_path(path);
    CHECK(dir >= 0);
    long length = SC(61, dir, P(page), sizeof(page));
    CHECK(length > 0);
    char name[24];
    append_id(name, tid);
    int found = 0;
    for (long offset = 0; offset < length;) {
        CHECK(length - offset >= 20);
        unsigned short size = (unsigned char)page[offset + 16] | ((unsigned char)page[offset + 17] << 8);
        CHECK(size >= 20 && size <= length - offset);
        if (page[offset + 18] == 4 && text_equals(page + offset + 19, name)) found = 1;
        offset += size;
    }
    CHECK(found);
    close_fd(dir);
    *end++ = '/';
    end = append_id(end, tid);
    char *entry = end;
    const char *suffix = "/stat";
    while ((*end++ = *suffix++)) {}
    long fd = read_file(path, &length);
    CHECK(first_number(page, length) == tid);
    close_fd(fd);
    char inherited[16];
    CHECK(SC(167, 16, P(inherited)) == 0);
    suffix = "/comm";
    while ((*entry++ = *suffix++)) {}
    check_comm(path, inherited);
    if (owner == SC(172)) {
        end = build_pid_path(path, owner, "/task/");
        end = append_id(end, tid);
        suffix = "/status";
        while ((*end++ = *suffix++)) {}
        check_no_new_privs(path, 0);
    }
}

static void child_loop(void) {
    struct timespec duration = {0, 200000000};
    SC(101, P(&duration), 0);
    SC(94, 0);
    for (;;) {}
}

static void test_other_process(void) {
    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) child_loop();
    proc_check_task(child, child);
    char *end = build_pid_path(path, child, "/task/");
    append_id(end, SC(172));
    CHECK(open_path(path) == -2);
    build_pid_path(path, child, "/cmdline");
    long fd = open_path(path);
    CHECK(fd >= 0);
    long length = read_fd(fd, page, sizeof(page));
    CHECK(length > 0);
    CHECK(text_equals(page, "/bin/linux-test"));
    CHECK(text_equals(page + text_length(page) + 1, "Live"));
    close_fd(fd);
    build_pid_path(path, child, "/stat");
    fd = open_path(path);
    CHECK(fd >= 0);
    length = read_fd(fd, page, sizeof(page));
    CHECK(length > 0);
    CHECK(first_number(page, length) == child);
    CHECK(find_text(page, length, "linux-test") >= 0);
    long close = find_text(page, length, ") ");
    CHECK(close >= 0);
    char state = page[close + 2];
    CHECK(state == 'R' || state == 'S' || state == 'T' || state == 'Z');
    close_fd(fd);
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child);
    CHECK(status == 0);
    build_pid_path(path, child, "/stat");
    CHECK(open_path(path) == -2);
    CHECK(open_path("/proc/999999/cmdline") == -2);
    CHECK(open_path("/proc/999999/stat") == -2);
}

void proc_stats_main(const char *mode) {
    (void)mode;
    test_exe_link();
    test_maps();
    test_smaps();
    test_mapping_permissions();
    test_cpuinfo();
    test_meminfo();
    test_uptime();
    test_stat_self();
    test_other_process();
    test_comm();
    test_no_new_privs_status();
}
