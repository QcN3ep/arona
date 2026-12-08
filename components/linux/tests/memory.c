// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

// Compiler-emitted memory operations for freestanding Linux guest fixtures.

void *memset(void *destination, int value, unsigned long length) {
    unsigned char *bytes = destination;
    for (unsigned long index = 0; index < length; ++index) {
        bytes[index] = (unsigned char)value;
    }
    return destination;
}

void *memcpy(void *destination, const void *source, unsigned long length) {
    unsigned char *output = destination;
    const unsigned char *input = source;
    for (unsigned long index = 0; index < length; ++index) {
        output[index] = input[index];
    }
    return destination;
}
