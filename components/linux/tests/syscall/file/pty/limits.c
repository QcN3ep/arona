// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#include "../mount/fs.h"

static char pty_buffer[4096];

enum {
    TCGETS = 0x5401, TCSETS = 0x5402,
    TCGETA = 0x5405, TCSETA = 0x5406, TCSETAW = 0x5407, TCSETAF = 0x5408,
};

struct termio {
    unsigned short flags[4];
    unsigned char line;
    unsigned char cc[8];
};

static void legacy_settings(long master, long slave, unsigned char initial[36]) {
    unsigned char settings[36];
    unsigned char changed[36];
    CHECK(SC(29, slave, TCGETS, P(settings)) == 0);
    for (unsigned index = 0; index < 4; ++index) {
        settings[index * 4 + 2] = 0x20 + index;
        settings[index * 4 + 3] = 0x10 + index;
    }
    settings[25] = 71;
    settings[33] = 72;
    CHECK(SC(29, slave, TCSETS, P(settings)) == 0);

    struct termio legacy;
    CHECK(SC(29, master, TCGETA, P(&legacy)) == 0);
    for (unsigned index = 0; index < 4; ++index) {
        CHECK(legacy.flags[index] ==
              (unsigned)(settings[index * 4] | (settings[index * 4 + 1] << 8)));
    }
    CHECK(legacy.line == settings[16]);
    for (unsigned index = 0; index < sizeof(legacy.cc); ++index) {
        CHECK(legacy.cc[index] == settings[17 + index]);
    }

    legacy.flags[3] &= ~8; // Disable echo.
    legacy.cc[0] = 55;
    CHECK(SC(29, master, TCSETA, P(&legacy)) == 0);
    CHECK(SC(29, slave, TCGETS, P(changed)) == 0);
    settings[12] &= ~8;
    settings[17] = 55;
    for (unsigned index = 0; index < sizeof(settings); ++index) {
        CHECK(changed[index] == settings[index]);
    }

    CHECK(SC(64, master, P("input\n"), 6) == 6);
    CHECK(SC(29, master, TCGETA, 1) == -14);
    CHECK(SC(29, master, TCSETA, 1) == -14);
    CHECK(SC(29, master, TCSETAW, 1) == -14);
    CHECK(SC(29, master, TCSETAF, 1) == -14);
    CHECK(SC(29, slave, TCGETS, P(changed)) == 0);
    for (unsigned index = 0; index < sizeof(settings); ++index) {
        CHECK(changed[index] == settings[index]);
    }
    CHECK(SC(63, slave, P(pty_buffer), sizeof(pty_buffer)) == 6);
    CHECK(pty_buffer[0] == 'i' && pty_buffer[5] == '\n');
    CHECK(SC(29, slave, TCSETS, P(initial)) == 0);
}

void pty_limits(void) {
    long master = SC(56, -100, P("/dev/ptmx"), 0x802, 0);
    CHECK(master >= 0);
    int unlocked = 0;
    CHECK(SC(29, master, 0x40045431, P(&unlocked)) == 0);
    long slave = SC(29, master, 0x5441, 0x802);
    CHECK(slave >= 0);
    unsigned char settings[36];
    CHECK(SC(29, slave, TCGETS, P(settings)) == 0);
    legacy_settings(master, slave, settings);
    for (unsigned i = 0; i < 137; ++i) pty_buffer[i] = i == 47 || i == 95 ? '\n' : 'a' + i % 26;
    CHECK(SC(64, slave, P(pty_buffer), 137) == 137);
    char received[256];
    CHECK(SC(63, master, P(received), sizeof(received)) == 139);
    for (unsigned i = 0, j = 0; i < 137; ++i) {
        if (pty_buffer[i] == '\n') CHECK(received[j++] == '\r');
        CHECK(received[j++] == pty_buffer[i]);
    }
    struct { char *base; unsigned long length; } vectors[] = {
        {pty_buffer, 49}, {pty_buffer + 49, 88}
    };
    CHECK(SC(66, slave, P(vectors), 2) == 137);
    CHECK(SC(63, master, P(received), sizeof(received)) == 139);
    for (unsigned i = 0, j = 0; i < 137; ++i) {
        if (pty_buffer[i] == '\n') CHECK(received[j++] == '\r');
        CHECK(received[j++] == pty_buffer[i]);
    }
    settings[12] &= ~8; // Disable echo so input capacity is independent of output.
    CHECK(SC(29, slave, 0x5402, P(settings)) == 0);
    for (unsigned index = 0; index < sizeof(pty_buffer); ++index) pty_buffer[index] = 'x';
    long written = 0;
    while (written < 4096) {
        long count = SC(64, master, P(pty_buffer), 4096 - written);
        CHECK(count > 0);
        written += count;
    }
    char erase = 127, newline = '\n';
    CHECK(SC(64, master, P(&erase), 1) == 1);
    CHECK(SC(64, master, P(&newline), 1) == 1);
    CHECK(SC(63, slave, P(pty_buffer), 4096) == 4095);
    CHECK(pty_buffer[4094] == '\n');

    // Empty EOF records also consume input capacity.
    for (unsigned index = 0; index < sizeof(pty_buffer); ++index) pty_buffer[index] = 4;
    written = 0;
    while (written < 4096) {
        long count = SC(64, master, P(pty_buffer), 4096 - written);
        CHECK(count > 0);
        written += count;
    }
    CHECK(SC(64, master, P(pty_buffer), 1) == -11);
    CHECK(SC(63, slave, P(pty_buffer), 1) == 0);
    CHECK(SC(64, master, P(pty_buffer), 1) == 1);
    CHECK(SC(29, slave, 0x540b, 0) == 0);

    // A child drains slave output while its parent changes attributes.
    struct termio legacy;
    CHECK(SC(29, slave, TCGETA, P(&legacy)) == 0);
    CHECK(SC(64, master, P("input\n"), 6) == 6);
    CHECK(SC(64, slave, P("kept"), 4) == 4);
    long child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        const long delay[2] = {0, 10000000};
        CHECK(SC(101, P(delay), 0) == 0);
        CHECK(SC(63, master, P(pty_buffer), 4) == 4);
        CHECK(pty_buffer[0] == 'k' && pty_buffer[3] == 't');
        SC(94, 0);
        for (;;) {}
    }
    CHECK(SC(29, master, TCSETAW, P(&legacy)) == 0);
    CHECK(SC(63, master, P(pty_buffer), sizeof(pty_buffer)) == -11);
    CHECK(SC(63, slave, P(pty_buffer), sizeof(pty_buffer)) == 6);
    long status = 0;
    CHECK(SC(260, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(64, master, P("discard\n"), 8) == 8);
    CHECK(SC(64, slave, P("also"), 4) == 4);
    child = SC(220, 17, 0, 0, 0, 0);
    CHECK(child >= 0);
    if (child == 0) {
        const long delay[2] = {0, 10000000};
        CHECK(SC(101, P(delay), 0) == 0);
        CHECK(SC(63, master, P(pty_buffer), 4) == 4);
        CHECK(pty_buffer[0] == 'a' && pty_buffer[3] == 'o');
        SC(94, 0);
        for (;;) {}
    }
    CHECK(SC(29, master, TCSETAF, P(&legacy)) == 0);
    CHECK(SC(63, master, P(pty_buffer), sizeof(pty_buffer)) == -11);
    CHECK(SC(63, slave, P(pty_buffer), sizeof(pty_buffer)) == -11);
    CHECK(SC(260, child, P(&status), 0, 0) == child && status == 0);
    CHECK(SC(57, slave) == 0);
    CHECK(SC(57, master) == 0);
}
