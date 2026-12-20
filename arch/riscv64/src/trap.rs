use core::arch::asm;
use core::sync::atomic::Ordering;

use canq_common::trap::TrapContext as _;

use crate::cpu::{this_cpu, MAX_CPUS};
use crate::sbi;

/// 10 MHz timebase on QEMU virt -> 100_000 ticks = 10 ms.
pub const TICK_INTERVAL: u64 = 100_000;

pub const SSTATUS_SPIE: usize = 1 << 5;
pub const SSTATUS_SPP: usize = 1 << 8;
pub const SSTATUS_SUM: usize = 1 << 18;
pub const SSTATUS_FS_INITIAL: usize = 1 << 13;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TrapFrame {
    pub regs: [usize; 32],
    pub sepc: usize,
    pub sstatus: usize,
    pub scause: usize,
    pub stval: usize,
}

const _: () = assert!(core::mem::size_of::<TrapFrame>() == 288);
const _: () = assert!(core::mem::offset_of!(TrapFrame, sepc) == 256);
const _: () = assert!(core::mem::offset_of!(TrapFrame, sstatus) == 264);
const _: () = assert!(core::mem::offset_of!(TrapFrame, scause) == 272);
const _: () = assert!(core::mem::offset_of!(TrapFrame, stval) == 280);

impl canq_common::trap::TrapContext for TrapFrame {
    fn user_mode(&self) -> bool {
        self.sstatus & SSTATUS_SPP == 0
    }

    fn pc(&self) -> u64 {
        self.sepc as u64
    }

    fn set_pc(&mut self, pc: u64) {
        self.sepc = pc as usize;
    }

    fn sp(&self) -> u64 {
        self.regs[2] as u64
    }

    fn set_sp(&mut self, sp: u64) {
        self.regs[2] = sp as usize;
    }

    fn return_value(&self) -> u64 {
        self.regs[10] as u64
    }

    fn set_return_value(&mut self, value: i64) {
        self.regs[10] = value as usize;
    }

    fn fault_address(&self) -> u64 {
        self.stval as u64
    }
}

impl canq_common::trap::SyscallFrame for TrapFrame {
    fn syscall_number(&self) -> u64 {
        self.regs[17] as u64
    }

    fn syscall_arg(&self, index: usize) -> u64 {
        debug_assert!(index < canq_common::trap::MAX_SYSCALL_ARGS);
        self.regs[10 + index] as u64
    }

    fn advance_syscall(&mut self) {
        // ecall is always a 4-byte instruction.
        self.sepc += 4;
    }
}

/// Per-hart trap-entry state, pointed to by sscratch while user code runs.
/// The layout and 32-byte size are hard-coded in asm/trap.S.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TrapState {
    pub ksp: usize,
    pub ktp: usize,
    pub tmp: usize,
    pub user_sp: usize,
}

const _: () = assert!(core::mem::size_of::<TrapState>() == 32);
const _: () =
    assert!(core::mem::offset_of!(TrapState, ksp) == 0 && core::mem::offset_of!(TrapState, ktp) == 8);
const _: () = assert!(
    core::mem::offset_of!(TrapState, tmp) == 16 && core::mem::offset_of!(TrapState, user_sp) == 24
);

#[no_mangle]
pub static mut TRAP_STATE: [TrapState; MAX_CPUS] = [
    TrapState {
        ksp: 0,
        ktp: 0,
        tmp: 0,
        user_sp: 0,
    };
    MAX_CPUS
];

extern "C" {
    fn trap_entry();
    pub(crate) fn enter_user(frame: *mut TrapFrame) -> !;
}

pub fn rdtime() -> u64 {
    let t: u64;
    unsafe { asm!("rdtime {}", out(reg) t, options(nomem, nostack)) };
    t
}

pub fn init_trap_vector() {
    unsafe {
        asm!(
            "csrw stvec, {}",
            in(reg) trap_entry as usize,
            options(nomem, nostack)
        );
        // sscratch is zero in S-mode; while user code runs it points at
        // this hart's TrapState.  OpenSBI may leave it non-zero.
        asm!("csrw sscratch, zero", options(nomem, nostack));
    }
}

pub fn init_timer() {
    sbi::set_timer(rdtime() + TICK_INTERVAL);
    // Enable SSIE (IPI) and STIE (timer).
    unsafe {
        asm!(
            "csrs sie, {}",
            in(reg) (1usize << 1) | (1usize << 5),
            options(nomem, nostack)
        );
    }
}

/// Called from asm/trap.S with a0 = pointer to the trap frame.
#[no_mangle]
pub extern "C" fn trap_handler(frame: &mut TrapFrame) {
    let scause = frame.scause;
    let is_interrupt = (scause as isize) < 0;

    if is_interrupt {
        match scause & 0xff {
            // Supervisor software interrupt: IPI (wakeup/preempt).
            1 => unsafe {
                asm!("csrci sip, 2", options(nomem, nostack));
                crate::paging::handle_shootdown_ipi();
                this_cpu().need_resched.store(true, Ordering::Relaxed);
            },
            // Supervisor external interrupt: claim from the PLIC, run the
            // top half, complete.
            9 => crate::irq::dispatch(),
            // Supervisor timer interrupt.
            5 => {
                let now = rdtime();
                sbi::set_timer(now + TICK_INTERVAL);
                this_cpu().ticks.fetch_add(1, Ordering::Relaxed);
                crate::timer::handle_expired(now);
                // UART and virtio input are interrupt-driven; the timer
                // does not poll either device.
                this_cpu().need_resched.store(true, Ordering::Relaxed);
            }
            other => panic!("unexpected interrupt: cause={other:#x}"),
        }
    } else {
        let cause = scause & 0xff;
        let from_user = frame.user_mode();
        if from_user {
            match cause {
                // Environment call from U-mode.  handle_ecall enables
                // IRQs for the syscall body and masks them again before
                // returning to trap exit.
                8 => crate::user::handle_ecall(frame),
                // A store fault on a copy-on-write page is resolved by
                // copying the page and retrying the instruction.
                15 if crate::user::handle_cow_fault(frame.stval) => {}
                // Instruction/load/store faults, illegal instruction,
                // misaligned fetch/load, breakpoint: user tasks are killed.
                0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 12 | 13 | 15 => {
                    crate::user::handle_user_fault(frame)
                }
                _ => panic!(
                    "unexpected user exception: scause={:#x} sepc={:#x} stval={:#x}",
                    scause, frame.sepc, frame.stval
                ),
            }
        } else {
            // The kernel's copy_to_user/signal setup can store into a COW
            // user page while SUM is enabled.  Resolve the same way and
            // retry the kernel instruction.
            if cause == 15 && crate::user::handle_cow_fault(frame.stval) {
                // handled
            } else {
                panic!(
                    "unexpected kernel exception: scause={:#x} sepc={:#x} stval={:#x}",
                    scause, frame.sepc, frame.stval
                );
            }
        }
    }

    // Deliver pending signals before returning to U-mode.  A handled signal
    // rewrites the trap frame to enter the user handler; a stop changes the
    // task state so the scheduler below switches away.
    if frame.user_mode() {
        let task = crate::sched::current_task();
        if crate::sched::group_exit_pending(task) {
            let status = unsafe { (*task).group_status.load(Ordering::Acquire) };
            crate::sched::task_exit_with_status(status);
        }
        crate::signal::deliver_pending(frame);
        if frame.sepc < crate::mm::USER_BASE || frame.sepc >= crate::mm::USER_LIMIT {
            let (id, name) = unsafe { ((*task).id, (*task).name) };
            crate::println!(
                "[trap] bad user return: id={} name={} sepc={:#x} sstatus={:#x}",
                id,
                name,
                frame.pc(),
                frame.sstatus
            );
            panic!("user return outside the user window");
        }
    }

    // Linux-style: preempt at trap exit if needed. schedule() switches
    // stacks, so the trap frame stays on this task's kernel stack.
    if this_cpu().need_resched.load(Ordering::Relaxed) {
        crate::sched::schedule();
    }
}
