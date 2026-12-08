// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

extern long timer_syscall(long number, const long *arguments);

#define SC(number, ...) timer_syscall(number, (long[6]){__VA_ARGS__})
#define P(value) ((long)(value))
#define CHECK(condition) do { if (!(condition)) fail(__LINE__); } while (0)

enum {
    SYS_UNAME = 160,
    SYS_SETHOSTNAME = 161,
    SYS_SETDOMAINNAME = 162,
    UTS_FIELD_SIZE = 65,
};

struct utsname {
    char sysname[UTS_FIELD_SIZE];
    char nodename[UTS_FIELD_SIZE];
    char release[UTS_FIELD_SIZE];
    char version[UTS_FIELD_SIZE];
    char machine[UTS_FIELD_SIZE];
    char domainname[UTS_FIELD_SIZE];
};

static void fail(unsigned line) {
    char text[] = "UTS assertion line 0000\n";
    for (int index = 22; index >= 19; --index) {
        text[index] = (char)('0' + line % 10);
        line /= 10;
    }
    SC(64, 1, P(text), sizeof(text) - 1);
    SC(94, 101);
    for (;;) {}
}

static int matches(const char field[UTS_FIELD_SIZE], const char *expected, unsigned length) {
    for (unsigned index = 0; index < UTS_FIELD_SIZE; ++index) {
        if (field[index] != (index < length ? expected[index] : '\0')) {
            return 0;
        }
    }
    return 1;
}

void uts_selftest(void) {
    struct utsname initial, current;
    CHECK(SC(SYS_UNAME, P(&initial)) == 0);
    CHECK(matches(initial.nodename, "arona", 5));
    CHECK(matches(initial.domainname, "(none)", 6));

    char full_domain[UTS_FIELD_SIZE - 1];
    for (unsigned index = 0; index < sizeof(full_domain); ++index) {
        full_domain[index] = (char)('a' + index % 26);
    }

    for (int syscall = SYS_SETHOSTNAME; syscall <= SYS_SETDOMAINNAME; ++syscall) {
        CHECK(SC(syscall, 1, 1) == -14);
        CHECK(SC(syscall, 1, -1) == -22);
        CHECK(SC(syscall, 1, UTS_FIELD_SIZE) == -22);
    }
    CHECK(SC(SYS_UNAME, P(&current)) == 0);
    CHECK(matches(current.nodename, initial.nodename, UTS_FIELD_SIZE));
    CHECK(matches(current.domainname, initial.domainname, UTS_FIELD_SIZE));

    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(SC(SYS_SETHOSTNAME, P("guest-child"), 11) == 0);
        CHECK(SC(SYS_SETDOMAINNAME, P(full_domain), sizeof(full_domain)) == 0);
        CHECK(SC(146, 1000) == 0);
        CHECK(SC(SYS_SETHOSTNAME, P("denied"), 6) == -1);
        CHECK(SC(SYS_SETDOMAINNAME, 1, -1) == -1);
        SC(94, 0);
        for (;;) {}
    }
    int status = -1;
    CHECK(SC(260, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(SYS_UNAME, P(&current)) == 0);
    CHECK(matches(current.nodename, "guest-child", 11));
    CHECK(matches(current.domainname, full_domain, sizeof(full_domain)));

    CHECK(SC(SYS_SETDOMAINNAME, 0, 0) == 0);
    CHECK(SC(SYS_UNAME, P(&current)) == 0);
    CHECK(matches(current.domainname, "", 0));

    CHECK(SC(SYS_SETHOSTNAME, P(initial.nodename), sizeof(initial.nodename) - 1) == 0);
    CHECK(SC(SYS_SETDOMAINNAME, P(initial.domainname), sizeof(initial.domainname) - 1) == 0);
    CHECK(SC(SYS_UNAME, P(&current)) == 0);
    CHECK(matches(current.nodename, initial.nodename, UTS_FIELD_SIZE));
    CHECK(matches(current.domainname, initial.domainname, UTS_FIELD_SIZE));
}
