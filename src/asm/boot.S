/* Boot entry for QEMU virt + OpenSBI.
 *
 * a0 = hartid, a1 = dtb on entry (SBI calling convention).
 *
 * Modern OpenSBI only enters the payload on one boot hart; the others
 * are stopped and must be started with SBI HSM. The first hart that
 * reaches _start grabs BOOT_LOCK, clears BSS and becomes the primary;
 * any hart that also arrives here (older OpenSBI behaviour) waits for
 * BSS to be zeroed and joins as a secondary.
 *
 * The HSM start path uses secondary_entry directly.
 */

.equ BOOT_STACK_SIZE, 65536
.equ MAX_CPUS, 4

.section .text.entry
.global _start
_start:
    la t0, BOOT_LOCK
    li t1, 1
    amoswap.w t2, t1, (t0)
    bnez t2, .Lwait_bss

    /* ---- primary hart: zero .bss ---- */
    la t0, _sbss
    la t1, _ebss
.Lclear_bss:
    bgeu t0, t1, .Lclear_done
    sd zero, 0(t0)
    addi t0, t0, 8
    j .Lclear_bss
.Lclear_done:
    la t0, BSS_READY
    li t1, 1
    sw t1, 0(t0)
    fence rw, rw

    /* boot stack: boot_stacks + (hartid + 1) * BOOT_STACK_SIZE */
    la sp, boot_stacks
    li t0, BOOT_STACK_SIZE
    addi t1, a0, 1
    mul t0, t0, t1
    add sp, sp, t0
    tail rust_main

.Lwait_bss:
    /* A secondary reached _start directly: do not touch .bss yet. */
    la t0, BSS_READY
    li t1, 1
.Lwait_bss_loop:
    lw t2, 0(t0)
    bne t2, t1, .Lwait_bss_loop
    fence rw, rw

    la sp, boot_stacks
    li t0, BOOT_STACK_SIZE
    addi t1, a0, 1
    mul t0, t0, t1
    add sp, sp, t0
    tail rust_secondary

/* Entry point for harts started via SBI HSM (a0 = hartid). */
.global secondary_entry
secondary_entry:
    la sp, boot_stacks
    li t0, BOOT_STACK_SIZE
    addi t1, a0, 1
    mul t0, t0, t1
    add sp, sp, t0
    tail rust_secondary

/* Valid before .bss is cleared, so it lives in .data. */
.section .data
.align 2
.global BOOT_LOCK
BOOT_LOCK:
    .word 0
.global BSS_READY
BSS_READY:
    .word 0

/* Per-hart boot stacks. NOLOAD: not part of the image, not zeroed. */
.section .stack, "aw", @nobits
.align 12
.global boot_stacks
boot_stacks:
    .skip BOOT_STACK_SIZE * MAX_CPUS
