// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

extern long shm_syscall(long number, const long arguments[6]);

#define P(value) ((long)(value))
#define SC(number, ...) shm_syscall(number, (long[6]){__VA_ARGS__})
#define CHECK(condition) do { if (!(condition)) shm_fail(__LINE__); } while (0)

#define PAGE 4096L
#define SHMMAX (0x7fffffffffffffffL & ~4095L)

#define IPC_CREAT 0x200
#define IPC_EXCL 0x400
#define IPC_RMID 0
#define IPC_SET 1
#define IPC_STAT 2
#define IPC_INFO 3
#define SHM_LOCK 11
#define SHM_UNLOCK 12
#define SHM_STAT 13
#define SHM_INFO 14
#define SHM_STAT_ANY 15
#define SHM_LOCKED 02000

#define SHM_RDONLY 0x1000
#define SHM_RND 0x2000
#define SHM_REMAP 0x4000

#define KEY1 0x5a5a1001L
#define KEY2 0x5a5a1002L
#define KEY3 0x5a5a1003L
#define KEY4 0x5a5a1004L
#define KEY5 0x5a5a1005L

struct ipc_perm {
    int key;
    unsigned uid, gid, cuid, cgid, mode;
    unsigned short seq, padding;
    unsigned long unused1, unused2;
};

struct shmid_ds {
    struct ipc_perm perm;
    unsigned long segsz;
    long atime, dtime, ctime;
    int cpid, lpid;
    unsigned long nattch, unused4, unused5;
};

struct shminfo {
    unsigned long max, min, mni, seg, all, unused[4];
};

struct shm_info {
    int used_ids;
    unsigned long total, resident, swapped, attempts, successes;
};

static void shm_fail(unsigned line) {
    char text[] = "Shared memory assertion line 0000\n";
    for (int index = 32; index >= 29; --index) {
        text[index] = '0' + line % 10;
        line /= 10;
    }
    SC(64, 1, P(text), sizeof(text) - 1);
    SC(94, 1);
    for (;;) {}
}

static void expect(long actual, long expected, unsigned line) {
    if (actual != expected) {
        shm_fail(line);
    }
}

static long wait_child(long child) {
    int status = -1;
    expect(SC(260, child, P(&status), 0, 0), child, __LINE__);
    return status;
}

static long realtime_seconds(void) {
    long time[2] = {0, 0};
    long result = SC(113, 0, P(time));
    CHECK(result == 0 || result == -95);
    return time[0];
}

static unsigned long read_sysctl(const char *path) {
    long fd = SC(56, -100, P(path), 0, 0);
    CHECK(fd >= 0);
    char text[24];
    long size = SC(63, fd, P(text), sizeof(text));
    CHECK(size > 1 && text[size - 1] == '\n');
    unsigned long value = 0;
    for (long offset = 0; offset < size - 1; ++offset) {
        CHECK(text[offset] >= '0' && text[offset] <= '9');
        value = value * 10 + (unsigned long)(text[offset] - '0');
    }
    CHECK(SC(57, fd) == 0);
    return value;
}

static void basic(void) {
    long before = realtime_seconds();
    long id = SC(194, KEY1, 8192, IPC_CREAT | 0600);
    CHECK(id >= 0);
    struct shmid_ds created = {0};
    CHECK(SC(195, id, IPC_STAT, P(&created)) == 0);
    CHECK(created.ctime >= before && created.ctime <= realtime_seconds());
    CHECK(created.atime == 0 && created.dtime == 0 && created.lpid == 0);
    CHECK(created.nattch == 0);
    CHECK(SC(194, KEY1, 4096, IPC_CREAT | 0600) == id);
    CHECK(SC(194, KEY1, 8192, IPC_CREAT | IPC_EXCL | 0600) == -17);
    CHECK(SC(194, KEY1, 16384, 0600) == -22);
    CHECK(SC(194, 0x5a5a2001L, 4096, 0) == -2);
    CHECK(SC(194, 0, 0, 0600) == -22);
    CHECK(SC(194, 0, SHMMAX + 1, 0600) == -22);

    char *first = (char *)SC(196, id, 0, 0);
    CHECK(first > 0);
    for (long index = 0; index < 8192; ++index) {
        CHECK(first[index] == 0);
    }
    first[0] = 0x41;
    first[4095] = 0x42;
    first[4096] = 0x43;

    char *second = (char *)SC(196, id, 0, 0);
    CHECK(second > 0 && second != first);
    CHECK(second[0] == 0x41 && second[4095] == 0x42 && second[4096] == 0x43);
    second[1] = 0x44;
    CHECK(first[1] == 0x44);

    struct shmid_ds stat = {0};
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == 0);
    CHECK(stat.perm.key == (int)KEY1);
    CHECK(stat.perm.mode == 0600);
    CHECK(stat.segsz == 8192);
    CHECK(stat.nattch == 2);
    CHECK(stat.cpid == (int)SC(172));
    CHECK(stat.lpid == (int)SC(172));
    CHECK(stat.atime >= created.ctime && stat.atime <= realtime_seconds());
    CHECK(stat.dtime == 0 && stat.ctime == created.ctime);

    before = realtime_seconds();
    stat.perm.mode = 0640;
    CHECK(SC(195, id, IPC_SET, P(&stat)) == 0);
    struct shmid_ds changed = {0};
    CHECK(SC(195, id, IPC_STAT, P(&changed)) == 0);
    CHECK(changed.perm.mode == 0640);
    CHECK(changed.ctime >= before && changed.ctime <= realtime_seconds());

    CHECK(SC(195, id, SHM_LOCK, 0) == 0);
    CHECK(SC(195, id, IPC_STAT, P(&changed)) == 0);
    CHECK(changed.perm.mode == (0640 | SHM_LOCKED));
    CHECK(SC(195, id, SHM_UNLOCK, 0) == 0);
    CHECK(SC(195, id, IPC_STAT, P(&changed)) == 0);
    CHECK(changed.perm.mode == 0640);
    CHECK(SC(195, 123456, SHM_LOCK, 0) == -22);
    CHECK(SC(195, 123456, SHM_UNLOCK, 0) == -22);

    long matched_slot = -1;
    for (long slot = 0; slot < 16; ++slot) {
        struct shmid_ds slot_stat = {0};
        long found = SC(195, slot, SHM_STAT_ANY, P(&slot_stat));
        if (found == -22) {
            continue;
        }
        CHECK(found >= 0);
        if (found == id) {
            matched_slot = slot;
            CHECK(slot_stat.perm.key == (int)KEY1);
            CHECK(slot_stat.perm.mode == 0640);
            CHECK(slot_stat.segsz == 8192);
            CHECK(slot_stat.nattch == 2);
            struct shmid_ds perm_stat = {0};
            CHECK(SC(195, slot, SHM_STAT, P(&perm_stat)) == id);
            CHECK(perm_stat.perm.mode == 0640 && perm_stat.segsz == 8192);
            break;
        }
    }
    CHECK(matched_slot >= 0);
    CHECK(SC(195, 9999, SHM_STAT, P(&stat)) == -22);
    CHECK(SC(195, 9999, SHM_STAT_ANY, P(&stat)) == -22);
    CHECK(SC(195, matched_slot, SHM_STAT, 0x10) == -14);
    CHECK(SC(195, matched_slot, SHM_STAT_ANY, 0x10) == -14);

    CHECK(SC(195, id, IPC_STAT, 0x10) == -14);
    CHECK(SC(195, id, IPC_SET, 0x10) == -14);
    CHECK(SC(195, id, IPC_INFO, 0x10) == -14);
    CHECK(SC(195, id, 999, 0) == -22);
    CHECK(SC(195, 123456, IPC_STAT, P(&stat)) == -22);
    CHECK(SC(196, 123456, 0, 0) == -22);

    CHECK(SC(196, id, P(first) + 1, 0) == -22);
    char *rounded = (char *)SC(196, id, 0x20000123, SHM_RND);
    CHECK(rounded == (char *)0x20000000);
    CHECK(rounded[0] == 0x41 && rounded[4096] == 0x43);
    rounded[2] = 0x45;
    CHECK(first[2] == 0x45);
    CHECK(SC(196, id, 0x20000123, SHM_RND) == -22);
    CHECK(SC(196, id, 0x21000000, SHM_REMAP) == -22);
    char *fixed = (char *)SC(196, id, 0x22000000, 0);
    CHECK(fixed == (char *)0x22000000);
    CHECK(fixed[0] == 0x41);
    fixed[3] = 0x46;
    CHECK(first[3] == 0x46);
    CHECK(SC(197, P(fixed)) == 0);
    CHECK(SC(197, P(rounded)) == 0);
    CHECK(SC(197, P(rounded)) == -22);

    CHECK(SC(197, P(first)) == 0);
    CHECK(SC(197, P(first)) == -22);
    CHECK(SC(197, P((char *)first + 1)) == -22);
    CHECK(SC(197, 0x10000) == -22);
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == 0);
    CHECK(stat.nattch == 1);
    before = realtime_seconds();
    CHECK(SC(197, P(second)) == 0);
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == 0);
    CHECK(stat.nattch == 0);
    CHECK(stat.dtime >= before && stat.dtime <= realtime_seconds());

    struct shminfo info = {0};
    CHECK(SC(195, 0, IPC_INFO, P(&info)) >= 0);
    CHECK(info.max == SHMMAX);
    CHECK(info.min == 1);
    CHECK(info.mni >= 1 && info.all >= 1);
    CHECK(read_sysctl("/proc/sys/kernel/shmmax") == info.max);
    CHECK(read_sysctl("/proc/sys/kernel/shmmni") == info.mni);
    CHECK(read_sysctl("/proc/sys/kernel/shmall") == info.all);
    struct shm_info summary = {0};
    CHECK(SC(195, 0, SHM_INFO, P(&summary)) >= 0);
    CHECK(summary.used_ids >= 1);
    CHECK(summary.total >= 2);
    CHECK(summary.resident <= summary.total);

    // Reserve the remaining pages without faulting them into memory.
    unsigned long remaining_bytes = (info.all - summary.total) * 4096;
    long huge = SC(194, 0, remaining_bytes, 0600);
    CHECK(huge >= 0);
    CHECK(SC(194, 0, 1, 0600) == -28);
    CHECK(SC(196, huge, 0, 0) == -12);
    CHECK(SC(195, huge, IPC_RMID, 0) == 0);
    struct shm_info released = {0};
    CHECK(SC(195, 0, SHM_INFO, P(&released)) >= 0);
    CHECK(released.total == summary.total && released.used_ids == summary.used_ids);

    CHECK(SC(195, id, IPC_RMID, 0) == 0);
    CHECK(SC(194, KEY1, 4096, 0600) == -2);
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == -22);
}

static void enumerate_segments(void) {
    struct shminfo info = {0};
    struct shm_info before = {0}, summary = {0};
    struct shmid_ds stat = {0};
    long prior_max = SC(195, 0, SHM_INFO, P(&before));
    CHECK(prior_max >= 0);
    long first = SC(194, 0, 1, 0600);
    long last = SC(194, 0, 4097, 0600);
    CHECK(first >= 0 && last >= 0 && first != last);
    long high = SC(195, 0, SHM_INFO, P(&summary));
    CHECK(high >= 0);
    CHECK(SC(195, 0, IPC_INFO, P(&info)) == high);
    CHECK(SC(195, -1, IPC_INFO, P(&info)) == -22);
    CHECK(SC(195, -1, SHM_INFO, P(&summary)) == -22);
    CHECK(summary.used_ids == before.used_ids + 2);
    CHECK(summary.total == before.total + 3);
    CHECK(SC(195, last, SHM_STAT_ANY, P(&stat)) == last);
    CHECK(stat.segsz == 4097);
    long first_slot = -1, last_slot = -1;
    for (long slot = 0; slot <= high; ++slot) {
        long id = SC(195, slot, SHM_STAT_ANY, P(&stat));
        if (id == first) first_slot = slot;
        if (id == last) last_slot = slot;
    }
    CHECK(first_slot >= 0 && last_slot >= 0 && first_slot != last_slot);
    CHECK(SC(195, first, IPC_RMID, 0) == 0);
    CHECK(SC(195, first_slot, SHM_STAT_ANY, P(&stat)) == -22);
    CHECK(SC(195, last_slot, SHM_STAT, P(&stat)) == last);
    CHECK(SC(195, 0, SHM_INFO, P(&summary)) == high);
    CHECK(summary.used_ids == before.used_ids + 1 && summary.total == before.total + 2);

    long fd = SC(56, -100, P("/proc/sysvipc/shm"), 0, 0);
    CHECK(fd >= 0);
    char proc[1024];
    long length = SC(63, fd, P(proc), sizeof(proc));
    CHECK(length > 0 && proc[0] == 'k' && proc[1] == 'e' && proc[2] == 'y');
    CHECK(SC(57, fd) == 0);

    CHECK(SC(195, last, IPC_RMID, 0) == 0);
    CHECK(SC(195, 0, SHM_INFO, P(&summary)) == prior_max);
    CHECK(summary.used_ids == before.used_ids && summary.total == before.total);
}

static void lifecycle(void) {
    long id = SC(194, KEY2, 4096, IPC_CREAT | 0600);
    CHECK(id >= 0);
    char *mapping = (char *)SC(196, id, 0, 0);
    CHECK(mapping > 0);
    mapping[0] = 0x4c;
    CHECK(SC(195, id, IPC_RMID, 0) == 0);
    char *removed = (char *)SC(196, id, 0, 0);
    CHECK(removed > 0);
    CHECK(SC(197, P(removed)) == 0);
    CHECK(SC(194, KEY2, 4096, 0600) == -2);
    CHECK(mapping[0] == 0x4c);
    mapping[0] = 0x4d;
    mapping[1] = 0x4e;
    struct shmid_ds stat = {0};
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == 0);
    CHECK(stat.nattch == 1);
    // A new segment may take the released key while the old one is attached.
    long replacement = SC(194, KEY2, 4096, IPC_CREAT | 0600);
    CHECK(replacement >= 0 && replacement != id);
    CHECK(SC(197, P(mapping)) == 0);
    CHECK(SC(194, KEY2, 4096, 0600) == replacement);
    CHECK(SC(195, replacement, IPC_RMID, 0) == 0);
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == -22);
    CHECK(SC(196, id, 0, 0) == -22);
}

static void check_exec_detachment(void) {
    long id = SC(194, KEY1, 8192, 0600);
    CHECK(id >= 0);
    struct shmid_ds stat = {0};
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == 0);
    CHECK(stat.nattch == 1 && stat.lpid == SC(172));
    CHECK(stat.dtime >= stat.atime && stat.dtime <= realtime_seconds());
}

static void shared_fork(void) {
    long id = SC(194, KEY1, 8192, IPC_CREAT | IPC_EXCL | 0600);
    CHECK(id >= 0);
    char *mapping = (char *)SC(196, id, 0, 0);
    CHECK(mapping > 0);
    mapping[0] = 0x11;
    mapping[4096] = 0x22;
    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(mapping[0] == 0x11 && mapping[4096] == 0x22);
        mapping[0] = 0x33;
        char *second = (char *)SC(196, id, 0, 0);
        CHECK(second > 0);
        CHECK(second[0] == 0x33 && second[4096] == 0x22);
        second[1] = 0x44;
        CHECK(mapping[1] == 0x44);
        CHECK(SC(197, P(second)) == 0);
        SC(94, 42);
    }
    CHECK(wait_child(child) == 42 << 8);
    CHECK(mapping[0] == 0x33 && mapping[1] == 0x44);
    struct shmid_ds stat = {0};
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == 0);
    CHECK(stat.nattch == 1 && stat.lpid == child);
    CHECK(stat.dtime >= stat.atime && stat.dtime <= realtime_seconds());

    child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        const char *arguments[] = {"/bin/linux-shm", "exec", 0};
        SC(221, P(arguments[0]), P(arguments), 0);
        shm_fail(__LINE__);
    }
    CHECK(wait_child(child) == 42 << 8);
    CHECK(SC(197, P(mapping)) == 0);
    CHECK(SC(195, id, IPC_RMID, 0) == 0);
}

static void permissions(void) {
    long restricted = SC(194, KEY3, 4096, IPC_CREAT | 0400);
    CHECK(restricted >= 0);
    long group = SC(194, KEY4, 4096, IPC_CREAT | 0040);
    CHECK(group >= 0);
    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(146, 1000) == 0);
        struct shmid_ds stat = {0};
        CHECK(SC(196, restricted, 0, 0) == -13);
        CHECK(SC(196, restricted, 0, SHM_RDONLY) == -13);
        CHECK(SC(194, KEY3, 4096, 0666) == -13);
        CHECK(SC(195, restricted, IPC_STAT, P(&stat)) == -13);
        CHECK(SC(195, restricted, SHM_LOCK, 0) == -1);
        CHECK(SC(195, restricted, SHM_UNLOCK, 0) == -1);
        long restricted_slot = -1;
        for (long slot = 0; slot < 16; ++slot) {
            struct shmid_ds slot_stat = {0};
            long found = SC(195, slot, SHM_STAT_ANY, P(&slot_stat));
            if (found == -22) {
                continue;
            }
            CHECK(found >= 0);
            if (found == restricted) {
                restricted_slot = slot;
                CHECK(slot_stat.segsz == 4096);
                CHECK(SC(195, slot, SHM_STAT, P(&stat)) == -13);
                break;
            }
        }
        CHECK(restricted_slot >= 0);
        CHECK(SC(195, restricted, IPC_RMID, 0) == -1);
        CHECK(SC(195, group, IPC_RMID, 0) == -1);
        char *mapping = (char *)SC(196, group, 0, SHM_RDONLY);
        CHECK(mapping > 0);
        CHECK(mapping[0] == 0);
        CHECK(SC(197, P(mapping)) == 0);
        CHECK(SC(196, group, 0, 0) == -13);

        long own = SC(194, KEY5, 4096, IPC_CREAT | 0400);
        CHECK(own >= 0);
        CHECK(SC(196, own, 0, 0) == -13);
        mapping = (char *)SC(196, own, 0, SHM_RDONLY);
        CHECK(mapping > 0);
        CHECK(SC(197, P(mapping)) == 0);
        struct shmid_ds set = {0};
        set.perm.uid = 1000;
        set.perm.mode = 0600;
        CHECK(SC(195, own, IPC_SET, P(&set)) == 0);
        CHECK(SC(195, own, IPC_STAT, P(&stat)) == 0);
        CHECK(stat.perm.mode == 0600);
        CHECK(SC(195, own, SHM_LOCK, 0) == 0);
        CHECK(SC(195, own, IPC_STAT, P(&stat)) == 0);
        CHECK(stat.perm.mode == (0600 | SHM_LOCKED));
        CHECK(SC(195, own, SHM_UNLOCK, 0) == 0);
        CHECK(SC(195, own, IPC_STAT, P(&stat)) == 0);
        CHECK(stat.perm.mode == 0600);
        CHECK(SC(195, own, IPC_RMID, 0) == 0);
        SC(94, 42);
    }
    CHECK(wait_child(child) == 42 << 8);
    CHECK(SC(195, restricted, IPC_RMID, 0) == 0);
    CHECK(SC(195, group, IPC_RMID, 0) == 0);
    CHECK(SC(194, KEY3, 4096, 0600) == -2);
}

static void read_only(void) {
    long id = SC(194, 0, 4096, 0600);
    CHECK(id >= 0);
    char *mapping = (char *)SC(196, id, 0, SHM_RDONLY);
    CHECK(mapping > 0);
    CHECK(mapping[0] == 0);
    CHECK(SC(226, P(mapping), 4096, 1 | 2) == -13);
    mapping[0] = 1;
    shm_fail(__LINE__);
}

static void attachment_boundaries(void) {
    long id = SC(194, 0, 8192, 0600);
    CHECK(id >= 0);
    char *first = (char *)SC(196, id, 0, 0);
    char *second = (char *)SC(196, id, 0, 0);
    CHECK(first > 0 && second > 0);
    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (!child) {
        long delay[2] = {0, 1000000};
        for (int attempt = 0; attempt < 1000; ++attempt) {
            if (SC(98, P(second), 1, 1) == 1) SC(94, 42);
            SC(101, P(delay), 0);
        }
        shm_fail(__LINE__);
    }
    long timeout[2] = {2, 0};
    CHECK(SC(98, P(first), 0, 0, P(timeout)) == 0);
    CHECK(wait_child(child) == (42 << 8));
    CHECK(SC(215, P(first), PAGE) == 0);
    char *other = (char *)SC(222, P(first), PAGE, 3, 0x22, -1, 0);
    CHECK(other == first);
    other[0] = 0x31;
    CHECK(SC(197, P(first)) == 0);
    CHECK(other[0] == 0x31);
    CHECK(SC(215, P(other), PAGE) == 0);
    CHECK(SC(215, P(second), 8191) == 0);
    struct shmid_ds stat = {0};
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == 0);
    CHECK(stat.nattch == 0);
    CHECK(SC(195, id, IPC_RMID, 0) == 0);
}

static void mapping_changes(void) {
    long id = SC(194, 0, 4096, 0600);
    CHECK(id >= 0);
    char *mapping = (char *)SC(196, id, 0, 0);
    CHECK(mapping > 0);
    mapping[0] = 0x5a;
    // munmap leaves no record: attaching again at the same fixed address works.
    CHECK(SC(215, P(mapping), 4096) == 0);
    char *again = (char *)SC(196, id, P(mapping), 0);
    CHECK(again == mapping);
    CHECK(again[0] == 0x5a);
    struct shmid_ds stat = {0};
    CHECK(SC(195, id, IPC_STAT, P(&stat)) == 0);
    CHECK(stat.nattch == 1);
    // A fixed replacement must not detach the System V mapping behind its back.
    CHECK(SC(222, P(again), 4096, 3, 0x32, -1, 0) == -22);
    // mremap moves the mapping away from the recorded attachment address.
    char *moved = (char *)SC(216, P(again), 4096, 4096, 3, 0x30000000);
    CHECK(moved == (char *)0x30000000);
    CHECK(SC(197, P(again)) == -22);
    CHECK(SC(197, P(moved)) == 0);
    CHECK(SC(195, id, IPC_RMID, 0) == 0);
}

void shm_main(const char *mode) {
    if (*mode == 'b') {
        basic();
    enumerate_segments();
    } else if (*mode == 'f') {
        shared_fork();
    } else if (*mode == 'e') {
        check_exec_detachment();
    } else if (*mode == 'l') {
        lifecycle();
    } else if (*mode == 'p') {
        permissions();
    } else if (*mode == 'r') {
        read_only();
    } else if (*mode == 'm') {
        mapping_changes();
        attachment_boundaries();
    } else {
        shm_fail(__LINE__);
    }
    SC(94, 42);
    for (;;) {}
}
