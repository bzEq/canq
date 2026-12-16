/* Linux-style context switch.
 *
 * extern "C" fn __switch_to(prev_sp: *mut usize, next_sp: *const usize)
 *
 * Only callee-saved state is saved; caller-saved registers are already
 * dead at a function call boundary.  The arguments point at TaskData.sp,
 * not at Task: the enum payload is not at offset 0, so indexing through
 * the Task pointer would need a layout assumption.
 *
 * a0 is not part of the saved frame, so a resumed task returns with
 * whatever the switching task left in a0.  The outgoing task is taken
 * from Cpu.prev_task in finish_task_switch() instead.
 */

.section .text
.align 4
.global __switch_to
.type __switch_to, @function
__switch_to:
    addi sp, sp, -112
    sd ra,   0(sp)
    addi t0, sp, 112
    sd t0,   8(sp)          /* caller sp, informational */
    sd s0,  16(sp)
    sd s1,  24(sp)
    sd s2,  32(sp)
    sd s3,  40(sp)
    sd s4,  48(sp)
    sd s5,  56(sp)
    sd s6,  64(sp)
    sd s7,  72(sp)
    sd s8,  80(sp)
    sd s9,  88(sp)
    sd s10, 96(sp)
    sd s11,104(sp)

    sd sp, 0(a0)            /* *prev_sp = sp */
    ld sp, 0(a1)            /* sp = *next_sp */

    ld ra,   0(sp)
    ld s0,  16(sp)
    ld s1,  24(sp)
    ld s2,  32(sp)
    ld s3,  40(sp)
    ld s4,  48(sp)
    ld s5,  56(sp)
    ld s6,  64(sp)
    ld s7,  72(sp)
    ld s8,  80(sp)
    ld s9,  88(sp)
    ld s10, 96(sp)
    ld s11,104(sp)
    addi sp, sp, 112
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
