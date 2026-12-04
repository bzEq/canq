//! canq: a minimal SMP RISC-V 64 kernel.
//!
//! Context switching follows Linux (`__schedule` / `context_switch` /
//! `switch_to` / `finish_task_switch`); blocking synchronization follows
//! Solaris turnstiles (FIFO wait queue + direct ownership handoff).
//!
//! v0 scope: kernel threads only, pinned per CPU, preemptive round-robin,
//! per-CPU runqueues, turnstile mutex, timer + IPI wakeups. No user mode,
//! no VM, no load balancing, no priority inheritance yet.

#![no_std]
#![no_main]

mod alloc;
mod asm;
mod console;
mod cpu;
mod panic;
mod sbi;
mod sched;
mod sync;
mod trap;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cpu::MAX_CPUS;
use sched::{spawn_on, task_exit, yield_now};
use sync::Mutex;

const WORKERS_PER_CPU: usize = 2;
const WORKER_ROUNDS: usize = 300;
const SPINNERS_PER_CPU: usize = 2;
const SPIN_ITERS: usize = 200_000;
const HOG_YIELDS: usize = 50;

const TOTAL_WORKERS: usize = MAX_CPUS * WORKERS_PER_CPU;
const TOTAL_SPINNERS: usize = MAX_CPUS * SPINNERS_PER_CPU;
const EXPECTED: u64 = (TOTAL_WORKERS * WORKER_ROUNDS) as u64 + 1000;

/// Set by hart 0 after all kernel structures are ready. Secondaries spin
/// on this after BSS has been cleared (see asm/boot.S).
static KERNEL_READY: AtomicBool = AtomicBool::new(false);
static SHARED: Mutex<u64> = Mutex::new(0);
static WORKERS_DONE: AtomicUsize = AtomicUsize::new(0);
static SPINNERS_DONE: AtomicUsize = AtomicUsize::new(0);
static HOG_DONE: AtomicBool = AtomicBool::new(false);

#[no_mangle]
pub extern "C" fn rust_main(hartid: usize, _dtb: usize) -> ! {
    console::init();
    crate::println!();
    crate::println!("canq: RISC-V64 multicore kernel");
    crate::println!("canq: Linux-style context switch + Solaris-style turnstiles");
    crate::println!("canq: boot hart {hartid}, {MAX_CPUS} harts configured");

    assert!(hartid < MAX_CPUS, "hartid out of range");
    cpu::set_this_cpu(hartid);
    trap::init_trap_vector();

    // Idle contexts for every hart (their stacks are the boot stacks).
    for c in 0..MAX_CPUS {
        sched::create_idle(c);
    }

    spawn_tests();

    trap::init_timer();

    // The kernel is fully initialized. OpenSBI only entered us on the
    // boot hart, so start the others through SBI HSM; each one enters
    // secondary_entry() in boot.S, which installs its boot stack.
    KERNEL_READY.store(true, Ordering::Release);
    for h in 0..MAX_CPUS {
        if h != hartid {
            let err = sbi::hart_start(h, asm::secondary_entry as usize, 0);
            crate::println!("canq: hart {h} start -> {err}");
        }
    }

    crate::println!("canq: entering scheduler on hart {hartid}");
    sched::idle_loop()
}

#[no_mangle]
pub extern "C" fn rust_secondary(hartid: usize) -> ! {
    while !KERNEL_READY.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    cpu::set_this_cpu(hartid);
    trap::init_trap_vector();
    trap::init_timer();
    sched::idle_loop()
}

fn spawn_tests() {
    // Grab the mutex early and hold it across yields, so the workers are
    // forced into the turnstile blocking path.
    spawn_on(0, "hog", hog, 0);

    let mut id = 0;
    for cpu in 0..MAX_CPUS {
        for _ in 0..WORKERS_PER_CPU {
            spawn_on(cpu, "worker", worker, id);
            id += 1;
        }
    }

    // Spinners never yield: they prove timer preemption works.
    for cpu in 0..MAX_CPUS {
        for _ in 0..SPINNERS_PER_CPU {
            spawn_on(cpu, "spinner", spinner, 0);
        }
    }

    spawn_on(0, "test-main", test_main, 0);
}

extern "C" fn worker(arg: usize) {
    for i in 0..WORKER_ROUNDS {
        {
            let mut g = SHARED.lock();
            *g += 1;
        }
        if i % 64 == 0 {
            yield_now();
        }
    }
    WORKERS_DONE.fetch_add(1, Ordering::Relaxed);
    crate::println!("[cpu{}] worker {} done", cpu::this_cpu().id, arg);
    task_exit();
}

extern "C" fn hog(_arg: usize) {
    let mut g = SHARED.lock();
    for _ in 0..HOG_YIELDS {
        yield_now();
    }
    *g += 1000;
    drop(g); // unlock: turnstile handoff happens here
    HOG_DONE.store(true, Ordering::Release);
    crate::println!("[cpu{}] hog released the mutex", cpu::this_cpu().id);
    task_exit();
}

extern "C" fn spinner(_arg: usize) {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for _ in 0..SPIN_ITERS {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
    }
    core::hint::black_box(x);
    SPINNERS_DONE.fetch_add(1, Ordering::Relaxed);
    crate::println!("[cpu{}] spinner done", cpu::this_cpu().id);
    task_exit();
}

extern "C" fn test_main(_arg: usize) {
    crate::println!(
        "[test] waiting for {} workers, {} spinners, 1 hog",
        TOTAL_WORKERS,
        TOTAL_SPINNERS
    );

    while WORKERS_DONE.load(Ordering::Acquire) < TOTAL_WORKERS {
        yield_now();
    }
    while SPINNERS_DONE.load(Ordering::Acquire) < TOTAL_SPINNERS {
        yield_now();
    }
    while !HOG_DONE.load(Ordering::Acquire) {
        yield_now();
    }

    let value = *SHARED.lock();
    let blocked = SHARED.blocked_count();
    crate::println!("[test] counter={value} expected={EXPECTED} turnstile_blocks={blocked}");

    if value == EXPECTED && blocked > 0 {
        crate::println!("ALL TESTS PASSED");
        exit_qemu(0);
    } else {
        crate::println!("TEST FAILED");
        exit_qemu(1);
    }
}

/// QEMU virt has the SiFive test finisher at 0x0010_0000.
pub fn exit_qemu(code: u32) -> ! {
    cpu::disable_irqs();
    let value = if code == 0 {
        0x5555
    } else {
        (code << 16) | 0x3333
    };
    unsafe {
        (0x10_0000 as *mut u32).write_volatile(value);
    }
    loop {
        core::hint::spin_loop();
    }
}
