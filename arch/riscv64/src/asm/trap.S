# Trap entry and return.
#
# Frame layout (must match TrapFrame in trap.rs):
#   regs[0..32]  at 0..255    (x0 unused, x2 = interrupted sp, x4 = tp)
#   sepc         at 256
#   sstatus      at 264
#   scause       at 272
#   stval        at 280
# Total 288 bytes, 16-byte aligned.
#
# While user code runs, sscratch points at the per-hart TrapState:
#   +0  ksp       kernel stack top for the next U-mode trap
#   +8  ktp       kernel tp (address of CPUS[id])
#   +16 tmp       scratch used to preserve x5 during U trap entry
#   +24 user_sp   user stack pointer during U trap entry
# In S-mode sscratch is zero, so a trap entry can tell the two cases apart.
# The kernel's tp is restored before any Rust code runs; user tp is saved in
# the trap frame and restored for the return to U-mode.

.equ TF_SIZE,   288
.equ TF_SEPC,   256
.equ TF_SSTATUS,264
.equ TF_SCAUSE, 272
.equ TF_STVAL,  280
.equ SSTATUS_SPP, 0x100

.equ TS_KSP,    0
.equ TS_KTP,    8
.equ TS_TMP,    16
.equ TS_USP,    24

.section .text
.align 4
.global trap_entry
trap_entry:
    csrrw sp, sscratch, sp
    bnez sp, .Lfrom_user

    # From S-mode: sscratch was zero; take back the interrupted sp.
    csrrw sp, sscratch, sp
    j .Lhave_stack

.Lfrom_user:
    # sp = &TrapState, sscratch = user sp.  Preserve x5 in TrapState while
    # using it as a scratch register, save the user sp, then switch to the
    # task's kernel stack.
    sd t0, TS_TMP(sp)
    csrr t0, sscratch          # user sp
    sd t0, TS_USP(sp)
    csrw sscratch, sp          # keep &TrapState for the save path
    ld sp, TS_KSP(sp)

.Lhave_stack:
    addi sp, sp, -TF_SIZE

    sd x1,   8(sp)
    sd x3,  24(sp)
    sd x4,  32(sp)             # user tp (or kernel tp for an S trap)

    # x5 was either preserved in TrapState (U trap) or is still live
    # (S trap).  ra is already saved and is used as scratch.
    csrr ra, sscratch
    bnez ra, .Lrestore_x5
    sd x5,  40(sp)
    j .Lx5_saved
.Lrestore_x5:
    ld ra, TS_TMP(ra)
    sd ra,  40(sp)
.Lx5_saved:

    sd x6,  48(sp)
    sd x7,  56(sp)
    sd x8,  64(sp)
    sd x9,  72(sp)
    sd x10, 80(sp)
    sd x11, 88(sp)
    sd x12, 96(sp)
    sd x13,104(sp)
    sd x14,112(sp)
    sd x15,120(sp)
    sd x16,128(sp)
    sd x17,136(sp)
    sd x18,144(sp)
    sd x19,152(sp)
    sd x20,160(sp)
    sd x21,168(sp)
    sd x22,176(sp)
    sd x23,184(sp)
    sd x24,192(sp)
    sd x25,200(sp)
    sd x26,208(sp)
    sd x27,216(sp)
    sd x28,224(sp)
    sd x29,232(sp)
    sd x30,240(sp)
    sd x31,248(sp)

    csrr t0, sstatus
    andi t0, t0, SSTATUS_SPP
    bnez t0, .Lsave_kernel_sp

    # U-mode trap: x2 comes from TrapState.user_sp, and tp must be switched
    # back to the kernel value.  t0/t1 are already saved above.
    csrr t0, sscratch          # &TrapState
    ld t1, TS_USP(t0)
    sd t1, 16(sp)
    ld t1, TS_KTP(t0)
    mv tp, t1
    csrw sscratch, zero
    j .Lsave_csrs

.Lsave_kernel_sp:
    addi t0, sp, TF_SIZE
    sd t0, 16(sp)

.Lsave_csrs:
    csrr t0, sepc
    sd t0, TF_SEPC(sp)
    csrr t0, sstatus
    sd t0, TF_SSTATUS(sp)
    csrr t0, scause
    sd t0, TF_SCAUSE(sp)
    csrr t0, stval
    sd t0, TF_STVAL(sp)

    mv a0, sp
    call trap_handler
    mv a0, sp
    j trap_return

# a0 = *TrapFrame.  Used both by trap_entry and by the first U-mode entry.
.global trap_return
.global enter_user
trap_return:
enter_user:
    # Close the interrupt window while the user frame is being restored.
    # A timer here would save its trap frame over the frame we are reading
    # and could return to U-mode with the trampoline address in sepc.
    csrci sstatus, 2
    mv sp, a0
    ld t0, TF_SEPC(sp)
    csrw sepc, t0
    ld t0, TF_SSTATUS(sp)
    csrw sstatus, t0

    andi t1, t0, SSTATUS_SPP
    bnez t1, .Lret_kernel

    # Returning to U-mode: publish this task's kernel stack top and kernel
    # tp for the next trap.  t0/t1/t2 will be restored from the frame.
    lw t0, 0(tp)               # Cpu.id
    la t1, TRAP_STATE
    slli t0, t0, 5             # sizeof(TrapState) == 32
    add t1, t1, t0
    addi t0, sp, TF_SIZE
    sd t0, TS_KSP(t1)
    sd tp, TS_KTP(t1)
    csrw sscratch, t1
    j .Lrestore

.Lret_kernel:
    csrw sscratch, zero
    # tp is per-hart, not per-task.  A preempted task may resume on another
    # hart, so the tp saved at trap entry may belong to the old hart; keep
    # the hart's current value instead of restoring x4 from the frame.
    sd tp, 32(sp)

.Lrestore:
    ld x1,   8(sp)
    ld x3,  24(sp)
    ld x4,  32(sp)
    ld x5,  40(sp)
    ld x6,  48(sp)
    ld x7,  56(sp)
    ld x8,  64(sp)
    ld x9,  72(sp)
    ld x10, 80(sp)
    ld x11, 88(sp)
    ld x12, 96(sp)
    ld x13,104(sp)
    ld x14,112(sp)
    ld x15,120(sp)
    ld x16,128(sp)
    ld x17,136(sp)
    ld x18,144(sp)
    ld x19,152(sp)
    ld x20,160(sp)
    ld x21,168(sp)
    ld x22,176(sp)
    ld x23,184(sp)
    ld x24,192(sp)
    ld x25,200(sp)
    ld x26,208(sp)
    ld x27,216(sp)
    ld x28,224(sp)
    ld x29,232(sp)
    ld x30,240(sp)
    ld x31,248(sp)
    ld sp, 16(sp)
    sret
