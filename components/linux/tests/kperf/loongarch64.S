# SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

.section .text
.global _start
_start:
    ld.d $a0, $sp, 16
    bl perf_main
    li.d $a7, 94
    syscall 0

.global perf_syscall
perf_syscall:
    move $a7, $a0
    move $t0, $a1
    ld.d $a0, $t0, 0
    ld.d $a1, $t0, 8
    ld.d $a2, $t0, 16
    ld.d $a3, $t0, 24
    ld.d $a4, $t0, 32
    ld.d $a5, $t0, 40
    syscall 0
    jr $ra

.global perf_clone
perf_clone:
    move $a3, $a1
    move $a1, $a0
    li.d $a0, 0x210f00
    li.d $a2, 0
    li.d $a4, 0
    li.d $a7, 220
    syscall 0
    bnez $a0, 1f
    li.d $a7, 93
    syscall 0
1:
    jr $ra
