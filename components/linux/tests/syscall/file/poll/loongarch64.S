# SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

.section .text
.macro invoke number
    li.d $a7, \number
    syscall 0
.endm
.macro expect value
    li.d $s8, \@
    li.d $t0, \value
    bne $a0, $t0, poll_failure
.endm

.macro event_io number, length=8
    move $a0, $s0
    addi.d $a1, $sp, 96
    li.d $a2, \length
    invoke \number
.endm
.macro event_poll events
    st.w $s0, $sp, 16
    li.d $t0, 5
    st.h $t0, $sp, 20
    st.d $zero, $sp, 64
    st.d $zero, $sp, 72
    addi.d $a0, $sp, 16
    li.d $a1, 1
    addi.d $a2, $sp, 64
    li.d $a3, 0
    li.d $a4, 8
    invoke 73
    expect 1
    ld.hu $t0, $sp, 22
    li.d $t1, \events
    bne $t0, $t1, poll_failure
.endm
.macro event_fork target
    li.d $a0, 17
    li.d $a1, 0
    li.d $a2, 0
    li.d $a3, 0
    li.d $a4, 0
    invoke 220
    bltz $a0, poll_failure
    beqz $a0, \target
    move $s1, $a0
.endm
.macro event_reap
    move $a0, $s1
    addi.d $a1, $sp, 80
    li.d $a2, 0
    li.d $a3, 0
    invoke 260
    bne $a0, $s1, poll_failure
    ld.w $t0, $sp, 80
    li.d $t1, 0x2a00
    bne $t0, $t1, poll_failure
.endm
.macro event_delay
    st.d $zero, $sp, 64
    li.d $t0, 2000000
    st.d $t0, $sp, 72
    addi.d $a0, $sp, 64
    li.d $a1, 0
    invoke 101
    expect 0
.endm
.global files_poll
files_poll:
    addi.d $sp, $sp, -512
    move $a0, $sp
    li.d $a1, 0
    invoke 59
    expect 0
    ld.w $s0, $sp, 0
    ld.w $s1, $sp, 4
    st.w $s0, $sp, 16
    li.d $t0, 1
    st.h $t0, $sp, 20
    st.w $s1, $sp, 24
    li.d $t0, 4
    st.h $t0, $sp, 28
    st.d $zero, $sp, 64
    st.d $zero, $sp, 72
    addi.d $a0, $sp, 16
    li.d $a1, 2
    addi.d $a2, $sp, 64
    li.d $a3, 0
    li.d $a4, 8
    invoke 73
    expect 1
    ld.hu $t0, $sp, 22
    bnez $t0, poll_failure
    ld.hu $t0, $sp, 30
    li.d $t1, 4
    bne $t0, $t1, poll_failure
    move $a0, $s1
    la.pcrel $a1, poll_payload
    li.d $a2, 1
    invoke 64
    expect 1
    addi.d $a0, $sp, 16
    li.d $a1, 2
    addi.d $a2, $sp, 64
    li.d $a3, 0
    li.d $a4, 8
    invoke 73
    expect 2
    ld.hu $t0, $sp, 22
    li.d $t1, 1
    bne $t0, $t1, poll_failure
    li.d $t0, 1
    sll.d $t0, $t0, $s0
    st.d $t0, $sp, 80
    li.d $t0, 1
    sll.d $t0, $t0, $s1
    st.d $t0, $sp, 88
    addi.d $a0, $s1, 1
    addi.d $a1, $sp, 80
    addi.d $a2, $sp, 88
    li.d $a3, 0
    addi.d $a4, $sp, 64
    li.d $a5, 0
    invoke 72
    expect 2
    # Fixed 1024-descriptor bitmaps and ordered writes across a protection boundary.
    li.d $a0, 0
    li.d $a1, 8192
    li.d $a2, 3
    li.d $a3, 0x22
    li.d $a4, -1
    li.d $a5, 0
    invoke 222
    bltz $a0, poll_failure
    move $s2, $a0
    li.d $t0, 1
    sll.d $t0, $t0, $s0
    st.d $t0, $s2, 0
    li.d $t0, 1
    sll.d $t0, $t0, $s1
    st.d $t0, $s2, 128
    li.d $a0, 1024
    move $a1, $s2
    addi.d $a2, $s2, 128
    li.d $a3, 0
    addi.d $a4, $sp, 64
    li.d $a5, 0
    invoke 72
    expect 2
    li.d $t0, 4096
    add.d $s3, $s2, $t0
    li.d $t0, 1
    sll.d $t0, $t0, $s0
    li.d $t1, 1
    sll.d $t1, $t1, $s1
    or $t0, $t0, $t1
    st.d $t0, $s3, -8
    st.d $t1, $s3, 0
    move $a0, $s3
    li.d $a1, 4096
    li.d $a2, 1
    invoke 226
    expect 0
    addi.d $a0, $s1, 1
    addi.d $a1, $s3, -8
    move $a2, $s3
    li.d $a3, 0
    addi.d $a4, $sp, 64
    li.d $a5, 0
    invoke 72
    expect -14
    ld.d $t0, $s3, -8
    li.d $t1, 1
    sll.d $t1, $t1, $s0
    bne $t0, $t1, poll_failure
    move $a0, $s2
    li.d $a1, 8192
    invoke 215
    expect 0
    move $a0, $s0
    addi.d $a1, $sp, 100
    li.d $a2, 1
    invoke 63
    expect 1
    move $a0, $s1
    invoke 57
    expect 0
    addi.d $a0, $sp, 16
    li.d $a1, 1
    li.d $a2, 0
    li.d $a3, 0
    li.d $a4, 8
    invoke 73
    expect 1
    ld.hu $t0, $sp, 22
    li.d $t1, 16
    bne $t0, $t1, poll_failure
    li.d $t0, 999
    st.w $t0, $sp, 16
    addi.d $a0, $sp, 16
    li.d $a1, 1
    addi.d $a2, $sp, 64
    li.d $a3, 0
    li.d $a4, 8
    invoke 73
    expect 1
    ld.hu $t0, $sp, 22
    li.d $t1, 32
    bne $t0, $t1, poll_failure
    li.d $a0, 0
    li.d $a1, 0
    addi.d $a2, $sp, 64
    li.d $a3, 0
    li.d $a4, 8
    li.d $t0, 2000000
    st.d $t0, $sp, 72
    invoke 73
    expect 0
    ld.d $t0, $sp, 64
    ld.d $t1, $sp, 72
    or $t0, $t0, $t1
    bnez $t0, poll_failure
    move $a0, $s0
    invoke 57
    expect 0
    li.d $a0, 2
    li.d $a1, 0x80801
    invoke 19
    bltz $a0, poll_failure
    move $s0, $a0
    li.d $a1, 1
    invoke 25
    expect 1
    move $a0, $s0
    li.d $a1, 3
    invoke 25
    expect 0x802
    event_io 63, 16
    expect 8
    ld.d $t0, $sp, 96
    li.d $t1, 1
    bne $t0, $t1, poll_failure
    move $a0, $s0
    li.d $a1, 0
    li.d $a2, 8
    invoke 63
    expect -14
    event_io 63
    expect 8
    ld.d $t0, $sp, 96
    li.d $t1, 1
    bne $t0, $t1, poll_failure
    event_io 63
    expect -11
    move $a0, $s0
    invoke 57
    expect 0
    li.d $a0, 0
    li.d $a1, 0x800
    invoke 19
    bltz $a0, poll_failure
    move $s0, $a0
    li.d $t0, -1
    st.d $t0, $sp, 96
    event_io 64
    expect -22
    event_io 64, 7
    expect -22
    li.d $t0, -2
    st.d $t0, $sp, 96
    event_io 64, 16
    expect 8
    event_poll 1
    li.d $t0, 1
    st.d $t0, $sp, 96
    event_io 64
    expect -11
    move $a0, $s0
    li.d $a1, 99
    li.d $a2, 0
    invoke 62
    expect 0
    event_io 63
    expect 8
    ld.d $t0, $sp, 96
    li.d $t1, -2
    bne $t0, $t1, poll_failure
    event_poll 4
    li.d $t0, 7
    st.d $t0, $sp, 96
    event_io 64
    expect 8
    move $a0, $s0
    invoke 23
    bltz $a0, poll_failure
    move $s1, $a0
    event_io 63
    expect 8
    move $a0, $s1
    addi.d $a1, $sp, 96
    li.d $a2, 8
    invoke 63
    expect -11
    move $a0, $s1
    invoke 57
    expect 0
    move $a0, $s0
    li.d $a1, 4
    li.d $a2, 0
    invoke 25
    expect 0
    li.d $t0, -2
    st.d $t0, $sp, 96
    event_io 64
    expect 8
    event_fork event_write_child
    event_delay
    event_io 63
    expect 8
    ld.d $t0, $sp, 96
    li.d $t1, -2
    bne $t0, $t1, poll_failure
    event_reap
    event_io 63
    expect 8
    ld.d $t0, $sp, 96
    li.d $t1, 1
    bne $t0, $t1, poll_failure
    event_fork event_read_child
    event_delay
    li.d $t0, 7
    st.d $t0, $sp, 96
    event_io 64
    expect 8
    event_reap
    move $a0, $s0
    invoke 57
    expect 0
    li.d $a0, 42
    invoke 94
event_write_child:
    li.d $t0, 1
    st.d $t0, $sp, 96
    event_io 64
    expect 8
    li.d $a0, 42
    invoke 94
event_read_child:
    li.d $t0, 1
    sll.d $t0, $t0, $s0
    st.d $t0, $sp, 320
    addi.d $a0, $s0, 1
    addi.d $a1, $sp, 320
    li.d $a2, 0
    li.d $a3, 0
    li.d $a4, 0
    li.d $a5, 0
    invoke 72
    expect 1
    event_io 63
    expect 8
    ld.d $t0, $sp, 96
    li.d $t1, 7
    bne $t0, $t1, poll_failure
    li.d $a0, 1
    li.d $a1, 0x80800
    invoke 85
    bltz $a0, poll_failure
    move $s0, $a0
    event_io 63, 16
    expect -11
    st.d $zero, $sp, 192
    st.d $zero, $sp, 200
    st.d $zero, $sp, 208
    li.d $t0, 10000000
    st.d $t0, $sp, 216
    move $a0, $s0
    li.d $a1, 0
    addi.d $a2, $sp, 192
    li.d $a3, 0
    invoke 86
    expect 0
    st.w $s0, $sp, 16
    li.d $t0, 1
    st.h $t0, $sp, 20
    addi.d $a0, $sp, 16
    li.d $a1, 1
    li.d $a2, 0
    li.d $a3, 0
    li.d $a4, 8
    invoke 73
    expect 1
    move $a0, $s0
    li.d $a1, 0
    li.d $a2, 8
    invoke 63
    expect -14
    event_io 63, 16
    expect 8
    ld.d $t0, $sp, 96
    li.d $t1, 1
    bne $t0, $t1, poll_failure
    event_io 63
    expect -11
    li.d $t0, 1000000000
    st.d $t0, $sp, 216
    move $a0, $s0
    li.d $a1, 0
    addi.d $a2, $sp, 192
    li.d $a3, 0
    invoke 86
    expect -22
    li.d $t0, 2000000
    st.d $t0, $sp, 200
    st.d $t0, $sp, 216
    move $a0, $s0
    li.d $a1, 0
    addi.d $a2, $sp, 192
    li.d $a3, 0
    invoke 86
    expect 0
    event_delay
    event_delay
    event_io 63
    expect 8
    ld.d $t0, $sp, 96
    beq $t0, $zero, poll_failure
    move $a0, $s0
    addi.d $a1, $sp, 224
    invoke 87
    expect 0
    ld.d $t0, $sp, 232
    li.d $t1, 2000000
    bne $t0, $t1, poll_failure
    ld.d $t0, $sp, 248
    beq $t0, $zero, poll_failure
    bltu $t1, $t0, poll_failure
    st.d $zero, $sp, 192
    st.d $zero, $sp, 200
    st.d $zero, $sp, 208
    st.d $zero, $sp, 216
    move $a0, $s0
    li.d $a1, 0
    addi.d $a2, $sp, 192
    li.d $a3, 0
    invoke 86
    expect 0
    move $a0, $s0
    invoke 57
    expect 0
    li.d $a0, 1
    li.d $a1, 0
    invoke 85
    bltz $a0, poll_failure
    move $s0, $a0
    li.d $t0, 1
    st.d $t0, $sp, 208
    move $a0, $s0
    li.d $a1, 0
    addi.d $a2, $sp, 192
    li.d $a3, 0
    invoke 86
    expect 0
    event_fork timer_rearm
    event_io 63
    expect 8
    event_reap
    move $a0, $s0
    invoke 57
    expect 0
    li.d $t0, 0xa00
    st.d $t0, $sp, 192
    li.d $a0, 0
    addi.d $a1, $sp, 192
    li.d $a2, 0
    li.d $a3, 8
    invoke 135
    expect 0
    li.d $a0, -1
    addi.d $a1, $sp, 192
    li.d $a2, 8
    li.d $a3, 0x80800
    invoke 74
    bltz $a0, poll_failure
    move $s0, $a0
    move $a0, $s0
    addi.d $a1, $sp, 256
    li.d $a2, 128
    invoke 63
    expect -11
    invoke 172
    move $s2, $a0
    invoke 178
    move $s3, $a0
    li.d $a0, 123
    invoke 146
    expect 0
    move $a0, $s3
    li.d $a1, 10
    invoke 130
    expect 0
    move $a0, $s2
    li.d $a1, 12
    invoke 129
    expect 0
    st.w $s0, $sp, 16
    li.d $t0, 1
    st.h $t0, $sp, 20
    st.d $zero, $sp, 64
    st.d $zero, $sp, 72
    addi.d $a0, $sp, 16
    li.d $a1, 1
    addi.d $a2, $sp, 64
    li.d $a3, 0
    li.d $a4, 8
    invoke 73
    expect 1
    move $a0, $s0
    li.d $a1, 0
    li.d $a2, 128
    invoke 63
    expect -14
    move $a0, $s0
    addi.d $a1, $sp, 256
    li.d $a2, 256
    invoke 63
    expect 256
    ld.w $t0, $sp, 256
    li.d $t1, 10
    bne $t0, $t1, poll_failure
    ld.w $t0, $sp, 264
    li.d $t1, -6
    bne $t0, $t1, poll_failure
    ld.w $t0, $sp, 268
    bne $t0, $s2, poll_failure
    ld.w $t0, $sp, 272
    li.d $t1, 123
    bne $t0, $t1, poll_failure
    ld.w $t0, $sp, 384
    li.d $t1, 12
    bne $t0, $t1, poll_failure
    move $a0, $s0
    addi.d $a1, $sp, 256
    li.d $a2, 128
    invoke 63
    expect -11
    move $a0, $s0
    invoke 57
    expect 0
    li.d $a0, 42
    invoke 94
poll_failure:
    addi.d $a0, $s8, 100
    invoke 94
    b poll_failure
timer_rearm:
    event_delay
    st.d $zero, $sp, 208
    move $a0, $s0
    li.d $a1, 0
    addi.d $a2, $sp, 192
    li.d $a3, 0
    invoke 86
    expect 0
    event_delay
    li.d $t0, 2000000
    st.d $t0, $sp, 216
    move $a0, $s0
    li.d $a1, 0
    addi.d $a2, $sp, 192
    li.d $a3, 0
    invoke 86
    expect 0
    li.d $a0, 42
    invoke 94
.section .rodata
poll_payload: .ascii "x"
.section .note.GNU-stack,"",@progbits
