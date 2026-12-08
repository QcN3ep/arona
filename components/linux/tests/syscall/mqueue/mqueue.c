// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// POSIX and System V message queue scenarios for /bin/linux-mqueue.

extern long mqueue_syscall(long number, const long arguments[6]);

#define P(value) ((long)(value))
#define SC(number, ...) mqueue_syscall(number, (long[6]){__VA_ARGS__})
#define CHECK(condition) do { if (!(condition)) mqueue_fail(__LINE__); } while (0)

#define O_RDONLY 0
#define O_WRONLY 1
#define O_RDWR 2
#define O_CREAT 0x40
#define O_EXCL 0x80
#define O_TRUNC 0x200
#define O_NONBLOCK 0x800
#define O_DIRECTORY 0x10000
#define O_CLOEXEC 0x80000
#define O_PATH 0x200000
#define AT_FDCWD (-100)
#define AT_REMOVEDIR 0x200

#define MQ_OPEN 180
#define MQ_UNLINK 181
#define MQ_TIMEDSEND 182
#define MQ_TIMEDRECEIVE 183
#define MQ_NOTIFY 184
#define MQ_GETSETATTR 185
#define PRLIMIT64 261
#define RLIMIT_NOFILE 7
#define RLIMIT_MSGQUEUE 12
#define SETRESUID 147

#define EINTR 4
#define EBADF 9
#define EAGAIN 11
#define EACCES 13
#define EFAULT 14
#define EBUSY 16
#define EEXIST 17
#define EISDIR 21
#define EINVAL 22
#define EMFILE 24
#define ENOENT 2
#define ENOTDIR 20
#define EMSGSIZE 90
#define EOPNOTSUPP 95
#define ETIMEDOUT 110
#define ENAMETOOLONG 36
#define EROFS 30

#define SIGEV_SIGNAL 0
#define SIGEV_NONE 1
#define SIGEV_THREAD 2
#define SIGUSR1 10
#define SIGCHLD 17

struct timespec { long seconds, nanoseconds; };
struct mq_attr { long flags, maxmsg, msgsize, curmsgs, reserved[4]; };
struct rlimit { unsigned long current, maximum; };
struct sigevent {
    unsigned long value;
    int signo;
    int notify;
    unsigned char padding[48];
};
struct signal_action { unsigned long handler, flags, mask; };

static volatile unsigned signals;
static char payload[4096];
static char path[300];

static void mqueue_fail(unsigned line) {
    char text[] = "Mqueue assertion line 0000\n";
    for (int i = 25; i >= 22; --i) { text[i] = '0' + line % 10; line /= 10; }
    SC(64, 1, P(text), sizeof(text) - 1);
    SC(94, 1);
    for (;;) {}
}

static void handler(int number) {
    if (number == SIGUSR1) ++signals;
}

static void install_handler(void) {
    struct signal_action action = {P(handler), 0, 0};
    CHECK(SC(134, SIGUSR1, P(&action), 0, 8) == 0);
}

static void check_expired(const struct timespec *deadline) {
    struct timespec time;
    CHECK(SC(113, 0, P(&time)) == 0);
    CHECK(time.seconds > deadline->seconds ||
          (time.seconds == deadline->seconds && time.nanoseconds >= deadline->nanoseconds));
}

static void pause_ns(long nanoseconds) {
    struct timespec duration = {0, nanoseconds};
    long result = SC(101, P(&duration), 0);
    CHECK(result == 0 || result == -EINTR);
}

static void timeout_at(struct timespec *time, long nanoseconds) {
    CHECK(SC(113, 0, P(time)) == 0);
    time->nanoseconds += nanoseconds;
    while (time->nanoseconds >= 1000000000) {
        ++time->seconds;
        time->nanoseconds -= 1000000000;
    }
}

static struct mq_attr attributes(long maxmsg, long msgsize) {
    struct mq_attr attr = {0, maxmsg, msgsize, 0, {0, 0, 0, 0}};
    return attr;
}

static long open_queue(const char *name, long flags, long mode, const struct mq_attr *attr) {
    return SC(MQ_OPEN, P(name), flags, mode, P(attr));
}

static long send(long fd, const void *data, long length, long priority) {
    return SC(MQ_TIMEDSEND, fd, P(data), length, priority, 0);
}

static long send_timed(long fd, const void *data, long length, long priority,
                       const struct timespec *deadline) {
    return SC(MQ_TIMEDSEND, fd, P(data), length, priority, P(deadline));
}

static long receive(long fd, void *data, long length, unsigned *priority) {
    return SC(MQ_TIMEDRECEIVE, fd, P(data), length, P(priority), 0);
}

static long receive_timed(long fd, void *data, long length, unsigned *priority,
                          const struct timespec *deadline) {
    return SC(MQ_TIMEDRECEIVE, fd, P(data), length, P(priority), P(deadline));
}

static long read_file(const char *name, char *bytes, long length) {
    long fd = SC(56, AT_FDCWD, P(name), O_RDONLY | O_CLOEXEC, 0);
    if (fd < 0) return fd;
    long count = SC(63, fd, P(bytes), length - 1);
    CHECK(count >= 0);
    SC(57, fd);
    bytes[count] = 0;
    return count;
}

static int contains(const char *text, const char *needle) {
    for (long i = 0; text[i]; ++i) {
        long j = 0;
        while (needle[j] && text[i + j] == needle[j]) ++j;
        if (!needle[j]) return 1;
    }
    return 0;
}

static int directory_has(const char *wanted) {
    char bytes[2048];
    long fd = SC(56, AT_FDCWD, P("/dev/mqueue"), O_RDONLY | O_DIRECTORY | O_CLOEXEC, 0);
    CHECK(fd >= 0);
    long count = SC(61, fd, P(bytes), sizeof(bytes));
    CHECK(count >= 0);
    SC(57, fd);
    long offset = 0;
    while (offset < count) {
        unsigned short record = *(unsigned short *)(bytes + offset + 16);
        CHECK(record >= 20);
        const char *name = bytes + offset + 19;
        long i = 0;
        while (name[i]) {
            if (name[i] != wanted[i]) break;
            ++i;
        }
        if (name[i] == 0 && wanted[i] == 0) return 1;
        offset += record;
    }
    return 0;
}

static void wait_child(long child) {
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child);
    CHECK(status == 0);
}

static long fork_child(void) {
    long child = SC(220, SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0);
    return child;
}

static void large_queue(void) {
    static char message[131072], received[131072];
    struct rlimit original, large = {512UL * 1024 * 1024, 512UL * 1024 * 1024};
    CHECK(SC(PRLIMIT64, 0, RLIMIT_MSGQUEUE, P(&large), P(&original)) == 0);
    struct mq_attr attr = attributes(2048, sizeof(message));
    long fd = open_queue("mq-large", O_CREAT | O_RDWR | O_NONBLOCK, 0600, &attr);
    CHECK(fd >= 0);
    for (unsigned index = 0; index < sizeof(message); ++index) message[index] = (char)(index * 13);
    CHECK(SC(MQ_TIMEDSEND, fd, P(message), sizeof(message), 0, 0) == 0);
    CHECK(SC(MQ_TIMEDRECEIVE, fd, P(received), sizeof(received), 0, 0) == sizeof(received));
    for (unsigned index = 0; index < sizeof(message); ++index) CHECK(message[index] == received[index]);
    CHECK(SC(57, fd) == 0);
    CHECK(SC(MQ_UNLINK, P("mq-large")) == 0);
    CHECK(SC(PRLIMIT64, 0, RLIMIT_MSGQUEUE, P(&original), 0) == 0);
}

static void queue_limits(void) {
    struct rlimit original, limit;
    CHECK(SC(PRLIMIT64, 0, RLIMIT_MSGQUEUE, 0, P(&original)) == 0);
    CHECK(original.current == 819200 && original.maximum == 819200);
    limit = original;
    struct mq_attr attr = attributes(2, 32);
    // Two 32-byte payloads, each with 48 bytes for a message and a priority node.
    limit.current = 255;
    CHECK(SC(PRLIMIT64, 0, RLIMIT_MSGQUEUE, P(&limit), 0) == 0);
    CHECK(open_queue("mq-budget", O_CREAT | O_RDWR, 0600, &attr) == -EMFILE);
    CHECK(open_queue("mq-budget", O_RDONLY, 0, 0) == -ENOENT);
    limit.current = 256;
    CHECK(SC(PRLIMIT64, 0, RLIMIT_MSGQUEUE, P(&limit), 0) == 0);

    struct rlimit nofile;
    CHECK(SC(PRLIMIT64, 0, RLIMIT_NOFILE, 0, P(&nofile)) == 0);
    struct rlimit zero_files = {0, nofile.maximum};
    CHECK(SC(PRLIMIT64, 0, RLIMIT_NOFILE, P(&zero_files), 0) == 0);
    CHECK(open_queue("mq-budget", O_CREAT | O_RDWR, 0600, &attr) == -EMFILE);
    CHECK(SC(PRLIMIT64, 0, RLIMIT_NOFILE, P(&nofile), 0) == 0);
    CHECK(open_queue("mq-budget", O_RDONLY, 0, 0) == -ENOENT);
    long fd = open_queue("mq-budget", O_CREAT | O_RDWR, 0600, &attr);
    CHECK(fd >= 0 && SC(57, fd) == 0);
    CHECK(open_queue("mq-other-user", O_CREAT | O_RDWR, 0600, &attr) == -EMFILE);
    fd = open_queue("mq-budget", O_RDWR, 0, 0);
    CHECK(fd >= 0);

    long child = fork_child();
    if (!child) {
        struct rlimit inherited;
        CHECK(SC(PRLIMIT64, 0, RLIMIT_MSGQUEUE, 0, P(&inherited)) == 0);
        CHECK(inherited.current == limit.current && inherited.maximum == limit.maximum);
        CHECK(SC(SETRESUID, -1, 1000, -1) == 0);
        CHECK(open_queue("mq-other-user", O_CREAT | O_RDWR, 0600, &attr) == -EMFILE);
        CHECK(SC(SETRESUID, -1, 0, -1) == 0);
        CHECK(SC(SETRESUID, 1000, -1, -1) == 0);
        long other = open_queue("mq-other-user", O_CREAT | O_RDWR, 0600, &attr);
        CHECK(other >= 0);
        CHECK(SC(MQ_UNLINK, P("mq-other-user")) == 0 && SC(57, other) == 0);
        SC(94, 0);
        for (;;) {}
    }
    wait_child(child);

    limit.current = 0;
    CHECK(SC(PRLIMIT64, 0, RLIMIT_MSGQUEUE, P(&limit), 0) == 0);
    long existing = open_queue("mq-budget", O_RDONLY | O_CREAT, 0600, &attr);
    CHECK(existing >= 0 && send(fd, "q", 1, 0) == 0);
    CHECK(SC(57, existing) == 0);

    long holder = SC(56, AT_FDCWD, P("/dev/mqueue/mq-budget"), O_PATH, 0);
    CHECK(holder >= 0);
    CHECK(SC(MQ_UNLINK, P("mq-budget")) == 0 && SC(57, fd) == 0);
    limit.current = 256;
    CHECK(SC(PRLIMIT64, 0, RLIMIT_MSGQUEUE, P(&limit), 0) == 0);
    CHECK(open_queue("mq-budget", O_CREAT | O_RDWR, 0600, &attr) == -EMFILE);
    CHECK(SC(57, holder) == 0);
    fd = open_queue("mq-budget", O_CREAT | O_RDWR, 0600, &attr);
    CHECK(fd >= 0);
    CHECK(SC(MQ_UNLINK, P("mq-budget")) == 0 && SC(57, fd) == 0);
    CHECK(SC(PRLIMIT64, 0, RLIMIT_MSGQUEUE, P(&original), 0) == 0);
}

static void basic(void) {
    struct mq_attr attr = attributes(4, 128);
    long fd = open_queue("mq-basic", O_CREAT | O_RDONLY, 0600, &attr);
    CHECK(fd >= 0);
    struct mq_attr got;
    CHECK(SC(MQ_GETSETATTR, fd, 0, P(&got)) == 0);
    CHECK(got.maxmsg == 4 && got.msgsize == 128 && got.curmsgs == 0 && got.flags == 0);

    CHECK(open_queue("mq-basic", O_CREAT | O_EXCL | O_RDONLY, 0600, &attr) == -EEXIST);
    CHECK(open_queue("mq-absent", O_RDONLY, 0, 0) == -ENOENT);
    CHECK(open_queue("/mq-slash", O_CREAT | O_RDONLY, 0600, &attr) == -EACCES);
    CHECK(open_queue("mq/nested", O_CREAT | O_RDONLY, 0600, &attr) == -EACCES);
    CHECK(open_queue("", O_CREAT | O_RDONLY, 0600, &attr) == -ENOENT);
    CHECK(open_queue(0, O_CREAT | O_RDONLY, 0600, &attr) == -EFAULT);
    for (long i = 0; i < 298; ++i) path[i] = 'q';
    path[298] = 0;
    CHECK(open_queue(path, O_CREAT | O_RDONLY, 0600, &attr) == -ENAMETOOLONG);

    struct mq_attr flags = {O_NONBLOCK, 0, 0, 0, {0, 0, 0, 0}};
    CHECK(SC(MQ_GETSETATTR, fd, P(&flags), P(&got)) == 0);
    CHECK((got.flags & O_NONBLOCK) == 0);
    CHECK(SC(MQ_GETSETATTR, fd, 0, P(&got)) == 0 && (got.flags & O_NONBLOCK) != 0);
    struct mq_attr invalid = {0x400, 0, 0, 0, {0, 0, 0, 0}};
    CHECK(SC(MQ_GETSETATTR, fd, P(&invalid), 0) == -EINVAL);
    struct mq_attr clear = {0, 0, 0, 0, {0, 0, 0, 0}};
    CHECK(SC(MQ_GETSETATTR, fd, P(&clear), 0) == 0);

    long writer = open_queue("mq-basic", O_WRONLY | O_NONBLOCK, 0, 0);
    CHECK(writer >= 0);
    CHECK(send(writer, "a", 1, 1) == 0);
    CHECK(SC(MQ_GETSETATTR, fd, 0, P(&got)) == 0 && got.curmsgs == 1);

    CHECK(read_file("/dev/mqueue/mq-basic", payload, sizeof(payload)) > 0);
    CHECK(contains(payload, "QSIZE:1"));
    CHECK(read_file("/dev/mqueue/mq-missing", payload, sizeof(payload)) == -ENOENT);

    char stat[128];
    CHECK(SC(79, AT_FDCWD, P("/dev/mqueue"), P(stat), 0) == 0);
    CHECK((*(unsigned *)(stat + 16) & 0170000) == 0040000);
    CHECK(SC(79, AT_FDCWD, P("/dev/mqueue/mq-basic"), P(stat), 0) == 0);
    CHECK((*(unsigned *)(stat + 16) & 0170000) == 0100000);
    CHECK(SC(79, AT_FDCWD, P("/dev/mqueue/mq-missing"), P(stat), 0) == -ENOENT);
    CHECK(directory_has("mq-basic"));
    CHECK(directory_has("."));

    long missing_dir = SC(56, AT_FDCWD, P("/dev/mqueue"), O_WRONLY, 0);
    CHECK(missing_dir == -EISDIR);
    long write_attribute = SC(56, AT_FDCWD, P("/dev/mqueue/mq-basic"), O_WRONLY, 0);
    CHECK(write_attribute == -EROFS);

    unsigned priority = 0;
    char message[128];
    CHECK(receive(fd, message, 128, &priority) == 1 && message[0] == 'a' && priority == 1);
    long both = open_queue("mq-basic", O_RDWR, 0, 0);
    CHECK(both >= 0 && send(both, "rw", 2, 2) == 0);
    CHECK(receive(both, message, 128, 0) == 2 && message[0] == 'r' && message[1] == 'w');
    CHECK(SC(57, both) == 0);
    CHECK(open_queue("mq-basic", 3, 0, 0) == -EINVAL);
    CHECK(SC(181, P("mq-basic")) == 0);
    CHECK(SC(181, P("mq-basic")) == -ENOENT);
    CHECK(open_queue("mq-basic", O_RDONLY, 0, 0) == -ENOENT);
    CHECK(send(writer, "b", 1, 0) == 0);
    CHECK(receive(fd, message, 128, &priority) == 1 && message[0] == 'b');
    CHECK(SC(57, writer) == 0 && SC(57, fd) == 0);
}

static void priority(void) {
    struct mq_attr attr = attributes(4, 64);
    long writer = open_queue("mq-priority", O_CREAT | O_WRONLY | O_NONBLOCK, 0600, &attr);
    long reader = open_queue("mq-priority", O_RDONLY | O_NONBLOCK, 0600, &attr);
    CHECK(writer >= 0 && reader >= 0);
    CHECK(send(writer, "low", 3, 1) == 0);
    CHECK(send(writer, "high1", 5, 5) == 0);
    CHECK(send(writer, "high2", 5, 5) == 0);
    CHECK(send(writer, "mid", 3, 3) == 0);
    CHECK(send(writer, "full", 4, 2) == -EAGAIN);

    unsigned priority = 0;
    char message[64];
    CHECK(receive(reader, message, 64, &priority) == 5 && priority == 5);
    CHECK(message[0] == 'h' && message[4] == '1');
    CHECK(receive(reader, message, 64, &priority) == 5 && priority == 5);
    CHECK(message[4] == '2');
    CHECK(receive(reader, message, 64, &priority) == 3 && priority == 3);
    CHECK(message[0] == 'm');
    CHECK(receive(reader, message, 64, &priority) == 3 && priority == 1);
    CHECK(receive(reader, message, 64, &priority) == -EAGAIN);

    CHECK(send(writer, payload, 65, 0) == -EMSGSIZE);
    CHECK(send(writer, "x", 1, 32768) == -EINVAL);
    CHECK(SC(MQ_TIMEDSEND, writer, 0, 1, 0, 0) == -EFAULT);
    CHECK(SC(MQ_TIMEDRECEIVE, reader, 0, 64, P(&priority), 0) == -EFAULT);
    CHECK(SC(MQ_TIMEDRECEIVE, reader, P(message), 64, 0, 0) == -EAGAIN);
    CHECK(receive(reader, message, 63, &priority) == -EMSGSIZE);
    CHECK(receive(writer, message, 64, &priority) == -EBADF);
    CHECK(send(reader, "x", 1, 0) == -EBADF);
    CHECK(send(99, "x", 1, 0) == -EBADF);
    CHECK(SC(MQ_GETSETATTR, 99, 0, P(&attr)) == -EBADF);
    CHECK(SC(MQ_NOTIFY, 99, 0) == -EBADF);

    CHECK(SC(181, P("mq-priority")) == 0);
    CHECK(SC(57, writer) == 0 && SC(57, reader) == 0);
}

static void block(void) {
    install_handler();
    struct mq_attr attr = attributes(1, 16);
    long reader = open_queue("mq-block", O_CREAT | O_RDONLY, 0600, &attr);
    long writer = open_queue("mq-block", O_WRONLY, 0600, &attr);
    long nonblock = open_queue("mq-block", O_RDONLY | O_NONBLOCK, 0600, &attr);
    CHECK(reader >= 0 && writer >= 0 && nonblock >= 0);

    unsigned priority = 0;
    char message[16];
    CHECK(receive(nonblock, message, 16, &priority) == -EAGAIN);

    // Whole-second deadlines remain observable with second-resolution realtime clocks.
    struct timespec deadline;
    timeout_at(&deadline, 1000000000);
    CHECK(receive_timed(reader, message, 16, &priority, &deadline) == -ETIMEDOUT);
    check_expired(&deadline);

    CHECK(send(writer, "x", 1, 0) == 0);
    timeout_at(&deadline, 1000000000);
    CHECK(send_timed(writer, "y", 1, 0, &deadline) == -ETIMEDOUT);
    check_expired(&deadline);
    CHECK(receive(reader, message, 16, &priority) == 1 && message[0] == 'x');

    long parent = SC(172);
    long child = fork_child();
    if (!child) {
        CHECK(receive(reader, message, 16, 0) == 1 && message[0] == 'F');
        SC(94, 0);
        for (;;) {}
    }
    pause_ns(50000000);
    CHECK(send(writer, "F", 1, 0) == 0);
    wait_child(child);

    CHECK(send(writer, "G", 1, 0) == 0);
    child = fork_child();
    if (!child) {
        CHECK(receive(reader, message, 16, &priority) == 1 && message[0] == 'G');
        SC(94, 0);
        for (;;) {}
    }
    pause_ns(50000000);
    CHECK(send(writer, "H", 1, 0) == 0);
    wait_child(child);
    CHECK(receive(reader, message, 16, &priority) == 1 && message[0] == 'H');

    unsigned before = signals;
    child = fork_child();
    if (!child) {
        pause_ns(50000000);
        CHECK(SC(129, parent, SIGUSR1) == 0);
        SC(94, 0);
        for (;;) {}
    }
    timeout_at(&deadline, 2000000000);
    CHECK(receive_timed(reader, message, 16, &priority, &deadline) == -EINTR);
    CHECK(signals == before + 1);
    wait_child(child);

    CHECK(SC(181, P("mq-block")) == 0);
    CHECK(SC(57, reader) == 0 && SC(57, writer) == 0 && SC(57, nonblock) == 0);
}

static void notify(void) {
    install_handler();
    struct mq_attr attr = attributes(4, 32);
    long reader = open_queue("mq-notify", O_CREAT | O_RDONLY, 0600, &attr);
    long writer = open_queue("mq-notify", O_WRONLY, 0600, &attr);
    CHECK(reader >= 0 && writer >= 0);
    char message[32];
    unsigned priority = 0;

    struct sigevent event = {0, SIGUSR1, SIGEV_SIGNAL, {0}};
    CHECK(SC(MQ_NOTIFY, reader, P(&event)) == 0);
    CHECK(SC(MQ_NOTIFY, writer, P(&event)) == -EBUSY);
    CHECK(read_file("/dev/mqueue/mq-notify", payload, sizeof(payload)) > 0);
    CHECK(contains(payload, "NOTIFY:0"));
    CHECK(contains(payload, "SIGEV:10"));

    unsigned before = signals;
    long child = fork_child();
    if (!child) {
        pause_ns(50000000);
        CHECK(send(writer, "N", 1, 7) == 0);
        SC(94, 0);
        for (;;) {}
    }
    pause_ns(200000000);
    CHECK(signals == before + 1);
    CHECK(receive(reader, message, 32, &priority) == 1 && message[0] == 'N' && priority == 7);
    wait_child(child);
    CHECK(read_file("/dev/mqueue/mq-notify", payload, sizeof(payload)) > 0);
    CHECK(contains(payload, "NOTIFY:0"));
    CHECK(contains(payload, "SIGEV:0"));

    struct sigevent none = {0, 0, SIGEV_NONE, {0}};
    CHECK(SC(MQ_NOTIFY, reader, P(&none)) == 0);
    before = signals;
    child = fork_child();
    if (!child) {
        pause_ns(30000000);
        CHECK(send(writer, "M", 1, 0) == 0);
        SC(94, 0);
        for (;;) {}
    }
    pause_ns(100000000);
    CHECK(signals == before);
    CHECK(receive(reader, message, 32, &priority) == 1 && message[0] == 'M');
    wait_child(child);

    CHECK(SC(MQ_NOTIFY, reader, P(&event)) == 0);
    CHECK(SC(MQ_NOTIFY, reader, 0) == 0);
    before = signals;
    child = fork_child();
    if (!child) {
        pause_ns(30000000);
        CHECK(send(writer, "D", 1, 0) == 0);
        SC(94, 0);
        for (;;) {}
    }
    pause_ns(100000000);
    CHECK(signals == before);
    CHECK(receive(reader, message, 32, &priority) == 1 && message[0] == 'D');
    wait_child(child);

    struct sigevent thread = {0, 0, SIGEV_THREAD, {0}};
    CHECK(SC(MQ_NOTIFY, reader, P(&thread)) == -EOPNOTSUPP);
    struct sigevent unsupported = {0, 0, 3, {0}};
    CHECK(SC(MQ_NOTIFY, reader, P(&unsupported)) == -EOPNOTSUPP);
    struct sigevent zero = {0, 0, SIGEV_SIGNAL, {0}};
    CHECK(SC(MQ_NOTIFY, reader, P(&zero)) == -EINVAL);
    struct sigevent kind = {0, SIGUSR1, 7, {0}};
    CHECK(SC(MQ_NOTIFY, reader, P(&kind)) == -EINVAL);

    CHECK(SC(181, P("mq-notify")) == 0);
    CHECK(SC(57, reader) == 0 && SC(57, writer) == 0);
}

static void path_view(void) {
    struct mq_attr attr = attributes(2, 32);
    long fd = open_queue("mq-path", O_CREAT | O_RDONLY, 0600, &attr);
    CHECK(fd >= 0);
    CHECK(send(open_queue("mq-path", O_WRONLY, 0, 0), "P", 1, 0) == 0);

    char stat[128];
    CHECK(SC(79, AT_FDCWD, P("/dev/mqueue/mq-path"), P(stat), 0) == 0);
    CHECK((*(unsigned *)(stat + 16) & 0170000) == 0100000);
    CHECK(*(long *)(stat + 48) > 0);
    CHECK(SC(79, AT_FDCWD, P("/dev/mqueue/mq-path/more"), P(stat), 0) == -ENOTDIR);

    long directory = SC(56, AT_FDCWD, P("/dev/mqueue"), O_RDONLY | O_DIRECTORY, 0);
    CHECK(directory >= 0);
    CHECK(SC(61, directory, P(payload), sizeof(payload)) > 0);
    SC(57, directory);
    CHECK(SC(56, AT_FDCWD, P("/dev/mqueue/mq-path"), O_DIRECTORY, 0) == -ENOTDIR);
    CHECK(SC(56, AT_FDCWD, P("/dev/mqueue/mq-path/"), O_RDONLY, 0) == -ENOTDIR);

    CHECK(SC(35, AT_FDCWD, P("/dev/mqueue/mq-path"), AT_REMOVEDIR) == -ENOTDIR);
    CHECK(SC(35, AT_FDCWD, P("/dev/mqueue/mq-path"), 0) == 0);
    CHECK(SC(35, AT_FDCWD, P("/dev/mqueue/mq-path"), 0) == -ENOENT);
    CHECK(SC(35, AT_FDCWD, P("/dev/mqueue"), 0) == -EBUSY);
    CHECK(open_queue("mq-path", O_RDONLY, 0, 0) == -ENOENT);
    CHECK(receive(fd, payload, 32, (unsigned *)stat) == 1 && payload[0] == 'P');
    CHECK(SC(57, fd) == 0);
}

static void lifecycle(void) {
    struct mq_attr attr = attributes(4, 32);
    long reader = open_queue("mq-life", O_CREAT | O_RDONLY, 0600, &attr);
    long writer = open_queue("mq-life", O_WRONLY | O_NONBLOCK, 0600, &attr);
    CHECK(reader >= 0 && writer >= 0);

    long copy = SC(23, reader);
    CHECK(copy >= 0 && SC(57, reader) == 0);
    struct mq_attr flags = {O_NONBLOCK, 0, 0, 0, {0, 0, 0, 0}};
    CHECK(SC(MQ_GETSETATTR, copy, P(&flags), 0) == 0);
    CHECK(send(writer, "D", 1, 0) == 0);
    char message[32];
    unsigned priority = 0;
    CHECK(receive(copy, message, 32, &priority) == 1 && message[0] == 'D');

    CHECK(SC(181, P("mq-life")) == 0);
    CHECK(open_queue("mq-life", O_RDONLY, 0, 0) == -ENOENT);
    CHECK(send(writer, "U", 1, 0) == 0);
    CHECK(receive(copy, message, 32, &priority) == 1 && message[0] == 'U');

    CHECK(send(writer, "F", 1, 0) == 0);
    long child = fork_child();
    if (!child) {
        CHECK(SC(57, writer) == 0);
        CHECK(receive(copy, message, 32, &priority) == 1 && message[0] == 'F');
        SC(57, copy);
        SC(94, 0);
        for (;;) {}
    }
    CHECK(SC(57, writer) == 0);
    wait_child(child);
    CHECK(SC(57, copy) == 0);

    long fresh = open_queue("mq-life", O_CREAT | O_RDONLY, 0600, &attr);
    CHECK(fresh >= 0);
    struct mq_attr got;
    CHECK(SC(MQ_GETSETATTR, fresh, 0, P(&got)) == 0 && got.curmsgs == 0);
    CHECK(SC(57, fresh) == 0);
    CHECK(SC(181, P("mq-life")) == 0);

    long linked = open_queue("mq-keep", O_CREAT | O_WRONLY, 0600, &attr);
    CHECK(linked >= 0 && send(linked, "K", 1, 0) == 0);
    CHECK(SC(57, linked) == 0);
    long reopened = open_queue("mq-keep", O_RDONLY, 0, 0);
    CHECK(reopened >= 0);
    CHECK(SC(MQ_GETSETATTR, reopened, 0, P(&got)) == 0 && got.curmsgs == 1);
    CHECK(receive(reopened, message, 32, &priority) == 1 && message[0] == 'K');
    CHECK(SC(57, reopened) == 0);
    CHECK(SC(181, P("mq-keep")) == 0);
}

static void permission(void) {
    struct mq_attr attr = attributes(2, 32);
    long previous_umask = SC(166, 0);
    CHECK(previous_umask >= 0);
    long owner = open_queue("mq-perm", O_CREAT | O_RDONLY, 0600, &attr);
    CHECK(owner >= 0);
    CHECK(open_queue("mq-perm", O_WRONLY, 0, 0) >= 0);
    long child = fork_child();
    if (!child) {
        CHECK(SC(146, 1234) == 0);
        CHECK(open_queue("mq-perm", O_RDONLY, 0, 0) == -EACCES);
        CHECK(open_queue("mq-perm", O_WRONLY, 0, 0) == -EACCES);
        CHECK(SC(MQ_UNLINK, P("mq-perm")) == -EACCES);
        SC(94, 0);
        for (;;) {}
    }
    wait_child(child);

    CHECK(open_queue("mq-perm-world", O_CREAT | O_RDONLY, 0606, &attr) >= 0);
    CHECK(open_queue("mq-read-only", O_CREAT | O_RDONLY, 0404, &attr) >= 0);
    CHECK(open_queue("mq-write-only", O_CREAT | O_WRONLY, 0202, &attr) >= 0);
    child = fork_child();
    if (!child) {
        CHECK(SC(144, 1234) == 0);
        CHECK(SC(146, 1234) == 0);
        long read = open_queue("mq-perm-world", O_RDONLY, 0, 0);
        long write = open_queue("mq-perm-world", O_WRONLY, 0, 0);
        long both = open_queue("mq-perm-world", O_RDWR, 0, 0);
        CHECK(read >= 0 && write >= 0 && both >= 0);
        CHECK(open_queue("mq-read-only", O_RDWR, 0, 0) == -EACCES);
        CHECK(open_queue("mq-write-only", O_RDWR, 0, 0) == -EACCES);
        SC(57, both);
        SC(57, read);
        SC(57, write);
        SC(94, 0);
        for (;;) {}
    }
    wait_child(child);

    CHECK(SC(181, P("mq-read-only")) == 0);
    CHECK(SC(181, P("mq-write-only")) == 0);
    CHECK(SC(181, P("mq-perm-world")) == 0);
    CHECK(SC(181, P("mq-perm")) == 0);
    CHECK(SC(57, owner) == 0);
    CHECK(SC(166, previous_umask) == 0);
}

#define MSGGET 186
#define MSGCTL 187
#define MSGRCV 188
#define MSGSND 189
#define IPC_CREAT 01000
#define IPC_EXCL 02000
#define IPC_NOWAIT 04000
#define MSG_NOERROR 010000
#define MSG_EXCEPT 020000
#define MSG_COPY 040000
#define E2BIG 7
#define ENOMSG 42

struct sysv_permissions {
    int key;
    unsigned uid, gid, cuid, cgid, mode;
    unsigned short sequence, pad;
    unsigned long reserved[2];
};
struct sysv_status {
    struct sysv_permissions permission;
    long sent, received, changed;
    unsigned long bytes, count, limit;
    int sender, receiver;
    unsigned long reserved[2];
};
struct sysv_message { long type; char data[4]; };
_Static_assert(sizeof(struct sysv_status) == 120, "System V message queue status layout");

static void sysv(void) {
    const int key = 0x1234;
    long queue = SC(MSGGET, key, IPC_CREAT | IPC_EXCL | 0600);
    CHECK(queue >= 0);
    CHECK(SC(MSGGET, key, 0400) == queue);
    CHECK(SC(MSGGET, key, IPC_CREAT | IPC_EXCL | 0600) == -EEXIST);
    long anonymous = SC(MSGGET, 0, 0600);
    CHECK(anonymous >= 0 && anonymous != queue);
    CHECK(SC(MSGCTL, anonymous, 0, 0) == 0);

    struct sysv_message first = {5, {'a', 'b', 'c', 'd'}};
    struct sysv_message second = {2, {'z'}};
    struct sysv_message result;
    CHECK(SC(MSGSND, queue, P(&first), 4, 0) == 0);
    CHECK(SC(MSGSND, queue, P(&second), 1, 0) == 0);
    CHECK(SC(MSGRCV, queue, P(&result), 1, 5, IPC_NOWAIT) == -E2BIG);
    CHECK(SC(MSGRCV, queue, P(&result), 4, 0, IPC_NOWAIT | MSG_COPY) == 4);
    CHECK(result.type == 5 && result.data[3] == 'd');

    struct sysv_status status;
    CHECK(SC(MSGCTL, queue, 2, P(&status)) == 0);
    CHECK(status.permission.key == key && status.count == 2 && status.bytes == 5);
    CHECK(status.sender == SC(172, 0));
    char listing[512];
    CHECK(read_file("/proc/sysvipc/msg", listing, sizeof(listing)) > 0);
    CHECK(contains(listing, "msqid perms") && contains(listing, "4660"));
    CHECK(SC(MSGRCV, queue, P(&result), 4, -8, IPC_NOWAIT) == 1);
    CHECK(result.type == 2 && result.data[0] == 'z');
    CHECK(SC(MSGRCV, queue, P(&result), 2, 2, IPC_NOWAIT | MSG_EXCEPT | MSG_NOERROR) == 2);
    CHECK(result.type == 5 && result.data[1] == 'b');
    CHECK(SC(MSGRCV, queue, P(&result), 4, 0, IPC_NOWAIT) == -ENOMSG);

    status.limit = 1;
    CHECK(SC(MSGCTL, queue, 1, P(&status)) == 0);
    CHECK(SC(MSGSND, queue, P(&second), 0, 0) == 0);
    CHECK(SC(MSGSND, queue, P(&second), 0, IPC_NOWAIT) == -EAGAIN);
    CHECK(SC(MSGRCV, queue, P(&result), 0, 0, IPC_NOWAIT) == 0);
    CHECK(result.type == 2);

    long child = fork_child();
    if (child == 0) {
        pause_ns(10 * 1000 * 1000);
        CHECK(SC(MSGSND, queue, P(&second), 1, 0) == 0);
        SC(94, 0);
        for (;;) {}
    }
    CHECK(SC(MSGRCV, queue, P(&result), 4, 0, 0) == 1);
    CHECK(result.type == 2 && result.data[0] == 'z');
    wait_child(child);

    child = fork_child();
    if (child == 0) {
        CHECK(SC(146, 1234) == 0);
        CHECK(SC(MSGGET, key, 0400) == -EACCES);
        CHECK(SC(MSGSND, queue, P(&second), 1, IPC_NOWAIT) == -EACCES);
        CHECK(SC(MSGCTL, queue, 0, 0) == -1);
        SC(94, 0);
        for (;;) {}
    }
    wait_child(child);
    CHECK(SC(MSGCTL, queue, 2, P(&status)) == 0);
    CHECK(status.count == 0 && status.bytes == 0 && status.receiver == SC(172, 0));
    CHECK(SC(MSGCTL, queue, 0, 0) == 0);
    CHECK(SC(MSGGET, key, 0) == -ENOENT);
    CHECK(read_file("/proc/sysvipc/msg", listing, sizeof(listing)) > 0);
    CHECK(!contains(listing, "4660"));
    CHECK(SC(MSGCTL, queue, 2, P(&status)) == -EINVAL);
}

#define SEMGET 190
#define SEMCTL 191
#define SEMTIMEDOP 192
#define SEMOP 193
#define SEM_UNDO 0x1000
#define SEM_GETVAL 12
#define SEM_GETALL 13
#define SEM_GETNCNT 14
#define SEM_GETZCNT 15
#define SEM_SETVAL 16
#define SEM_SETALL 17
#define EIDRM 43
#define ERANGE 34

struct semaphore_action { unsigned short index; short delta; unsigned short flags; };
struct semaphore_status {
    struct sysv_permissions permission;
    long operated, changed;
    unsigned long count, reserved[2];
};
_Static_assert(sizeof(struct semaphore_action) == 6, "System V semaphore operation layout");
_Static_assert(sizeof(struct semaphore_status) == 88, "System V semaphore status layout");

static void semaphore_waiter(long set, int command) {
    for (unsigned attempt = 0; attempt < 500; ++attempt) {
        if (SC(SEMCTL, set, 0, command) == 1) return;
        pause_ns(1000 * 1000);
    }
    mqueue_fail(__LINE__);
}

static void semaphore(void) {
    const int key = 0x1235;
    long set = SC(SEMGET, key, 2, IPC_CREAT | IPC_EXCL | 0600);
    CHECK(set >= 0);
    CHECK(SC(SEMGET, key, 0, 0400) == set);
    CHECK(SC(SEMGET, key, 3, 0400) == -EINVAL);
    CHECK(SC(SEMGET, key, 2, IPC_CREAT | IPC_EXCL | 0600) == -EEXIST);

    struct semaphore_status status;
    CHECK(SC(SEMCTL, set, 0, 2, P(&status)) == 0);
    CHECK(status.permission.key == key && status.count == 2 && status.operated == 0);
    char listing[512];
    CHECK(read_file("/proc/sysvipc/sem", listing, sizeof(listing)) > 0);
    CHECK(contains(listing, "semid perms") && contains(listing, "\n      4661 "));
    unsigned short values[2] = {1, 0};
    CHECK(SC(SEMCTL, set, 0, SEM_SETALL, P(values)) == 0);
    const struct semaphore_action reject[] = {{0, -1, 0}, {1, -1, IPC_NOWAIT}};
    CHECK(SC(SEMOP, set, P(reject), 2) == -EAGAIN);
    CHECK(SC(SEMCTL, set, 0, SEM_GETALL, P(values)) == 0);
    CHECK(values[0] == 1 && values[1] == 0);
    const struct semaphore_action invalid[] = {{0, -1, 0}, {1, 32767, 0}, {1, 1, 0}};
    CHECK(SC(SEMOP, set, P(invalid), 3) == -ERANGE);
    CHECK(SC(SEMCTL, set, 0, SEM_GETALL, P(values)) == 0);
    CHECK(values[0] == 1 && values[1] == 0);
    const struct semaphore_action advance[] = {{0, -1, 0}, {0, 0, 0}, {1, 2, 0}};
    CHECK(SC(SEMOP, set, P(advance), 3) == 0);
    CHECK(SC(SEMCTL, set, 0, SEM_GETALL, P(values)) == 0);
    CHECK(values[0] == 0 && values[1] == 2);
    CHECK(SC(SEMCTL, set, 0, 2, P(&status)) == 0 && status.operated >= status.changed);

    const struct semaphore_action down = {0, -1, 0};
    const struct timespec timeout = {0, 5 * 1000 * 1000};
    CHECK(SC(SEMTIMEDOP, set, P(&down), 1, P(&timeout)) == -EAGAIN);
    CHECK(SC(SEMCTL, set, 0, SEM_GETNCNT) == 0);
    CHECK(SC(SEMCTL, set, 0, SEM_GETVAL) == 0);

    long child = fork_child();
    if (child == 0) {
        const struct semaphore_action zero = {0, 0, 0};
        CHECK(SC(SEMOP, set, P(&down), 1) == 0);
        CHECK(SC(SEMCTL, set, 0, SEM_GETVAL) == 1);
        CHECK(SC(SEMOP, set, P(&zero), 1) == -EIDRM);
        SC(94, 0);
        for (;;) {}
    }
    semaphore_waiter(set, SEM_GETNCNT);
    CHECK(SC(SEMCTL, set, 0, SEM_SETVAL, 2) == 0);
    semaphore_waiter(set, SEM_GETZCNT);
    CHECK(SC(SEMCTL, set, 0, 0, 0) == 0);
    wait_child(child);
    CHECK(SC(SEMCTL, set, 0, SEM_GETVAL) == -EINVAL);
    CHECK(SC(SEMGET, key, 0, 0) == -ENOENT);
    CHECK(read_file("/proc/sysvipc/sem", listing, sizeof(listing)) > 0);
    CHECK(!contains(listing, "\n      4661 "));

    set = SC(SEMGET, 0, 1, 0600);
    CHECK(set >= 0 && SC(SEMCTL, set, 0, SEM_SETVAL, 2) == 0);
    child = fork_child();
    if (child == 0) {
        const struct semaphore_action undo = {0, -1, SEM_UNDO};
        CHECK(SC(SEMOP, set, P(&undo), 1) == 0);
        CHECK(SC(SEMCTL, set, 0, SEM_GETVAL) == 1);
        CHECK(SC(146, 1234) == 0);
        CHECK(SC(SEMOP, set, P(&down), 1) == -EACCES);
        SC(94, 0);
        for (;;) {}
    }
    wait_child(child);
    CHECK(SC(SEMCTL, set, 0, SEM_GETVAL) == 2);
    CHECK(SC(SEMCTL, set, 0, 0, 0) == 0);
}

int mqueue_main(const char *mode) {
    if (mode[0] == 'b' && mode[1] == 'a') { queue_limits(); large_queue(); basic(); }
    else if (mode[0] == 'p' && mode[1] == 'r') priority();
    else if (mode[0] == 'b' && mode[1] == 'l') block();
    else if (mode[0] == 'n') notify();
    else if (mode[0] == 'p' && mode[1] == 'a') path_view();
    else if (mode[0] == 'l') lifecycle();
    else if (mode[0] == 's' && mode[1] == 'y') sysv();
    else if (mode[0] == 's' && mode[1] == 'e') semaphore();
    else if (mode[0] == 'p' && mode[1] == 'e') permission();
    else mqueue_fail(__LINE__);
    return 42;
}
