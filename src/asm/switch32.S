/* Linux-style context switch (RV32).
 *
 * extern "C" fn __switch_to(prev: *mut Task, next: *mut Task) -> *mut Task
 *
 * RV32 mirror of switch.S: same frame layout (ra, caller sp, s0..s11 =
 * 14 slots) with 4-byte slots, so the frame is 56 bytes and Task.sp
 * offsets in init_context()/sched.rs match by construction.
 *
 * The return value trick is the same as Linux: a0 is not part of the
 * saved frame, so when a task is resumed it "returns" from the call
 * made by the task that switched it in, with a0 = that task.
 */

.section .text
.align 4
.global __switch_to
.type __switch_to, @function
__switch_to:
    addi sp, sp, -56
    sw ra,   0(sp)
    addi t0, sp, 56
    sw t0,   4(sp)          /* caller sp, informational */
    sw s0,   8(sp)
    sw s1,  12(sp)
    sw s2,  16(sp)
    sw s3,  20(sp)
    sw s4,  24(sp)
    sw s5,  28(sp)
    sw s6,  32(sp)
    sw s7,  36(sp)
    sw s8,  40(sp)
    sw s9,  44(sp)
    sw s10, 48(sp)
    sw s11, 52(sp)

    sw sp, 0(a0)            /* prev->sp = sp (Task.sp is at offset 0) */
    lw sp, 0(a1)            /* sp = next->sp */

    lw ra,   0(sp)
    lw s0,   8(sp)
    lw s1,  12(sp)
    lw s2,  16(sp)
    lw s3,  20(sp)
    lw s4,  24(sp)
    lw s5,  28(sp)
    lw s6,  32(sp)
    lw s7,  36(sp)
    lw s8,  40(sp)
    lw s9,  44(sp)
    lw s10, 48(sp)
    lw s11, 52(sp)
    addi sp, sp, 56
    ret

/* First activation of a freshly created task.
 *
 * The initial frame created by init_context() makes __switch_to return
 * here with:
 *   a0 = task that switched to us
 *   s0 = entry function
 *   s1 = argument
 */
.global first_switch
first_switch:
    mv a1, s0
    mv a2, s1
    call first_switch_rust
1:
    j 1b