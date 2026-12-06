/* Trap entry (RP2350, RV32 machine mode).
 *
 * Mirror of trap32.S with machine-mode CSRs. The frame layout must match
 * TrapFrame in trap.rs - on RP2350 the sepc/sstatus/scause/stval fields
 * hold mepc/mstatus/mcause/mtval (same offsets, same order):
 *   regs[0..32]  at 0..127    (x0 unused, x2 = interrupted sp at 8)
 *   mepc         at 128
 *   mstatus      at 132
 *   mcause       at 136
 *   mtval        at 140
 *   meicontext   at 144 (Hazard3 external-interrupt context)
 * Total 160 bytes; the last 12 bytes are alignment padding.
 *
 * Hazard3 only restores the external-interrupt preemption stack on mret
 * while meicontext.mreteirq is set. Updating meinext (the claim step in
 * board::ipi_claim) rewrites meicontext, so the entry value must be saved
 * and restored around the handler, exactly as pico-sdk's crt0 does.
 */

.equ TF_SIZE,       160
.equ TF_MEPC,       128
.equ TF_MSTATUS,    132
.equ TF_MCAUSE,     136
.equ TF_MTVAL,      140
.equ TF_MEICONTEXT, 144

.section .text
.align 4
.global trap_entry
trap_entry:
    addi sp, sp, -TF_SIZE

    sw x1,   4(sp)
    sw x3,  12(sp)
    sw x4,  16(sp)
    sw x5,  20(sp)
    sw x6,  24(sp)
    sw x7,  28(sp)
    sw x8,  32(sp)
    sw x9,  36(sp)
    sw x10, 40(sp)
    sw x11, 44(sp)
    sw x12, 48(sp)
    sw x13, 52(sp)
    sw x14, 56(sp)
    sw x15, 60(sp)
    sw x16, 64(sp)
    sw x17, 68(sp)
    sw x18, 72(sp)
    sw x19, 76(sp)
    sw x20, 80(sp)
    sw x21, 84(sp)
    sw x22, 88(sp)
    sw x23, 92(sp)
    sw x24, 96(sp)
    sw x25, 100(sp)
    sw x26, 104(sp)
    sw x27, 108(sp)
    sw x28, 112(sp)
    sw x29, 116(sp)
    sw x30, 120(sp)
    sw x31, 124(sp)

    addi t0, sp, TF_SIZE
    sw t0, 8(sp)                /* interrupted sp */

    csrr t0, mepc
    sw t0, TF_MEPC(sp)
    csrr t0, mstatus
    sw t0, TF_MSTATUS(sp)
    csrr t0, mcause
    sw t0, TF_MCAUSE(sp)
    csrr t0, mtval
    sw t0, TF_MTVAL(sp)
    csrr t0, 0xbe5              /* meicontext */
    sw t0, TF_MEICONTEXT(sp)

    mv a0, sp
    call trap_handler

    lw t0, TF_MEICONTEXT(sp)
    csrw 0xbe5, t0
    lw t0, TF_MEPC(sp)
    csrw mepc, t0
    lw t0, TF_MSTATUS(sp)
    csrw mstatus, t0

    lw x1,   4(sp)
    lw x3,  12(sp)
    lw x4,  16(sp)
    lw x5,  20(sp)
    lw x6,  24(sp)
    lw x7,  28(sp)
    lw x8,  32(sp)
    lw x9,  36(sp)
    lw x10, 40(sp)
    lw x11, 44(sp)
    lw x12, 48(sp)
    lw x13, 52(sp)
    lw x14, 56(sp)
    lw x15, 60(sp)
    lw x16, 64(sp)
    lw x17, 68(sp)
    lw x18, 72(sp)
    lw x19, 76(sp)
    lw x20, 80(sp)
    lw x21, 84(sp)
    lw x22, 88(sp)
    lw x23, 92(sp)
    lw x24, 96(sp)
    lw x25, 100(sp)
    lw x26, 104(sp)
    lw x27, 108(sp)
    lw x28, 112(sp)
    lw x29, 116(sp)
    lw x30, 120(sp)
    lw x31, 124(sp)

    addi sp, sp, TF_SIZE
    mret
