# SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

.section .text
.option norelax
.macro invoke number
    li a7, \number
    ecall
.endm
.macro expect value
    li s11, \@
    li t0, \value
    bne a0, t0, poll_failure
.endm

.macro event_io number, length=8
    mv a0, s0
    addi a1, sp, 96
    li a2, \length
    invoke \number
.endm
.macro event_poll events
    sw s0, 16(sp)
    li t0, 5
    sh t0, 20(sp)
    sd zero, 64(sp)
    sd zero, 72(sp)
    addi a0, sp, 16
    li a1, 1
    addi a2, sp, 64
    li a3, 0
    li a4, 8
    invoke 73
    expect 1
    lhu t0, 22(sp)
    li t1, \events
    bne t0, t1, poll_failure
.endm
.macro event_fork target
    li a0, 17
    li a1, 0
    li a2, 0
    li a3, 0
    li a4, 0
    invoke 220
    bltz a0, poll_failure
    beqz a0, \target
    mv s1, a0
.endm
.macro event_reap
    mv a0, s1
    addi a1, sp, 80
    li a2, 0
    li a3, 0
    invoke 260
    bne a0, s1, poll_failure
    lw t0, 80(sp)
    li t1, 0x2a00
    bne t0, t1, poll_failure
.endm
.macro event_delay
    sd zero, 64(sp)
    li t0, 2000000
    sd t0, 72(sp)
    addi a0, sp, 64
    li a1, 0
    invoke 101
    expect 0
.endm
.global files_poll
files_poll:
    addi sp, sp, -512
    mv a0, sp
    li a1, 0
    invoke 59
    expect 0
    lw s0, 0(sp)
    lw s1, 4(sp)
    sw s0, 16(sp)
    li t0, 1
    sh t0, 20(sp)
    sw s1, 24(sp)
    li t0, 4
    sh t0, 28(sp)
    sd zero, 64(sp)
    sd zero, 72(sp)
    addi a0, sp, 16
    li a1, 2
    addi a2, sp, 64
    li a3, 0
    li a4, 8
    invoke 73
    expect 1
    lhu t0, 22(sp)
    bnez t0, poll_failure
    lhu t0, 30(sp)
    li t1, 4
    bne t0, t1, poll_failure
    mv a0, s1
    la a1, poll_payload
    li a2, 1
    invoke 64
    expect 1
    addi a0, sp, 16
    li a1, 2
    addi a2, sp, 64
    li a3, 0
    li a4, 8
    invoke 73
    expect 2
    lhu t0, 22(sp)
    li t1, 1
    bne t0, t1, poll_failure
    li t0, 1
    sll t0, t0, s0
    sd t0, 80(sp)
    li t0, 1
    sll t0, t0, s1
    sd t0, 88(sp)
    addi a0, s1, 1
    addi a1, sp, 80
    addi a2, sp, 88
    li a3, 0
    addi a4, sp, 64
    li a5, 0
    invoke 72
    expect 2
    # Fixed 1024-descriptor bitmaps and ordered writes across a protection boundary.
    li a0, 0
    li a1, 8192
    li a2, 3
    li a3, 0x22
    li a4, -1
    li a5, 0
    invoke 222
    bltz a0, poll_failure
    mv s2, a0
    li t0, 1
    sll t0, t0, s0
    sd t0, 0(s2)
    li t0, 1
    sll t0, t0, s1
    sd t0, 128(s2)
    li a0, 1024
    mv a1, s2
    addi a2, s2, 128
    li a3, 0
    addi a4, sp, 64
    li a5, 0
    invoke 72
    expect 2
    li t0, 4096
    add s3, s2, t0
    li t0, 1
    sll t0, t0, s0
    li t1, 1
    sll t1, t1, s1
    or t0, t0, t1
    sd t0, -8(s3)
    sd t1, 0(s3)
    mv a0, s3
    li a1, 4096
    li a2, 1
    invoke 226
    expect 0
    addi a0, s1, 1
    addi a1, s3, -8
    mv a2, s3
    li a3, 0
    addi a4, sp, 64
    li a5, 0
    invoke 72
    expect -14
    ld t0, -8(s3)
    li t1, 1
    sll t1, t1, s0
    bne t0, t1, poll_failure
    mv a0, s2
    li a1, 8192
    invoke 215
    expect 0
    mv a0, s0
    addi a1, sp, 100
    li a2, 1
    invoke 63
    expect 1
    mv a0, s1
    invoke 57
    expect 0
    addi a0, sp, 16
    li a1, 1
    li a2, 0
    li a3, 0
    li a4, 8
    invoke 73
    expect 1
    lhu t0, 22(sp)
    li t1, 16
    bne t0, t1, poll_failure
    li t0, 999
    sw t0, 16(sp)
    addi a0, sp, 16
    li a1, 1
    addi a2, sp, 64
    li a3, 0
    li a4, 8
    invoke 73
    expect 1
    lhu t0, 22(sp)
    li t1, 32
    bne t0, t1, poll_failure
    li a0, 0
    li a1, 0
    addi a2, sp, 64
    li a3, 0
    li a4, 8
    li t0, 2000000
    sd t0, 72(sp)
    invoke 73
    expect 0
    ld t0, 64(sp)
    ld t1, 72(sp)
    or t0, t0, t1
    bnez t0, poll_failure
    mv a0, s0
    invoke 57
    expect 0
    li a0, 2
    li a1, 0x80801
    invoke 19
    bltz a0, poll_failure
    mv s0, a0
    li a1, 1
    invoke 25
    expect 1
    mv a0, s0
    li a1, 3
    invoke 25
    expect 0x802
    event_io 63, 16
    expect 8
    ld t0, 96(sp)
    li t1, 1
    bne t0, t1, poll_failure
    mv a0, s0
    li a1, 0
    li a2, 8
    invoke 63
    expect -14
    event_io 63
    expect 8
    ld t0, 96(sp)
    li t1, 1
    bne t0, t1, poll_failure
    event_io 63
    expect -11
    mv a0, s0
    invoke 57
    expect 0
    li a0, 0
    li a1, 0x800
    invoke 19
    bltz a0, poll_failure
    mv s0, a0
    li t0, -1
    sd t0, 96(sp)
    event_io 64
    expect -22
    event_io 64, 7
    expect -22
    li t0, -2
    sd t0, 96(sp)
    event_io 64, 16
    expect 8
    event_poll 1
    li t0, 1
    sd t0, 96(sp)
    event_io 64
    expect -11
    mv a0, s0
    li a1, 99
    li a2, 0
    invoke 62
    expect 0
    event_io 63
    expect 8
    ld t0, 96(sp)
    li t1, -2
    bne t0, t1, poll_failure
    event_poll 4
    li t0, 7
    sd t0, 96(sp)
    event_io 64
    expect 8
    mv a0, s0
    invoke 23
    bltz a0, poll_failure
    mv s1, a0
    event_io 63
    expect 8
    mv a0, s1
    addi a1, sp, 96
    li a2, 8
    invoke 63
    expect -11
    mv a0, s1
    invoke 57
    expect 0
    mv a0, s0
    li a1, 4
    li a2, 0
    invoke 25
    expect 0
    li t0, -2
    sd t0, 96(sp)
    event_io 64
    expect 8
    event_fork event_write_child
    event_delay
    event_io 63
    expect 8
    ld t0, 96(sp)
    li t1, -2
    bne t0, t1, poll_failure
    event_reap
    event_io 63
    expect 8
    ld t0, 96(sp)
    li t1, 1
    bne t0, t1, poll_failure
    event_fork event_read_child
    event_delay
    li t0, 7
    sd t0, 96(sp)
    event_io 64
    expect 8
    event_reap
    mv a0, s0
    invoke 57
    expect 0
    li a0, 42
    invoke 94
event_write_child:
    li t0, 1
    sd t0, 96(sp)
    event_io 64
    expect 8
    li a0, 42
    invoke 94
event_read_child:
    li t0, 1
    sll t0, t0, s0
    sd t0, 320(sp)
    addi a0, s0, 1
    addi a1, sp, 320
    li a2, 0
    li a3, 0
    li a4, 0
    li a5, 0
    invoke 72
    expect 1
    event_io 63
    expect 8
    ld t0, 96(sp)
    li t1, 7
    bne t0, t1, poll_failure
    li a0, 1
    li a1, 0x80800
    invoke 85
    bltz a0, poll_failure
    mv s0, a0
    event_io 63, 16
    expect -11
    sd zero, 192(sp)
    sd zero, 200(sp)
    sd zero, 208(sp)
    li t0, 10000000
    sd t0, 216(sp)
    mv a0, s0
    li a1, 0
    addi a2, sp, 192
    li a3, 0
    invoke 86
    expect 0
    sw s0, 16(sp)
    li t0, 1
    sh t0, 20(sp)
    addi a0, sp, 16
    li a1, 1
    li a2, 0
    li a3, 0
    li a4, 8
    invoke 73
    expect 1
    mv a0, s0
    li a1, 0
    li a2, 8
    invoke 63
    expect -14
    event_io 63, 16
    expect 8
    ld t0, 96(sp)
    li t1, 1
    bne t0, t1, poll_failure
    event_io 63
    expect -11
    li t0, 1000000000
    sd t0, 216(sp)
    mv a0, s0
    li a1, 0
    addi a2, sp, 192
    li a3, 0
    invoke 86
    expect -22
    li t0, 2000000
    sd t0, 200(sp)
    sd t0, 216(sp)
    mv a0, s0
    li a1, 0
    addi a2, sp, 192
    li a3, 0
    invoke 86
    expect 0
    event_delay
    event_delay
    event_io 63
    expect 8
    ld t0, 96(sp)
    beqz t0, poll_failure
    mv a0, s0
    addi a1, sp, 224
    invoke 87
    expect 0
    ld t0, 232(sp)
    li t1, 2000000
    bne t0, t1, poll_failure
    ld t0, 248(sp)
    beqz t0, poll_failure
    bgtu t0, t1, poll_failure
    sd zero, 192(sp)
    sd zero, 200(sp)
    sd zero, 208(sp)
    sd zero, 216(sp)
    mv a0, s0
    li a1, 0
    addi a2, sp, 192
    li a3, 0
    invoke 86
    expect 0
    mv a0, s0
    invoke 57
    expect 0
    li a0, 1
    li a1, 0
    invoke 85
    bltz a0, poll_failure
    mv s0, a0
    li t0, 1
    sd t0, 208(sp)
    mv a0, s0
    li a1, 0
    addi a2, sp, 192
    li a3, 0
    invoke 86
    expect 0
    event_fork timer_rearm
    event_io 63
    expect 8
    event_reap
    mv a0, s0
    invoke 57
    expect 0
    li t0, 0xa00
    sd t0, 192(sp)
    li a0, 0
    addi a1, sp, 192
    li a2, 0
    li a3, 8
    invoke 135
    expect 0
    li a0, -1
    addi a1, sp, 192
    li a2, 8
    li a3, 0x80800
    invoke 74
    bltz a0, poll_failure
    mv s0, a0
    mv a0, s0
    addi a1, sp, 256
    li a2, 128
    invoke 63
    expect -11
    invoke 172
    mv s2, a0
    invoke 178
    mv s3, a0
    li a0, 123
    invoke 146
    expect 0
    mv a0, s3
    li a1, 10
    invoke 130
    expect 0
    mv a0, s2
    li a1, 12
    invoke 129
    expect 0
    sw s0, 16(sp)
    li t0, 1
    sh t0, 20(sp)
    sd zero, 64(sp)
    sd zero, 72(sp)
    addi a0, sp, 16
    li a1, 1
    addi a2, sp, 64
    li a3, 0
    li a4, 8
    invoke 73
    expect 1
    mv a0, s0
    li a1, 0
    li a2, 128
    invoke 63
    expect -14
    mv a0, s0
    addi a1, sp, 256
    li a2, 256
    invoke 63
    expect 256
    lw t0, 256(sp)
    li t1, 10
    bne t0, t1, poll_failure
    lw t0, 264(sp)
    li t1, -6
    bne t0, t1, poll_failure
    lw t0, 268(sp)
    bne t0, s2, poll_failure
    lw t0, 272(sp)
    li t1, 123
    bne t0, t1, poll_failure
    lw t0, 384(sp)
    li t1, 12
    bne t0, t1, poll_failure
    mv a0, s0
    addi a1, sp, 256
    li a2, 128
    invoke 63
    expect -11
    mv a0, s0
    invoke 57
    expect 0
    li a0, 42
    invoke 94
poll_failure:
    addi a0, s11, 100
    invoke 94
    j poll_failure
timer_rearm:
    event_delay
    sd zero, 208(sp)
    mv a0, s0
    li a1, 0
    addi a2, sp, 192
    li a3, 0
    invoke 86
    expect 0
    event_delay
    li t0, 2000000
    sd t0, 216(sp)
    mv a0, s0
    li a1, 0
    addi a2, sp, 192
    li a3, 0
    invoke 86
    expect 0
    li a0, 42
    invoke 94
.section .rodata
poll_payload: .ascii "x"
.section .note.GNU-stack,"",@progbits
