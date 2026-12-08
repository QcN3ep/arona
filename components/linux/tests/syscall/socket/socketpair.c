// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "socket.h"

#define SOCKETPAIR 199
#define STREAM 1
#define DATAGRAM 2
#define SEQPACKET 5
#define NONBLOCK 0x800
#define CLOEXEC 0x80000
#define PEEK 2
#define TRUNC 0x20
#define DONTWAIT 0x40
#define NOSIGNAL 0x4000
#define SHUT_RD 0
#define SHUT_WR 1
#define SHUT_BOTH 2
#define POLLRDHUP 0x2000

static unsigned char payload[131072];
static unsigned char scratch[131072];
static volatile unsigned signals;

static void close_fd(long fd) { CHECK(SC(57, fd) == 0); }

static void pause_ns(long ns) {
    struct timespec duration = {0, ns};
    CHECK(SC(101, P(&duration), 0) == 0);
}

static int same(const unsigned char *left, const unsigned char *right, unsigned long count) {
    for (unsigned long index = 0; index < count; ++index) {
        if (left[index] != right[index]) return 0;
    }
    return 1;
}

static void make_pair(int type, int flags, int pair[2]) {
    CHECK(SC(SOCKETPAIR, 1, type | flags, 0, P(pair)) == 0);
    CHECK(pair[0] >= 0 && pair[1] >= 0 && pair[0] != pair[1]);
}

static short poll_wait(long fd, short events, long seconds) {
    struct pollfd poll = {fd, events, 0};
    struct timespec duration = {seconds, 0};
    CHECK(SC(73, P(&poll), 1, P(&duration), 0, 8) == 1);
    return poll.revents;
}

static short poll_now(long fd, short events) {
    struct pollfd poll = {fd, events, 0};
    struct timespec zero = {0, 0};
    long count = SC(73, P(&poll), 1, P(&zero), 0, 8);
    CHECK(count == 0 || count == 1);
    return poll.revents;
}

static void handler(int number) {
    if (number == 13) ++signals;
}

static void stream_send_batch(void) {
    int pair[2];
    make_pair(STREAM, NONBLOCK, pair);

    struct iovec buffers[] = {{payload, sizeof(payload)}, {"X", 1}};
    struct message_entry messages[] = {
        {{0, 0, 0, &buffers[0], 1, 0, 0, 0, 0}, 99},
        {{0, 0, 0, &buffers[1], 1, 0, 0, 0, 0}, 99},
    };
    CHECK(SC(269, pair[0], P(messages), 2, 0) == 1);
    CHECK(messages[0].length > 0 && messages[0].length < sizeof(payload));
    CHECK(messages[1].length == 99);
    CHECK(SC(63, pair[1], P(scratch), sizeof(scratch)) == messages[0].length);
    CHECK(SC(63, pair[1], P(scratch), 1) == -11);

    close_fd(pair[1]);
    CHECK(SC(269, pair[0], P(messages), 2, NOSIGNAL) == -32);
    close_fd(pair[0]);
}

static void stream_io(void) {
    int pair[2];
    make_pair(STREAM, 0, pair);
    for (unsigned i = 0; i < sizeof(payload); ++i) payload[i] = i * 29;
    CHECK(SC(64, pair[0], P(payload), 4096) == 4096);
    unsigned char *buffer = scratch;
    CHECK(SC(63, pair[1], P(buffer), 1000) == 1000);
    CHECK(same(buffer, payload, 1000));
    CHECK(SC(63, pair[1], P(buffer), 4096) == 3096);
    CHECK(same(buffer, payload + 1000, 3096));
    CHECK(SC(207, pair[1], P(buffer), 1, DONTWAIT, 0, 0) == -11);
    // Both directions carry independent byte streams.
    CHECK(SC(64, pair[1], P("reply"), 5) == 5);
    CHECK(SC(63, pair[0], P(buffer), 5) == 5);
    CHECK(same(buffer, (const unsigned char *)"reply", 5));
    // A zero-length write does not publish a byte.
    CHECK(SC(64, pair[0], P(payload), 0) == 0);
    CHECK(poll_now(pair[1], 1) == 0);
    // Nonblocking sends stop when the configured socket buffer fills.
    CHECK(SC(206, pair[0], P(payload), 70000, DONTWAIT, 0, 0) == 65536);
    CHECK(SC(63, pair[1], P(buffer), 1000) == 1000);
    CHECK(same(buffer, payload, 1000));
    CHECK(SC(63, pair[1], P(buffer), 65536) == 64536);
    CHECK(same(buffer, payload + 1000, 64536));
    // Duplicated descriptors share the same receive queue.
    CHECK(SC(64, pair[0], P("12"), 2) == 2);
    long copy = SC(23, pair[1]);
    CHECK(copy >= 0);
    CHECK(SC(63, copy, P(buffer), 1) == 1 && buffer[0] == '1');
    CHECK(SC(63, pair[1], P(buffer), 1) == 1 && buffer[0] == '2');
    close_fd(copy);
    close_fd(pair[0]);
    close_fd(pair[1]);
}

static void stream_peek(void) {
    int pair[2];
    make_pair(STREAM, 0, pair);
    CHECK(SC(64, pair[0], P("abcd"), 4) == 4);
    unsigned char buffer[8] = {0};
    CHECK(SC(207, pair[1], P(buffer), 2, PEEK, 0, 0) == 2);
    CHECK(same(buffer, (const unsigned char *)"ab", 2));
    CHECK(SC(63, pair[1], P(buffer), 4) == 4);
    CHECK(same(buffer, (const unsigned char *)"abcd", 4));
    CHECK(SC(207, pair[1], P(buffer), 1, DONTWAIT, 0, 0) == -11);
    close_fd(pair[0]);
    close_fd(pair[1]);
}

static void stream_eof(void) {
    int pair[2];
    make_pair(STREAM, 0, pair);
    CHECK(SC(64, pair[1], P("data"), 4) == 4);
    close_fd(pair[1]);
    unsigned char buffer[8] = {0};
    CHECK(SC(63, pair[0], P(buffer), 8) == 4);
    CHECK(same(buffer, (const unsigned char *)"data", 4));
    CHECK(SC(63, pair[0], P(buffer), 8) == 0);
    CHECK(SC(206, pair[0], P("x"), 1, NOSIGNAL, 0, 0) == -32);
    short events = poll_now(pair[0], 1 | 4);
    CHECK(events & 1);
    CHECK(events & 16);
    CHECK((events & 4) == 0);
    close_fd(pair[0]);

    // A broken stream write raises SIGPIPE unless MSG_NOSIGNAL is supplied.
    struct { long handler; unsigned long flags, mask; } action = {P(handler), 0, 0};
    CHECK(SC(134, 13, P(&action), 0, 8) == 0);
    make_pair(STREAM, 0, pair);
    close_fd(pair[1]);
    unsigned before = signals;
    CHECK(SC(64, pair[0], P("x"), 1) == -32);
    CHECK(signals == before + 1);
    CHECK(SC(206, pair[0], P("x"), 1, NOSIGNAL, 0, 0) == -32);
    CHECK(signals == before + 1);
    close_fd(pair[0]);
}

static void stream_shutdown(void) {
    int pair[2];
    make_pair(STREAM, 0, pair);
    CHECK(SC(64, pair[0], P("abc"), 3) == 3);
    CHECK(SC(210, pair[0], SHUT_WR) == 0);
    unsigned char buffer[8] = {0};
    CHECK(SC(63, pair[1], P(buffer), 8) == 3);
    CHECK(same(buffer, (const unsigned char *)"abc", 3));
    CHECK(SC(63, pair[1], P(buffer), 8) == 0);
    CHECK(SC(206, pair[0], P("x"), 1, NOSIGNAL, 0, 0) == -32);
    CHECK(SC(64, pair[1], P("xyz"), 3) == 3);
    CHECK(SC(63, pair[0], P(buffer), 3) == 3);
    CHECK(SC(210, pair[0], SHUT_RD) == 0);
    CHECK(SC(63, pair[0], P(buffer), 1) == 0);
    CHECK(SC(206, pair[1], P("x"), 1, NOSIGNAL, 0, 0) == -32);
    CHECK(SC(210, pair[1], SHUT_BOTH) == 0);
    short events = poll_now(pair[1], 1 | 4);
    CHECK(events & 1);
    CHECK(events & 16);
    CHECK(SC(210, pair[1], 3) == -22);
    close_fd(pair[0]);
    close_fd(pair[1]);
}

static void stream_nonblocking(void) {
    int pair[2];
    make_pair(STREAM, NONBLOCK, pair);
    CHECK((SC(25, pair[0], 3) & NONBLOCK) != 0);
    CHECK((SC(25, pair[1], 3) & NONBLOCK) != 0);
    unsigned char buffer[8];
    CHECK(SC(63, pair[0], P(buffer), 1) == -11);
    CHECK(SC(207, pair[0], P(buffer), 1, DONTWAIT, 0, 0) == -11);
    CHECK(SC(64, pair[0], P(payload), 65536) == 65536);
    CHECK(SC(64, pair[0], P(payload), 1) == -11);
    CHECK(SC(206, pair[0], P(payload), 1, DONTWAIT | NOSIGNAL, 0, 0) == -11);
    long copy = SC(23, pair[0]);
    CHECK(copy >= 0);
    CHECK(SC(25, copy, 4, 0) == 0);
    CHECK((SC(25, pair[0], 3) & NONBLOCK) == 0);
    CHECK((SC(25, copy, 3) & NONBLOCK) == 0);
    CHECK(SC(25, pair[0], 4, NONBLOCK) == 0);
    CHECK(SC(63, pair[1], P(buffer), 1) == 1);
    CHECK(SC(64, pair[0], P(payload), 1) == 1);
    close_fd(copy);
    close_fd(pair[0]);
    close_fd(pair[1]);
}

static void stream_poll(void) {
    int pair[2];
    make_pair(STREAM, 0, pair);
    CHECK((poll_now(pair[0], 1 | 4) & 4) != 0);
    CHECK((poll_now(pair[1], 1) & 1) == 0);
    CHECK(SC(64, pair[0], P("p"), 1) == 1);
    short events = poll_now(pair[1], 1);
    CHECK(events & 1);
    CHECK((poll_now(pair[1], 4) & 4) != 0);
    CHECK(SC(210, pair[0], SHUT_WR) == 0);
    events = poll_now(pair[1], 1);
    CHECK(events & 1);
    CHECK(SC(63, pair[1], P(payload), 1) == 1);
    CHECK(SC(63, pair[1], P(payload), 1) == 0);
    close_fd(pair[0]);
    events = poll_now(pair[1], 1 | 4);
    CHECK(events & 1);
    CHECK(events & 16);
    CHECK((events & 4) == 0);
    close_fd(pair[1]);
}

static void stream_fork(void) {
    int pair[2];
    make_pair(STREAM, 0, pair);
    long copy = SC(23, pair[1]);
    CHECK(copy >= 0);
    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (!child) {
        close_fd(pair[0]);
        close_fd(copy);
        pause_ns(50000000);
        unsigned long received = 0;
        while (received < sizeof(payload)) {
            long count = SC(63, pair[1], P(scratch), sizeof(scratch));
            CHECK(count > 0 && (unsigned long)count <= sizeof(payload) - received);
            CHECK(same(scratch, payload + received, count));
            received += count;
        }
        CHECK(SC(64, pair[1], P("K"), 1) == 1);
        close_fd(pair[1]);
        SC(94, 0);
        for (;;) {}
    }
    close_fd(pair[1]);
    close_fd(copy);
    CHECK(SC(64, pair[0], P(payload), sizeof(payload)) == sizeof(payload));
    short events = poll_wait(pair[0], 1, 2);
    CHECK(events & 1);
    unsigned char buffer[8];
    CHECK(SC(63, pair[0], P(buffer), 1) == 1 && buffer[0] == 'K');
    CHECK(SC(63, pair[0], P(buffer), 1) == 0);
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child);
    CHECK(status == 0);
    close_fd(pair[0]);
}

static void datagram(void) {
    int pair[2];
    make_pair(DATAGRAM, 0, pair);
    unsigned char *buffer = scratch;
    CHECK(SC(206, pair[0], P("one"), 3, 0, 0, 0) == 3);
    CHECK(SC(206, pair[0], P("two"), 3, 0, 0, 0) == 3);
    CHECK(SC(207, pair[1], P(buffer), 8, 0, 0, 0) == 3);
    CHECK(same(buffer, (const unsigned char *)"one", 3));
    CHECK(SC(207, pair[1], P(buffer), 8, 0, 0, 0) == 3);
    CHECK(same(buffer, (const unsigned char *)"two", 3));
    // Peeking preserves one complete datagram.
    CHECK(SC(206, pair[0], P("peek"), 4, 0, 0, 0) == 4);
    CHECK(SC(207, pair[1], P(buffer), 2, PEEK, 0, 0) == 2);
    CHECK(same(buffer, (const unsigned char *)"pe", 2));
    CHECK(SC(207, pair[1], P(buffer), 8, 0, 0, 0) == 4);
    CHECK(same(buffer, (const unsigned char *)"peek", 4));
    // A short receive discards the rest unless PEEK is set.
    CHECK(SC(206, pair[0], P("trunc"), 5, 0, 0, 0) == 5);
    CHECK(SC(207, pair[1], P(buffer), 2, TRUNC, 0, 0) == 5);
    CHECK(same(buffer, (const unsigned char *)"tr", 2));
    CHECK(SC(207, pair[1], P(buffer), 1, DONTWAIT, 0, 0) == -11);
    // Empty datagrams remain distinct messages.
    CHECK(SC(206, pair[0], P(buffer), 0, 0, 0, 0) == 0);
    CHECK(poll_now(pair[1], 1) & 1);
    CHECK(SC(207, pair[1], P(buffer), 0, 0, 0, 0) == 0);
    CHECK(!(poll_now(pair[1], 1) & 1));
    CHECK(SC(207, pair[1], P(buffer), 1, DONTWAIT, 0, 0) == -11);
    // The whole payload is one datagram and oversized sends are rejected.
    for (unsigned i = 0; i < 65507; ++i) payload[i] = i * 7;
    CHECK(SC(206, pair[0], P(payload), 65507, DONTWAIT, 0, 0) == 65507);
    CHECK(SC(206, pair[0], P(buffer), 64, DONTWAIT, 0, 0) == -11);
    CHECK(SC(207, pair[1], P(buffer), 65536, 0, 0, 0) == 65507);
    CHECK(same(buffer, payload, 65507));
    CHECK(SC(206, pair[0], P(payload), 65508, DONTWAIT, 0, 0) == 65508);
    CHECK(SC(207, pair[1], P(buffer), 65536, 0, 0, 0) == 65508);
    CHECK(same(buffer, payload, 65508));
    CHECK(SC(206, pair[0], P(payload), 65536, DONTWAIT, 0, 0) == 65536);
    CHECK(!(poll_now(pair[0], 4) & 4));
    CHECK(SC(206, pair[0], P(buffer), 0, DONTWAIT, 0, 0) == -11);
    CHECK(SC(207, pair[1], P(buffer), 65536, 0, 0, 0) == 65536);
    CHECK(poll_now(pair[0], 4) & 4);
    CHECK(SC(206, pair[0], P(payload), 65545, DONTWAIT, 0, 0) == -90);
    // An unnamed peer reports a zero-length source address.
    CHECK(SC(206, pair[0], P("x"), 1, 0, 0, 0) == 1);
    unsigned length = 16;
    CHECK(SC(207, pair[1], P(buffer), 8, 0, P(payload), P(&length)) == 1);
    CHECK(length == 0);
    close_fd(pair[1]);
    CHECK(SC(206, pair[0], P("x"), 1, DONTWAIT | NOSIGNAL, 0, 0) == -32);
    CHECK(SC(207, pair[0], P(buffer), 1, DONTWAIT, 0, 0) == 0);
    close_fd(pair[0]);
}

static void errors(void) {
    int pair[2] = {-1, -1};
    CHECK(SC(SOCKETPAIR, 0, STREAM, 0, P(pair)) == -97);
    CHECK(SC(SOCKETPAIR, 2, STREAM, 0, P(pair)) == -95);
    CHECK(SC(SOCKETPAIR, 10, DATAGRAM, 17, P(pair)) == -95);
    CHECK(SC(SOCKETPAIR, 2, STREAM, 17, P(pair)) == -93);
    CHECK(SC(SOCKETPAIR, 2, 75, 0, P(pair)) == -22);
    CHECK(SC(SOCKETPAIR, 1, 3, 1, P(pair)) == 0);
    int type = 0;
    unsigned size = sizeof(type);
    CHECK(SC(209, pair[0], 1, 3, P(&type), P(&size)) == 0 && type == DATAGRAM);
    close_fd(pair[0]);
    close_fd(pair[1]);
    CHECK(SC(SOCKETPAIR, 1, STREAM, 6, P(pair)) == -93);
    CHECK(SC(SOCKETPAIR, 1, STREAM | 0x40000000, 0, P(pair)) == -22);
    CHECK(SC(SOCKETPAIR, 1, STREAM, 0, 0) == -14);
    CHECK(SC(SOCKETPAIR, 1, STREAM, 0, P(pair)) == 0);
    CHECK(SC(210, pair[0], 3) == -22);
    CHECK(SC(203, pair[0], 0, 0) == -106);
    CHECK(SC(201, pair[0], 8) == -95);
    CHECK(SC(200, pair[0], 0, 0) == -22);
    unsigned char address[16] = {0};
    unsigned length = sizeof(address);
    CHECK(SC(204, pair[0], P(address), P(&length)) == 0);
    CHECK(length == 2 && address[0] == 1 && address[1] == 0);
    length = sizeof(address);
    CHECK(SC(205, pair[0], P(address), P(&length)) == 0);
    CHECK(length == 2 && address[0] == 1 && address[1] == 0);
    CHECK(SC(206, pair[0], P("x"), 1, 1, 0, 0) == -95);
    CHECK(SC(207, pair[0], P(address), 1, 1, 0, 0) == -95);
    CHECK(SC(206, 1, P("x"), 1, 0, 0, 0) == -88);
    int value = 0;
    length = 4;
    CHECK(SC(209, pair[0], 1, 3, P(&value), P(&length)) == 0 && length == 4 && value == 1);
    length = 4;
    CHECK(SC(209, pair[0], 1, 4, P(&value), P(&length)) == 0 && length == 4 && value == 0);
    CHECK(SC(208, pair[0], 1, 2, P(&value), 4) == -95);
    CHECK(SC(209, pair[0], 1, 99, P(&value), P(&length)) == -92);
    close_fd(pair[0]);
    close_fd(pair[1]);

    CHECK(SC(SOCKETPAIR, 1, STREAM | CLOEXEC, 0, P(pair)) == 0);
    CHECK(SC(25, pair[0], 1) == 1 && SC(25, pair[1], 1) == 1);
    close_fd(pair[0]);
    close_fd(pair[1]);
}

static void stream_vectored(void) {
    int pair[2];
    make_pair(STREAM, 0, pair);
    struct iovec input[] = {{(void *)"ab", 2}, {(void *)"cd", 2}};
    struct message send = {0, 0, 0, input, 2, 0, 0, 0, 0};
    CHECK(SC(211, pair[0], P(&send), 0) == 4);
    unsigned char buffer[4] = {0};
    struct iovec first[] = {{buffer, 1}, {buffer + 1, 3}};
    struct message receive = {0, 0, 0, first, 2, 0, 0, 0, 0};
    CHECK(SC(212, pair[1], P(&receive), 0) == 4);
    CHECK(receive.name_length == 0 && receive.flags == 0);
    CHECK(same(buffer, (const unsigned char *)"abcd", 4));
    CHECK(SC(64, pair[0], P("wxyz"), 4) == 4);
    unsigned char peek[2] = {0};
    struct iovec second[] = {{peek, 2}};
    struct message peek_message = {0, 0, 0, second, 1, 0, 0, 0, 0};
    CHECK(SC(212, pair[1], P(&peek_message), PEEK) == 2);
    CHECK(same(peek, (const unsigned char *)"wx", 2));
    CHECK(SC(212, pair[1], P(&receive), 0) == 4);
    CHECK(same(buffer, (const unsigned char *)"wxyz", 4));
    close_fd(pair[0]);
    close_fd(pair[1]);
}

static void stream_timeout(void) {
    int pair[2];
    make_pair(STREAM, 0, pair);
    struct { long seconds, microseconds; } timeout = {0, 10000};
    CHECK(SC(208, pair[0], 1, 20, P(&timeout), sizeof(timeout)) == 0);
    unsigned char byte = 0;
    CHECK(SC(63, pair[0], P(&byte), 1) == -11);
    CHECK(SC(208, pair[0], 1, 21, P(&timeout), sizeof(timeout)) == 0);
    CHECK(SC(64, pair[0], P(payload), 65536) == 65536);
    CHECK(SC(64, pair[0], P(&byte), 1) == -11);
    close_fd(pair[0]);
    close_fd(pair[1]);
}

static void datagram_vectored(void) {
    int pair[2];
    make_pair(DATAGRAM, 0, pair);
    int kind = 0;
    unsigned length = 4;
    CHECK(SC(209, pair[0], 1, 3, P(&kind), P(&length)) == 0 && kind == 2);
    struct iovec input[] = {{(void *)"ab", 2}, {(void *)"cde", 3}};
    struct message send = {0, 0, 0, input, 2, 0, 0, 0, 0};
    CHECK(SC(211, pair[0], P(&send), 0) == 5);
    unsigned char small[2] = {0};
    struct iovec output[] = {{small, 2}};
    struct message receive = {0, 0, 0, output, 1, 0, 0, 0, 0};
    CHECK(SC(212, pair[1], P(&receive), TRUNC) == 5);
    CHECK(small[0] == 'a' && small[1] == 'b');
    CHECK((receive.flags & TRUNC) != 0);
    CHECK(SC(207, pair[1], P(small), 1, DONTWAIT, 0, 0) == -11);
    close_fd(pair[0]);
    close_fd(pair[1]);
}

static void unbound_stream(void) {
    long fd = SC(198, 1, STREAM | NONBLOCK | CLOEXEC, 0);
    CHECK(fd >= 0);
    CHECK(SC(25, fd, 1) == 1);
    CHECK((SC(25, fd, 3) & NONBLOCK) != 0);
    CHECK(poll_now(fd, 1 | 4) == (4 | 16));

    unsigned short address = 0;
    unsigned length = sizeof(address);
    CHECK(SC(204, fd, P(&address), P(&length)) == 0 && length == 2 && address == 1);
    CHECK(SC(205, fd, P(&address), P(&length)) == -107);
    CHECK(SC(201, fd, 8) == -22);
    CHECK(SC(202, fd, 0, 0) == -22);
    CHECK(SC(206, fd, P("x"), 1, NOSIGNAL, 0, 0) == -107);
    char byte;
    CHECK(SC(207, fd, P(&byte), 1, DONTWAIT, 0, 0) == -22);
    CHECK(SC(210, fd, SHUT_BOTH) == 0);
    close_fd(fd);
}

struct unix_address { unsigned short family; char path[108]; };

static void pathname_datagram(void) {
    static const struct unix_address receiver = {1, "/tmp/linux-unix-dgram-recv"};
    struct unix_address sender = {1, "/tmp/linux-unix-dgram-send"};
    long rx = SC(198, 1, DATAGRAM | NONBLOCK, 0);
    long tx = SC(198, 1, DATAGRAM, 0);
    CHECK(rx >= 0 && tx >= 0);
    CHECK(SC(200, rx, P(&receiver), sizeof(receiver)) == 0);
    CHECK(SC(200, tx, P(&sender), sizeof(sender)) == 0);
    CHECK(poll_now(rx, 1) == 0);
    CHECK(SC(206, tx, P("abc"), 3, 0, P(&receiver), sizeof(receiver)) == 3);
    CHECK((poll_now(rx, 1) & 1) != 0);

    struct unix_address source = {0};
    unsigned length = sizeof(source);
    char buffer[8];
    CHECK(SC(207, rx, P(buffer), 1, PEEK | TRUNC, P(&source), P(&length)) == 3);
    CHECK(source.family == 1 && length == 2 + sizeof("/tmp/linux-unix-dgram-send"));
    CHECK(same((const unsigned char *)source.path, (const unsigned char *)sender.path, length - 2));
    CHECK(SC(63, rx, P(buffer), sizeof(buffer)) == 3 && buffer[0] == 'a' && buffer[2] == 'c');
    CHECK(SC(207, rx, P(buffer), sizeof(buffer), 0, 0, 0) == -11);

    struct iovec reply = {"ok", 2};
    struct message request = {&sender, sizeof(sender), 0, &reply, 1, 0, 0, 0, 0};
    CHECK(SC(211, rx, P(&request), 0) == 2);
    struct iovec data = {buffer, sizeof(buffer)};
    struct message response = {&source, sizeof(source), 0, &data, 1, 0, 0, 0, 0};
    CHECK(SC(212, tx, P(&response), 0) == 2 && buffer[0] == 'o' && buffer[1] == 'k');
    CHECK(source.family == 1 && response.name_length == 2 + sizeof("/tmp/linux-unix-dgram-recv"));
    CHECK(same((const unsigned char *)source.path, (const unsigned char *)receiver.path,
               response.name_length - 2));

    close_fd(rx);
    CHECK(SC(206, tx, P("x"), 1, 0, P(&receiver), sizeof(receiver)) == -111);
    close_fd(tx);
    CHECK(SC(35, -100, P(receiver.path), 0) == 0);
    CHECK(SC(35, -100, P(sender.path), 0) == 0);
}

static void abstract_connections(void) {
    static const struct unix_address name = {1, {0, 'a', 'r', 0, 'n', 'a'}};
    const int types[] = {STREAM, SEQPACKET};
    long listeners[2];
    for (unsigned index = 0; index < 2; ++index) {
        listeners[index] = SC(198, 1, types[index], 0);
        CHECK(listeners[index] >= 0);
        CHECK(SC(200, listeners[index], P(&name), sizeof(name)) == 0);
        CHECK(SC(201, listeners[index], 1) == 0);
    }
    for (unsigned index = 0; index < 2; ++index) {
        long client = SC(198, 1, types[index], 0);
        CHECK(client >= 0);
        CHECK(SC(203, client, P(&name), sizeof(name) - 1) == -111);
        CHECK(SC(203, client, P(&name), sizeof(name)) == 0);
        struct unix_address peer = {0};
        unsigned length = 5;
        CHECK(SC(205, client, P(&peer), P(&length)) == 0 && length == sizeof(name));
        CHECK(same((const unsigned char *)&peer, (const unsigned char *)&name, 5));
        long accepted = SC(202, listeners[index], 0, 0);
        CHECK(accepted >= 0);
        length = sizeof(peer);
        CHECK(SC(204, accepted, P(&peer), P(&length)) == 0 && length == sizeof(name));
        CHECK(same((const unsigned char *)&peer, (const unsigned char *)&name, length));
        CHECK(SC(64, client, P("x"), 1) == 1);
        char byte;
        CHECK(SC(63, accepted, P(&byte), 1) == 1 && byte == 'x');
        close_fd(client);
        close_fd(accepted);
    }

    long duplicate = SC(23, listeners[0]);
    CHECK(duplicate >= 0);
    close_fd(listeners[0]);
    int gate[2];
    make_pair(STREAM, 0, gate);
    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        close_fd(gate[0]);
        char byte;
        CHECK(SC(63, gate[1], P(&byte), 1) == 1 && byte == 'x');
        close_fd(duplicate);
        SC(94, 0);
        for (;;) {}
    }
    close_fd(gate[1]);
    close_fd(duplicate);
    long replacement = SC(198, 1, STREAM, 0);
    CHECK(replacement >= 0);
    CHECK(SC(200, replacement, P(&name), sizeof(name)) == -98);
    CHECK(SC(64, gate[0], P("x"), 1) == 1);
    close_fd(gate[0]);
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(200, replacement, P(&name), sizeof(name)) == 0);
    close_fd(replacement);
    close_fd(listeners[1]);
}

static void abstract_datagram(void) {
    struct unix_address destination = {1, {0, 'd', 0, 'r'}};
    struct unix_address source = {1, {0, 'd', 0, 's', 0}};
    const unsigned destination_length = 6, source_length = 7;
    long receiver = SC(198, 1, DATAGRAM | NONBLOCK, 0);
    long sender = SC(198, 1, DATAGRAM, 0);
    CHECK(receiver >= 0 && sender >= 0);
    CHECK(SC(200, receiver, P(&destination), destination_length) == 0);
    CHECK(SC(200, sender, P(&source), source_length) == 0);
    CHECK(SC(206, sender, P("x"), 1, 0, P(&destination), destination_length) == 1);
    struct unix_address reply = {0};
    unsigned length = sizeof(reply);
    char byte;
    CHECK(SC(207, receiver, P(&byte), 1, 0, P(&reply), P(&length)) == 1 && byte == 'x');
    CHECK(length == source_length);
    CHECK(same((const unsigned char *)&reply, (const unsigned char *)&source, length));
    struct iovec data = {"y", 1};
    struct message message = {&reply, length, 0, &data, 1, 0, 0, 0, 0};
    CHECK(SC(211, receiver, P(&message), 0) == 1);
    CHECK(SC(63, sender, P(&byte), 1) == 1 && byte == 'y');
    close_fd(receiver);
    close_fd(sender);
}

static void seqpacket_pair(void) {
    int pair[2];
    make_pair(SEQPACKET, NONBLOCK, pair);
    int type = 0;
    unsigned size = sizeof(type);
    CHECK(SC(209, pair[0], 1, 3, P(&type), P(&size)) == 0 && type == SEQPACKET);
    static const struct unix_address address = {1, "/tmp/linux-unix-seq-pair"};
    CHECK(SC(200, pair[0], P(&address), sizeof(address)) == 0);
    struct unix_address peer;
    size = sizeof(peer);
    CHECK(SC(205, pair[1], P(&peer), P(&size)) == 0 && peer.family == 1 && size > 2);
    CHECK(same((const unsigned char *)peer.path, (const unsigned char *)address.path, size - 2));
    CHECK(SC(35, -100, P(address.path), 0) == 0);
    CHECK(SC(64, pair[0], P("first"), 5) == 5);
    CHECK(SC(64, pair[0], P("second"), 6) == 6);
    CHECK((poll_now(pair[1], 1) & 1) != 0);

    char buffer[16];
    struct iovec iov = {buffer, 2};
    struct message message = {0, 0, 0, &iov, 1, 0, 0, 0, 0};
    CHECK(SC(212, pair[1], P(&message), PEEK | TRUNC) == 5);
    CHECK(message.flags == TRUNC && buffer[0] == 'f' && buffer[1] == 'i');
    CHECK(SC(63, pair[1], P(buffer), 1) == 1 && buffer[0] == 'f');
    CHECK(SC(63, pair[1], P(buffer), sizeof(buffer)) == 6 && buffer[0] == 's');
    CHECK(SC(63, pair[1], P(buffer), sizeof(buffer)) == -11);

    CHECK(SC(64, pair[0], P("z"), 1) == 1);
    CHECK(SC(210, pair[0], SHUT_WR) == 0);
    CHECK((poll_now(pair[1], 1 | POLLRDHUP) & (1 | POLLRDHUP)) == (1 | POLLRDHUP));
    CHECK(SC(63, pair[1], P(buffer), sizeof(buffer)) == 1 && buffer[0] == 'z');
    CHECK(SC(63, pair[1], P(buffer), sizeof(buffer)) == 0);

    CHECK(SC(64, pair[1], P("x"), 1) == 1);
    close_fd(pair[0]);
    CHECK((poll_now(pair[1], 8 | 16) & (8 | 16)) == (8 | 16));
    CHECK(SC(63, pair[1], P(buffer), sizeof(buffer)) == -104);
    CHECK(SC(63, pair[1], P(buffer), sizeof(buffer)) == 0);
    CHECK(SC(206, pair[1], P("y"), 1, NOSIGNAL, 0, 0) == -32);
    close_fd(pair[1]);
}

static void pathname_seqpacket(void) {
    static const struct unix_address address = {1, "/tmp/linux-unix-seqpacket"};
    long listener = SC(198, 1, SEQPACKET | NONBLOCK, 0);
    long wrong_type = SC(198, 1, STREAM, 0);
    long client = SC(198, 1, SEQPACKET, 0);
    CHECK(listener >= 0 && wrong_type >= 0 && client >= 0);
    CHECK(SC(200, listener, P(&address), sizeof(address)) == 0);
    CHECK(SC(201, listener, 1) == 0);
    CHECK(SC(203, wrong_type, P(&address), sizeof(address)) == -91);
    CHECK(poll_now(listener, 1) == 0);
    CHECK(SC(203, client, P(&address), sizeof(address)) == 0);
    CHECK((poll_now(listener, 1) & 1) != 0);
    long accepted = SC(242, listener, 0, 0, NONBLOCK | CLOEXEC);
    CHECK(accepted >= 0);
    CHECK(SC(25, accepted, 1) == 1);
    CHECK((SC(25, accepted, 3) & NONBLOCK) != 0);
    CHECK(SC(202, listener, 0, 0) == -11);
    close_fd(listener);
    close_fd(wrong_type);

    int type = 0;
    unsigned size = sizeof(type);
    CHECK(SC(209, accepted, 1, 3, P(&type), P(&size)) == 0 && type == SEQPACKET);
    CHECK(SC(64, client, P("ab"), 2) == 2);
    CHECK(SC(64, client, P("c"), 1) == 1);
    char buffer[8];
    CHECK(SC(63, accepted, P(buffer), sizeof(buffer)) == 2 && buffer[0] == 'a');
    CHECK(SC(63, accepted, P(buffer), sizeof(buffer)) == 1 && buffer[0] == 'c');
    close_fd(client);
    CHECK(SC(63, accepted, P(buffer), sizeof(buffer)) == 0);
    close_fd(accepted);
    CHECK(SC(35, -100, P(address.path), 0) == 0);
}

static void pathname_stream(const struct unix_address *original, const struct unix_address *renamed,
                            const struct unix_address *client_address) {
    long listener = SC(198, 1, STREAM | NONBLOCK, 0);
    long client = SC(198, 1, STREAM, 0);
    CHECK(listener >= 0 && client >= 0);
    CHECK(SC(203, client, P(original), sizeof(*original)) == -2);
    CHECK(SC(200, listener, P(original), sizeof(*original)) == 0);
    CHECK(SC(200, client, P(original), sizeof(*original)) == -98);
    CHECK(SC(203, client, P(original), sizeof(*original)) == -111);
    CHECK(SC(201, listener, 2) == 0);
    CHECK(SC(202, listener, 0, 0) == -11);

    CHECK(SC(38, -100, P(original->path), -100, P(renamed->path)) == 0);
    CHECK(SC(203, client, P(original), sizeof(*original)) == -2);
    CHECK(SC(200, client, P(client_address), sizeof(*client_address)) == 0);
    CHECK(SC(203, client, P(renamed), sizeof(*renamed)) == 0);
    CHECK((poll_now(listener, 1) & 1) != 0);
    unsigned short peer = 0;
    unsigned length = sizeof(peer);
    long accepted = SC(242, listener, P(&peer), P(&length), CLOEXEC);
    CHECK(accepted >= 0);
    CHECK(peer == 1 && length > 2 && SC(25, accepted, 1) == 1);
    CHECK((poll_now(listener, 1) & 1) == 0);
    CHECK(SC(35, -100, P(renamed->path), 0) == 0);
    CHECK(SC(64, client, P("x"), 1) == 1);
    char byte;
    struct unix_address source;
    length = sizeof(source);
    CHECK(SC(207, accepted, P(&byte), 1, 0, P(&source), P(&length)) == 1 && byte == 'x');
    CHECK(source.family == 1 && length > 2);
    CHECK(same((const unsigned char *)source.path, (const unsigned char *)client_address->path, length - 2));
    CHECK(SC(35, -100, P(client_address->path), 0) == 0);
    close_fd(listener);
    CHECK(SC(64, accepted, P("y"), 1) == 1);
    CHECK(SC(63, client, P(&byte), 1) == 1 && byte == 'y');
    close_fd(accepted);
    close_fd(client);

    listener = SC(198, 1, STREAM, 0);
    client = SC(198, 1, STREAM, 0);
    CHECK(listener >= 0 && client >= 0);
    CHECK(SC(200, listener, P(renamed), sizeof(*renamed)) == 0);
    CHECK(SC(201, listener, 1) == 0);
    close_fd(listener);
    CHECK(SC(203, client, P(renamed), sizeof(*renamed)) == -111);
    CHECK(SC(200, client, P(renamed), sizeof(*renamed)) == -98);
    CHECK(SC(35, -100, P(renamed->path), 0) == 0);
    close_fd(client);
}

static void pathname_accept_wait(void) {
    static const struct unix_address address = {1, "/tmp/linux-unix-wait"};
    long listener = SC(198, 1, STREAM, 0);
    CHECK(listener >= 0);
    CHECK(SC(200, listener, P(&address), sizeof(address)) == 0);
    CHECK(SC(201, listener, 0) == 0);

    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        close_fd(listener);
        pause_ns(50000000);
        long client = SC(198, 1, STREAM, 0);
        CHECK(client >= 0);
        CHECK(SC(203, client, P(&address), sizeof(address)) == 0);
        CHECK(SC(64, client, P("x"), 1) == 1);
        close_fd(client);
        SC(94, 0);
        for (;;) {}
    }

    long accepted = SC(202, listener, 0, 0);
    CHECK(accepted >= 0);
    char byte;
    CHECK(SC(63, accepted, P(&byte), 1) == 1 && byte == 'x');
    CHECK(SC(63, accepted, P(&byte), 1) == 0);
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child && status == 0);
    close_fd(listener);
    close_fd(accepted);
    CHECK(SC(35, -100, P(address.path), 0) == 0);
}

void socketpair_main(void) {
    stream_io();
    stream_send_batch();
    stream_peek();
    stream_eof();
    stream_shutdown();
    stream_nonblocking();
    stream_poll();
    stream_fork();
    stream_vectored();
    stream_timeout();
    datagram();
    datagram_vectored();
    pathname_datagram();
    abstract_connections();
    abstract_datagram();
    seqpacket_pair();
    pathname_seqpacket();
    errors();
    unbound_stream();
    static const struct unix_address tmp_original = {1, "/tmp/linux-unix-listener"};
    static const struct unix_address tmp_renamed = {1, "/tmp/linux-unix-renamed"};
    static const struct unix_address var_original = {1, "/var/linux-unix-listener"};
    static const struct unix_address var_renamed = {1, "/var/linux-unix-renamed"};
    static const struct unix_address tmp_client = {1, "/tmp/linux-unix-client"};
    static const struct unix_address var_client = {1, "/var/linux-unix-client"};
    pathname_stream(&tmp_original, &tmp_renamed, &tmp_client);
    pathname_stream(&var_original, &var_renamed, &var_client);
    pathname_accept_wait();
}
