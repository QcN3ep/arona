// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "../../file/misc/misc.h"

#define FUTEX_WAIT 0
#define FUTEX_WAKE 1
#define FUTEX_WAKE_OP 5
#define FUTEX_PRIVATE_FLAG 128

#define FUTEX_OP_SET 0
#define FUTEX_OP_ADD 1
#define FUTEX_OP_OR 2
#define FUTEX_OP_ANDN 3
#define FUTEX_OP_XOR 4
#define FUTEX_OP_OPARG_SHIFT 8

#define FUTEX_OP_CMP_EQ 0
#define FUTEX_OP_CMP_NE 1
#define FUTEX_OP_CMP_LT 2
#define FUTEX_OP_CMP_LE 3
#define FUTEX_OP_CMP_GT 4
#define FUTEX_OP_CMP_GE 5

#define FUTEX_OP(op, oparg, cmp, cmparg)                                      \
    ((long)((((unsigned)(op) & 0xfU) << 28) |                                 \
            (((unsigned)(cmp) & 0xfU) << 24) |                                \
            (((unsigned)(oparg) & 0xfffU) << 12) |                            \
            ((unsigned)(cmparg) & 0xfffU)))

struct shared_futexes {
    volatile unsigned int word1;
    volatile unsigned int word2;
    volatile int ready1;
    volatile int ready2;
};

static void sleep_ms(long milliseconds) {
    struct timespec duration = {milliseconds / 1000, (milliseconds % 1000) * 1000000L};
    CHECK(SC(SYS_NANOSLEEP, P(&duration), 0) == 0);
}

static void wait_until_ready(volatile int *flag) {
    while (!*flag) {
        SC(SYS_SCHED_YIELD);
    }
    sleep_ms(20);
}

static long spawn_waiter(volatile unsigned int *word, unsigned int expected, volatile int *ready) {
    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        *ready = 1;
        long result = SC(SYS_FUTEX, P(word), FUTEX_WAIT, expected, 0, 0, 0);
        if (result != 0) misc_fail(__LINE__);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    wait_until_ready(ready);
    return child;
}

static void test_operations_and_comparisons(void) {
    unsigned int dummy = 0;
    unsigned int word = 0x10;

    // SET with positive and negative 12-bit signed oparg.
    CHECK(SC(SYS_FUTEX, P(&dummy), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word),
             FUTEX_OP(FUTEX_OP_SET, 42, FUTEX_OP_CMP_EQ, 0x10)) == 0);
    CHECK(word == 42);
    CHECK(SC(SYS_FUTEX, P(&dummy), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word),
             FUTEX_OP(FUTEX_OP_SET, -5, FUTEX_OP_CMP_NE, 0)) == 0);
    CHECK(word == (unsigned int)-5);

    // ADD with negative 12-bit signed oparg (-5 + -3 == -8).
    CHECK(SC(SYS_FUTEX, P(&dummy), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word),
             FUTEX_OP(FUTEX_OP_ADD, -3, FUTEX_OP_CMP_LT, 0)) == 0);
    CHECK(word == (unsigned int)-8);

    // OR, ANDN, XOR, and shifted operand (1 << (35 & 31) == 8).
    word = 0x05;
    CHECK(SC(SYS_FUTEX, P(&dummy), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word),
             FUTEX_OP(FUTEX_OP_OR, 0x0a, FUTEX_OP_CMP_EQ, 5)) == 0);
    CHECK(word == 0x0f);
    CHECK(SC(SYS_FUTEX, P(&dummy), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word),
             FUTEX_OP(FUTEX_OP_ANDN, 0x06, FUTEX_OP_CMP_LE, 15)) == 0);
    CHECK(word == 0x09);
    CHECK(SC(SYS_FUTEX, P(&dummy), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word),
             FUTEX_OP(FUTEX_OP_XOR, 0x03, FUTEX_OP_CMP_GT, 0)) == 0);
    CHECK(word == 0x0a);
    CHECK(SC(SYS_FUTEX, P(&dummy), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word),
             FUTEX_OP(FUTEX_OP_OR | FUTEX_OP_OPARG_SHIFT, 4, FUTEX_OP_CMP_GE, 10)) == 0);
    CHECK(word == 0x1a);
    word = 0;
    CHECK(SC(SYS_FUTEX, P(&dummy), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word),
             FUTEX_OP(FUTEX_OP_SET | FUTEX_OP_OPARG_SHIFT, 35, FUTEX_OP_CMP_EQ, 0)) == 0);
    CHECK(word == 8);
}

static void test_wakeup_semantics(void) {
    long page = SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(page > 0);
    struct shared_futexes *state = (struct shared_futexes *)page;

    // False comparison updates word2 and wakes only word1's waiter.
    state->word1 = 0;
    state->word2 = (unsigned int)-2;
    state->ready1 = 0;
    state->ready2 = 0;
    long child1 = spawn_waiter(&state->word1, 0, &state->ready1);
    long child2 = spawn_waiter(&state->word2, (unsigned int)-2, &state->ready2);
    // Old value -2 is NOT > -1 in signed 32-bit comparison.
    CHECK(SC(SYS_FUTEX, P(&state->word1), FUTEX_WAKE_OP, 1, 1, P(&state->word2),
             FUTEX_OP(FUTEX_OP_ADD, 5, FUTEX_OP_CMP_GT, -1)) == 1);
    CHECK(state->word2 == 3);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child1, P(&status), 0, 0) == child1 && status == 0);
    sleep_ms(10);
    CHECK(SC(SYS_WAIT4, child2, P(&status), WNOHANG, 0) == 0);
    CHECK(SC(SYS_FUTEX, P(&state->word2), FUTEX_WAKE, 1, 0, 0, 0) == 1);
    CHECK(SC(SYS_WAIT4, child2, P(&status), 0, 0) == child2 && status == 0);

    // True signed comparison (-2 < 0) wakes both word1 and word2 waiters.
    state->word1 = 0;
    state->word2 = (unsigned int)-2;
    state->ready1 = 0;
    state->ready2 = 0;
    child1 = spawn_waiter(&state->word1, 0, &state->ready1);
    child2 = spawn_waiter(&state->word2, (unsigned int)-2, &state->ready2);
    CHECK(SC(SYS_FUTEX, P(&state->word1), FUTEX_WAKE_OP, 1, 1, P(&state->word2),
             FUTEX_OP(FUTEX_OP_SET | FUTEX_OP_OPARG_SHIFT, 2, FUTEX_OP_CMP_LT, 0)) == 2);
    CHECK(state->word2 == 4);
    CHECK(SC(SYS_WAIT4, child1, P(&status), 0, 0) == child1 && status == 0);
    CHECK(SC(SYS_WAIT4, child2, P(&status), 0, 0) == child2 && status == 0);

    // Same uaddr1 and uaddr2 wakes val + val2 waiters in sequence.
    state->word1 = 0;
    state->ready1 = 0;
    state->ready2 = 0;
    child1 = spawn_waiter(&state->word1, 0, &state->ready1);
    child2 = spawn_waiter(&state->word1, 0, &state->ready2);
    CHECK(SC(SYS_FUTEX, P(&state->word1), FUTEX_WAKE_OP, 1, 1, P(&state->word1),
             FUTEX_OP(FUTEX_OP_SET, 9, FUTEX_OP_CMP_EQ, 0)) == 2);
    CHECK(state->word1 == 9);
    CHECK(SC(SYS_WAIT4, child1, P(&status), 0, 0) == child1 && status == 0);
    CHECK(SC(SYS_WAIT4, child2, P(&status), 0, 0) == child2 && status == 0);

    CHECK(SC(SYS_MUNMAP, page, 4096) == 0);
}

static void test_errors(void) {
    unsigned int word1 = 10;
    unsigned int word2 = 20;

    // Invalid op and cmp codes return ENOSYS without modifying word2.
    CHECK_ERR(SC(SYS_FUTEX, P(&word1), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word2),
                 FUTEX_OP(5, 1, FUTEX_OP_CMP_EQ, 20)), ENOSYS);
    CHECK(word2 == 20);
    CHECK_ERR(SC(SYS_FUTEX, P(&word1), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, P(&word2),
                 FUTEX_OP(FUTEX_OP_SET, 99, 6, 20)), ENOSYS);
    CHECK(word2 == 20);

    // Negative wake counts and unaligned addresses return EINVAL.
    CHECK_ERR(SC(SYS_FUTEX, P(&word1), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, -1, 1, P(&word2),
                 FUTEX_OP(FUTEX_OP_SET, 1, FUTEX_OP_CMP_EQ, 20)), EINVAL);
    CHECK_ERR(SC(SYS_FUTEX, P(&word1), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, -1, P(&word2),
                 FUTEX_OP(FUTEX_OP_SET, 1, FUTEX_OP_CMP_EQ, 20)), EINVAL);
    CHECK(word2 == 20);
    CHECK_ERR(SC(SYS_FUTEX, P((char *)&word1 + 1), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1,
                 P(&word2), FUTEX_OP(FUTEX_OP_SET, 1, FUTEX_OP_CMP_EQ, 20)), EINVAL);
    CHECK_ERR(SC(SYS_FUTEX, P(&word1), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1,
                 P((char *)&word2 + 1), FUTEX_OP(FUTEX_OP_SET, 1, FUTEX_OP_CMP_EQ, 20)), EINVAL);

    // Unmapped or read-only uaddr2 fails with EFAULT without waking uaddr1 waiters.
    CHECK_ERR(SC(SYS_FUTEX, P(&word1), FUTEX_WAKE_OP | FUTEX_PRIVATE_FLAG, 1, 1, 0,
                 FUTEX_OP(FUTEX_OP_SET, 1, FUTEX_OP_CMP_EQ, 0)), EFAULT);

    long page = SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(page > 0);
    struct shared_futexes *state = (struct shared_futexes *)page;
    state->word1 = 0;
    state->ready1 = 0;
    long readonly_page = SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(readonly_page > 0);
    volatile unsigned int *ro_word = (volatile unsigned int *)readonly_page;
    *ro_word = 7;
    CHECK(SC(SYS_MPROTECT, readonly_page, 4096, PROT_READ) == 0);

    long child = spawn_waiter(&state->word1, 0, &state->ready1);
    CHECK_ERR(SC(SYS_FUTEX, P(&state->word1), FUTEX_WAKE_OP, 1, 1, readonly_page,
                 FUTEX_OP(FUTEX_OP_SET, 99, FUTEX_OP_CMP_EQ, 7)), EFAULT);
    CHECK(*ro_word == 7);
    int status = -1;
    sleep_ms(10);
    CHECK(SC(SYS_WAIT4, child, P(&status), WNOHANG, 0) == 0);
    CHECK(SC(SYS_FUTEX, P(&state->word1), FUTEX_WAKE, 1, 0, 0, 0) == 1);
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);

    CHECK(SC(SYS_MUNMAP, readonly_page, 4096) == 0);
    CHECK(SC(SYS_MUNMAP, page, 4096) == 0);
}

static void test_wait_vector(void) {
    struct wait_entry {
        unsigned long value, address;
        unsigned flags, reserved;
    };
    long page = SC(SYS_MMAP, 0, 4096, PROT_READ_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    CHECK(page > 0);
    struct shared_futexes *state = (struct shared_futexes *)page;
    struct wait_entry entries[] = {
        {0, P(&state->word1), 2, 0},
        {1, P(&state->word2), 2, 0},
    };
    CHECK_ERR(SC(SYS_FUTEX_WAITV, P(entries), 2, 0, 0, 1), EAGAIN);
    entries[1].value = 1UL << 32;
    CHECK_ERR(SC(SYS_FUTEX_WAITV, P(entries), 2, 0, 0, 1), EINVAL);
    entries[1].value = 0;
    entries[1].address = 0;
    CHECK_ERR(SC(SYS_FUTEX_WAITV, P(entries), 2, 0, 0, 1), EFAULT);
    CHECK(SC(SYS_FUTEX, P(&state->word1), FUTEX_WAKE, 1) == 0);
    entries[1].address = P(&state->word2);
    struct timespec end = {0, 0};
    CHECK_ERR(SC(SYS_FUTEX_WAITV, P(entries), 2, 0, P(&end), 1), 110);
    CHECK(SC(SYS_FUTEX, P(&state->word2), FUTEX_WAKE, 1) == 0);

    long child = SC(SYS_CLONE, SIGCHLD, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(SYS_CLOCK_GETTIME, 1, P(&end)) == 0);
        end.seconds += 5;
        state->ready1 = 1;
        CHECK(SC(SYS_FUTEX_WAITV, P(entries), 2, 0, P(&end), 1) == 1);
        SC(SYS_EXIT_GROUP, 0);
        for (;;) {}
    }
    wait_until_ready(&state->ready1);
    // Requeue the second entry, then wake both keys in one operation.
    CHECK(SC(SYS_FUTEX, P(&state->word2), 3, 0, 1, P(&state->ready2)) == 1);
    CHECK(SC(SYS_FUTEX, P(&state->ready2), FUTEX_WAKE_OP, 1, 1, P(&state->word1),
             FUTEX_OP(FUTEX_OP_SET, 0, FUTEX_OP_CMP_EQ, 0)) == 1);
    int status = -1;
    CHECK(SC(SYS_WAIT4, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(SYS_MUNMAP, page, 4096) == 0);
}

int futex_wake_op_main(void) {
    test_operations_and_comparisons();
    test_wakeup_semantics();
    test_errors();
    test_wait_vector();
    return 42;
}
