//! canq: a minimal SMP RISC-V 64 kernel.
//!
//! Context switching follows Linux (`__schedule` / `context_switch` /
//! `switch_to` / `finish_task_switch`); blocking synchronization follows
//! Solaris turnstiles (FIFO/priority wait queue + direct ownership handoff
//! + priority inheritance).
//!
//! v0 scope: kernel threads only, pinned per CPU, preemptive priority
//! scheduling, per-CPU runqueues, turnstile mutex, timer + IPI wakeups.
//! No user mode, no VM, no load balancing yet.
//!
//! The RTOS layer adds: counting semaphores (`sem`), a bounded message
//! queue (`queue`), intrusive-heap timers with `task_sleep` (`timers`),
//! and `task_spawn`/`task_join`. RV32 runs with the MMU off.

#![no_std]
#![no_main]
// The RP2350 bring-up path keeps the QEMU test/demo machinery compiled but
// uncalled, which would otherwise light up dead_code warnings.
#![cfg_attr(rp2350, allow(dead_code))]

mod alloc;
mod asm;
#[cfg(rp2350)]
mod board;
mod console;
mod cpu;
#[cfg(rp2350)]
mod cyw43;
mod demo;
#[cfg(rp2350)]
mod net;
mod embassy_compat;
mod exec;
mod frame_alloc;
mod frames;
mod irq;
mod paging;
mod paging_core;
mod panic;
mod queue;
mod sbi;
mod sched;
mod sem;
mod stress;
mod sync;
mod task_slab;
mod timers;
mod trap;
#[cfg(rp2350)]
mod uart_rx;
mod workqueue;

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use cpu::MAX_CPUS;
#[cfg(target_arch = "riscv64")]
use paging_core::{pte_pa, PteFlags};
use sched::{
    spawn_on, task_exit, task_join, task_spawn, yield_now, PRIO_HIGH, PRIO_LOW, PRIO_MED,
};
use sync::{CeilingMutex, Mutex};

const WORKERS_PER_CPU: usize = 2;
const WORKER_ROUNDS: usize = 300;
const SPINNERS_PER_CPU: usize = 2;
const SPIN_ITERS: usize = 200_000;
const HOG_YIELDS: usize = 50;
/// Below PRIO_LOW so the checker never starves test tasks.
const PRIO_CHECKER: u8 = 4;

const PI_L_WORK: usize = 500_000;
const PI_M_WORK: usize = 20_000_000;
const CEIL_L_YIELDS: u32 = 32;
const CEIL_M_WORK: u32 = 100_000;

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

// Priority-inversion test state.
static PI_MUTEX: Mutex<u64> = Mutex::new(0);
static PI_H_TRYING: AtomicBool = AtomicBool::new(false);
static PI_H_DONE: AtomicBool = AtomicBool::new(false);
static PI_M_DONE: AtomicBool = AtomicBool::new(false);
static PI_DONE: AtomicBool = AtomicBool::new(false);
static PI_OK: AtomicBool = AtomicBool::new(false);
static PI_L_EPRIO: AtomicU8 = AtomicU8::new(0);
static PI_L_EPRIO_AFTER: AtomicU8 = AtomicU8::new(0);
static PI_ORDER: AtomicU32 = AtomicU32::new(0);
static PI_H_SEQ: AtomicU32 = AtomicU32::new(0);
static PI_M_SEQ: AtomicU32 = AtomicU32::new(0);

// Priority-ceiling test state.
static CEIL_MUTEX: CeilingMutex<u64> = CeilingMutex::new(0, PRIO_HIGH);
static CEIL_M_PROGRESS: AtomicU32 = AtomicU32::new(0);
static CEIL_M_DONE: AtomicBool = AtomicBool::new(false);
static CEIL_DONE: AtomicBool = AtomicBool::new(false);
static CEIL_L_EPRIO: AtomicU8 = AtomicU8::new(0);
static CEIL_L_EPRIO_AFTER: AtomicU8 = AtomicU8::new(0);
static CEIL_L_HELD_PROGRESS: AtomicU32 = AtomicU32::new(0);

// RTOS self-test state.
static RTOS_SEM: sem::Semaphore = sem::Semaphore::new(0);
static RTOS_SEM2: sem::Semaphore = sem::Semaphore::new(2);
static RTOS_SEM_GOT: AtomicU32 = AtomicU32::new(0);
const RTOS_SEM_WANT: u32 = 6;

static RTOS_QUEUE: queue::MsgQueue<4> = queue::MsgQueue::new();
static RTOS_QUEUE_BAD: AtomicBool = AtomicBool::new(false);
/// More than the queue capacity: exercises blocking in both directions.
const RTOS_QUEUE_MSGS: usize = 9;

const RTOS_SLEEP_WANT: u32 = 3;

static RTOS_TIMER_FIRES: AtomicU32 = AtomicU32::new(0);
static RTOS_TIMER_BAD: AtomicBool = AtomicBool::new(false);
static TIMER_SELF_FIRES: AtomicU32 = AtomicU32::new(0);
static TIMER_SELF_BAD: AtomicBool = AtomicBool::new(false);
const RTOS_TIMER_WANT: u32 = 5;

static RTOS_JOIN_WORK: AtomicBool = AtomicBool::new(false);

// TLB shootdown test state (RV64 only: RV32 runs with the MMU off).
#[cfg(target_arch = "riscv64")]
const SHOOT_VA: usize = 0x5000_0000;
#[cfg(target_arch = "riscv64")]
static SHOOT_GO: AtomicBool = AtomicBool::new(false);
#[cfg(target_arch = "riscv64")]
static SHOOT_DONE: AtomicBool = AtomicBool::new(false);
#[cfg(target_arch = "riscv64")]
static TOUCH_MASK: AtomicUsize = AtomicUsize::new(0);

#[cfg(target_arch = "riscv64")]
const ARCH_NAME: &str = "RISC-V64";
#[cfg(target_arch = "riscv32")]
const ARCH_NAME: &str = "RISC-V32";

#[cfg(rp2350)]
extern "C" {
    // Top of core 1's boot/idle stack (linker_rp2350.ld .stack1). Handed
    // to the bootrom launch handshake as core 1's initial sp.
    static _estack1: u8;
}

/// RP2350 (Raspberry Pi Pico 2 W): full kernel boot - machine-mode timer
/// tick, scheduler, dual-core SMP launch, self-tests and the RTOS demo on
/// hardware.
#[cfg(rp2350)]
#[no_mangle]
pub extern "C" fn rust_main(_hartid: usize, _dtb: usize) -> ! {
    board::init();
    crate::println!("canq: RP2350 Hazard3 SMP on Raspberry Pi Pico 2 W");
    crate::println!("canq: XIP flash @ 0x1000_0000, data/stack/heap @ SRAM 0x2000_0000");
    crate::println!("canq: SMP - core 1 via bootrom FIFO launch + SIO doorbell IPI");

    cpu::set_this_cpu(0);
    trap::init_trap_vector();
    frames::init();
    frames::self_test();

    for c in 0..MAX_CPUS {
        sched::create_idle(c);
    }
    spawn_tests();
    exec::init();
    workqueue::init();
    timers::init();
    trap::init_timer();

    // The kernel is fully initialized on core 0. Release core 1: the
    // bootrom parked it in wait_for_vector, so drive the FIFO handshake
    // that hands it core1_entry and this stack top. core1_entry joins as
    // hart 1 and spins on KERNEL_READY before entering the scheduler.
    KERNEL_READY.store(true, Ordering::Release);
    let sp1 = core::ptr::addr_of!(_estack1) as usize;
    if !board::launch_core1(asm::core1_entry as usize, sp1) {
        panic!("core 1 launch handshake failed (no echo from the bootrom wait loop)");
    }
    crate::println!("canq: core 1 launched (hart 1)");

    // Enable the UART RX interrupt only after core 1 is up: its IRQ must not
    // race the bootrom launch handshake.
    uart_rx::init();

    crate::println!("canq: entering scheduler on hart 0");
    sched::idle_loop()
}

#[cfg(not(rp2350))]
#[no_mangle]
pub extern "C" fn rust_main(hartid: usize, dtb: usize) -> ! {
    console::init();
    crate::println!();
    crate::println!("canq: {ARCH_NAME} multicore kernel");
    #[cfg(target_arch = "riscv32")]
    crate::println!("canq: MMU off (RTOS workloads run bare; Sv32 tables verified structurally)");
    crate::println!("canq: Linux-style context switch + Solaris-style turnstiles");
    crate::println!("canq: priority inheritance enabled");
    crate::println!("canq: boot hart {hartid}, {MAX_CPUS} harts configured");

    assert!(hartid < MAX_CPUS, "hartid out of range");
    cpu::set_this_cpu(hartid);
    stress::init(dtb);
    trap::init_trap_vector();

    // Physical memory first: task stacks are allocated from here.
    frames::init();
    frames::self_test();

    // Idle contexts for every hart (their stacks are the boot stacks).
    for c in 0..MAX_CPUS {
        sched::create_idle(c);
    }

    spawn_tests();
    exec::init();
    workqueue::init();
    timers::init();

    trap::init_timer();

    // Build and install the kernel address space. RV64: Sv39 identity
    // map, text RX, rodata R, everything else RW NX. RV32: the MMU stays
    // off (see paging::enable); enable()/self_test() adapt internally.
    #[cfg(target_arch = "riscv64")]
    paging::init();
    paging::enable();
    paging::self_test();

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
    paging::enable();
    trap::init_timer();
    sched::idle_loop()
}

fn spawn_tests() {
    #[cfg(not(rp2350))]
    if stress::requested() {
        spawn_on(0, "stress-boot", stress::boot, 0, PRIO_CHECKER);
        return;
    }

    // Grab the mutex early and hold it across yields, so the workers are
    // forced into the turnstile blocking path. The hog spawns at PRIO_MED -
    // and first, so same-priority FIFO puts it ahead of the workers - which
    // makes it seize the lock and hold it across its yields while the
    // workers (on both cores) block on it. Without this a PRIO_LOW hog would
    // only run after every PRIO_MED worker/spinner had finished, leaving the
    // turnstile uncontended (blocked_total stays 0, failing the blocked>0
    // check). (The hog must not outrank the workers: a higher-priority hog
    // would simply be rescheduled after each yield and the workers would
    // still never run.)
    #[cfg(rp2350)]
    spawn_on(0, "hog", hog, 0, PRIO_MED);
    #[cfg(not(rp2350))]
    spawn_on(0, "hog", hog, 0, PRIO_LOW);

    let mut id = 0;
    for cpu in 0..MAX_CPUS {
        for _ in 0..WORKERS_PER_CPU {
            spawn_on(cpu, "worker", worker, id, PRIO_MED);
            id += 1;
        }
    }

    // Spinners never yield: they prove timer preemption works.
    for cpu in 0..MAX_CPUS {
        for _ in 0..SPINNERS_PER_CPU {
            spawn_on(cpu, "spinner", spinner, 0, PRIO_MED);
        }
    }

    spawn_on(0, "test-main", test_main, 0, PRIO_CHECKER);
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
    let (free_frames, allocated_frames, reserved_frames) = frames::stats();
    crate::println!("[test] counter={value} expected={EXPECTED} turnstile_blocks={blocked}");
    crate::println!(
        "[test] frames: free={free_frames} allocated={allocated_frames} reserved={reserved_frames}"
    );

    // ---- TLB shootdown scenario (all online harts; RV64 only) ----
    #[cfg(target_arch = "riscv64")]
    {
        let frame = frames::alloc_frame().expect("shootdown: frame");
        paging::map_page(SHOOT_VA, frame.address(), PteFlags::kernel_rw())
            .expect("shootdown: map");
        paging::flush_tlb();

        TOUCH_MASK.store(0, Ordering::Relaxed);
        SHOOT_DONE.store(false, Ordering::Relaxed);
        SHOOT_GO.store(false, Ordering::Relaxed);
        for h in 1..MAX_CPUS {
            spawn_on(h, "tlb-touch", touch_task, h, PRIO_HIGH);
        }
        SHOOT_GO.store(true, Ordering::Release);

        let expected = ((1usize << MAX_CPUS) - 1) & !1usize;
        while TOUCH_MASK.load(Ordering::Acquire) != expected {
            yield_now();
        }

        let old = paging::unmap_page(SHOOT_VA).expect("shootdown: unmap");
        assert_eq!(pte_pa(old), frame.address());
        frames::free_frame(frame).expect("shootdown: free frame");
        SHOOT_DONE.store(true, Ordering::Release);
        crate::println!("[paging] TLB shootdown ok: {} acks", MAX_CPUS - 1);
    }
    #[cfg(target_arch = "riscv32")]
    crate::println!("[paging] TLB shootdown skipped on RV32 (MMU off)");

    // ---- priority-inversion scenario (all tasks pinned to CPU 0) ----
    //
    // L (low) holds PI_MUTEX. H (high) blocks on it, donating its
    // priority to L. M (medium) then spins without touching the mutex.
    // With PI, L keeps running and completes before M; without PI, M
    // starves L and finishes first, so H is unblocked too late.
    spawn_on(0, "pi-low", pi_low, 0, PRIO_LOW);
    while !PI_DONE.load(Ordering::Acquire) {
        yield_now();
    }

    let pi_eprio = PI_L_EPRIO.load(Ordering::Relaxed);
    let h_seq = PI_H_SEQ.load(Ordering::Relaxed);
    let m_seq = PI_M_SEQ.load(Ordering::Relaxed);
    let pi_ok = PI_OK.load(Ordering::Relaxed);
    let pi_eprio_after = PI_L_EPRIO_AFTER.load(Ordering::Relaxed);
    crate::println!(
        "[test] PI: eprio_before={pi_eprio} (want {PRIO_HIGH}), eprio_after={pi_eprio_after} (want {PRIO_LOW}), H_seq={h_seq}, M_seq={m_seq}"
    );

    // ---- priority-ceiling scenario ----
    let ceiling_ok = ceiling_test();

    // ---- RTOS services: semaphore, queue, sleep, timers, join ----
    let rtos_ok = rtos_tests();

    // ---- Demo application on top of the RTOS API ----
    let demo_ok = demo::run();

    // ---- Priority async executor: IRQ bottom halves ----
    let exec_ok = exec::tests();

    // ---- Embassy driver compatibility layer ----
    let embassy_ok = embassy_compat::tests();

    // ---- Deferred work queues ----
    // Exercise the cross-hart stress path first, then reset the diagnostic
    // queue counters so the `work` shell command shows only the deterministic
    // smoke test below.
    let stress_ok = workqueue::stress(0x5eed_1234_5678_9abc, 64);
    let work_ok = if stress_ok {
        workqueue::reset_stats();
        workqueue::tests()
    } else {
        false
    };

    // ---- Task slab ----
    let slab_ok = slab_test();

    if value == EXPECTED
        && blocked > 0
        && pi_ok
        && ceiling_ok
        && rtos_ok
        && demo_ok
        && exec_ok
        && embassy_ok
        && work_ok
        && stress_ok
        && slab_ok
    {
        crate::println!("ALL TESTS PASSED");
        #[cfg(not(rp2350))]
        exit_qemu(0);
    } else {
        crate::println!(
            "TEST FAILED: value={value} expected={EXPECTED} blocked={blocked} pi_ok={pi_ok} ceiling_ok={ceiling_ok} rtos_ok={rtos_ok} demo_ok={demo_ok} exec_ok={exec_ok} embassy_ok={embassy_ok} work_ok={work_ok} stress_ok={stress_ok} slab_ok={slab_ok}"
        );
        #[cfg(not(rp2350))]
        exit_qemu(1);
    }

    // On the Pico the kernel keeps running: start the async Wi-Fi driver
    // only after the deterministic boot tests have finished, so its lengthy
    // firmware download cannot delay the HIGH/MED/LOW executor checks.
    #[cfg(rp2350)]
    {
        cyw43::start_async();
        task_exit();
    }
}

/// Low-priority lock holder in the PI scenario.
extern "C" fn pi_low(_arg: usize) {
    let mut g = PI_MUTEX.lock();
    *g += 1;

    // Spawn the high-priority contender while we hold the mutex.
    spawn_on(0, "pi-high", pi_high, 0, PRIO_HIGH);
    yield_now(); // let H run, set PI_H_TRYING and block on PI_MUTEX

    while !PI_H_TRYING.load(Ordering::Acquire) {
        yield_now();
    }

    // Spawn the medium-priority CPU hog. With PI, L has inherited H's
    // priority and keeps the CPU; without PI, M preempts L.
    spawn_on(0, "pi-med", pi_med, 0, PRIO_MED);
    yield_now();

    // Critical-section work. It must finish before M does if PI works.
    let mut x: u64 = 0x1234_5678_9ABC_DEF0;
    for _ in 0..PI_L_WORK {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
    }
    core::hint::black_box(x);

    // Record the effective priority while still holding the mutex.
    let eprio = unsafe { (*sched::current_task()).eprio.load(Ordering::Relaxed) };
    PI_L_EPRIO.store(eprio, Ordering::Relaxed);

    *g += 100;
    drop(g); // unlock: hand off to H and restore L's priority

    // The lock is released, so the inherited priority must be gone.
    let eprio_after = unsafe { (*sched::current_task()).eprio.load(Ordering::Relaxed) };
    PI_L_EPRIO_AFTER.store(eprio_after, Ordering::Relaxed);

    while !(PI_H_DONE.load(Ordering::Acquire) && PI_M_DONE.load(Ordering::Acquire)) {
        yield_now();
    }

    let eprio_after = PI_L_EPRIO_AFTER.load(Ordering::Relaxed);
    let ok = eprio >= PRIO_HIGH
        && eprio_after == PRIO_LOW
        && PI_H_SEQ.load(Ordering::Relaxed) < PI_M_SEQ.load(Ordering::Relaxed);
    PI_OK.store(ok, Ordering::Release);
    PI_DONE.store(true, Ordering::Release);
    task_exit();
}

/// High-priority waiter in the PI scenario.
extern "C" fn pi_high(_arg: usize) {
    PI_H_TRYING.store(true, Ordering::Release);
    {
        let mut g = PI_MUTEX.lock(); // blocks; donates PI_HIGH to L
        *g += 1;
        let seq = PI_ORDER.fetch_add(1, Ordering::Relaxed);
        PI_H_SEQ.store(seq, Ordering::Relaxed);
    }
    PI_H_DONE.store(true, Ordering::Release);
    task_exit();
}

/// Touch a mapping on a remote CPU, then wait for the shootdown test.
#[cfg(target_arch = "riscv64")]
extern "C" fn touch_task(arg: usize) {
    while !SHOOT_GO.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    unsafe {
        core::ptr::read_volatile(SHOOT_VA as *const u64);
    }
    TOUCH_MASK.fetch_or(1usize << arg, Ordering::Release);
    while !SHOOT_DONE.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    task_exit();
}

/// Medium-priority CPU hog: deliberately never touches PI_MUTEX.
extern "C" fn pi_med(_arg: usize) {
    let mut x: u64 = 0xDEAD_BEEF_0BAD_F00D;
    for _ in 0..PI_M_WORK {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
    }
    core::hint::black_box(x);
    let seq = PI_ORDER.fetch_add(1, Ordering::Relaxed);
    PI_M_SEQ.store(seq, Ordering::Relaxed);
    PI_M_DONE.store(true, Ordering::Release);
    task_exit();
}

/// Priority-ceiling scenario: a low-priority holder is boosted to the
/// ceiling as soon as it locks, before any high-priority waiter exists.
fn ceiling_test() -> bool {
    CEIL_M_PROGRESS.store(0, Ordering::Relaxed);
    CEIL_M_DONE.store(false, Ordering::Relaxed);
    CEIL_DONE.store(false, Ordering::Relaxed);
    CEIL_L_EPRIO.store(0, Ordering::Relaxed);
    CEIL_L_EPRIO_AFTER.store(0, Ordering::Relaxed);
    CEIL_L_HELD_PROGRESS.store(0, Ordering::Relaxed);

    let low = spawn_on(0, "ceil-low", ceiling_low, 0, PRIO_LOW);
    while !CEIL_DONE.load(Ordering::Acquire) {
        yield_now();
    }
    task_join(low);

    let eprio = CEIL_L_EPRIO.load(Ordering::Relaxed);
    let eprio_after = CEIL_L_EPRIO_AFTER.load(Ordering::Relaxed);
    let held_progress = CEIL_L_HELD_PROGRESS.load(Ordering::Relaxed);
    let med_progress = CEIL_M_PROGRESS.load(Ordering::Relaxed);
    let ok = eprio == PRIO_HIGH
        && eprio_after == PRIO_LOW
        && held_progress == 0
        && med_progress == CEIL_M_WORK;
    crate::println!(
        "[test] ceiling: eprio_held={eprio} (want {PRIO_HIGH}), eprio_after={eprio_after} (want {PRIO_LOW}), med_progress_while_held={held_progress} {}",
        onoff(ok)
    );
    ok
}

extern "C" fn ceiling_low(_arg: usize) {
    let med;
    {
        let mut g = CEIL_MUTEX.lock();
        *g += 1;

        let eprio = unsafe { (*sched::current_task()).eprio.load(Ordering::Relaxed) };
        CEIL_L_EPRIO.store(eprio, Ordering::Release);

        med = spawn_on(0, "ceil-med", ceiling_med, 0, PRIO_MED);
        for _ in 0..CEIL_L_YIELDS {
            yield_now();
        }
        CEIL_L_HELD_PROGRESS.store(CEIL_M_PROGRESS.load(Ordering::Acquire), Ordering::Release);
    }

    // Unlock restores the owner to its base priority.
    let after = unsafe { (*sched::current_task()).eprio.load(Ordering::Relaxed) };
    CEIL_L_EPRIO_AFTER.store(after, Ordering::Release);

    // Reap the medium hog before this task exits, so the slab test sees the
    // original task-slot baseline.
    while !CEIL_M_DONE.load(Ordering::Acquire) {
        yield_now();
    }
    task_join(med);
    CEIL_DONE.store(true, Ordering::Release);
    task_exit();
}

/// Medium-priority CPU hog: must not run while the ceiling holder yields.
extern "C" fn ceiling_med(_arg: usize) {
    for _ in 0..CEIL_M_WORK {
        CEIL_M_PROGRESS.fetch_add(1, Ordering::Relaxed);
    }
    CEIL_M_DONE.store(true, Ordering::Release);
    task_exit();
}

// ---- RTOS self-tests -----------------------------------------------------

fn rtos_tests() -> bool {
    let sem_ok = rtos_sem_test();
    let queue_ok = rtos_queue_test();
    let sleep_ok = rtos_sleep_test();
    let timer_ok = rtos_timer_test();
    let join_ok = rtos_join_test();
    let ok = sem_ok && queue_ok && sleep_ok && timer_ok && join_ok;
    crate::println!(
        "[rtos] sem={} queue={} sleep={} timers={} join={}",
        onoff(sem_ok),
        onoff(queue_ok),
        onoff(sleep_ok),
        onoff(timer_ok),
        onoff(join_ok)
    );
    ok
}

fn onoff(b: bool) -> &'static str {
    if b {
        "ok"
    } else {
        "FAIL"
    }
}

extern "C" fn slab_task(_arg: usize) {
    task_exit();
}

const SLAB_STRESS_ITERS: usize = 32;

/// One CPU's half of the concurrent alloc/free stress: every iteration
/// spawns and joins a child on the same CPU.
extern "C" fn slab_parent(cpu: usize) {
    for _ in 0..SLAB_STRESS_ITERS {
        let t = spawn_on(cpu, "slab-child", slab_task, 0, PRIO_MED);
        task_join(t);
    }
    task_exit();
}

/// Spawn and join two rounds of short tasks. The first round may grow the
/// slab; the second must reuse those slots without touching the heap.
/// Two parents then allocate and free concurrently on both CPUs.
fn slab_test() -> bool {
    for _ in 0..8 {
        let t = task_spawn("slab-task", slab_task, 0, PRIO_MED);
        task_join(t);
    }
    let first = crate::task_slab::stats();
    let heap_first = crate::alloc::stats().0;
    let frames_first = crate::frames::stats();

    for _ in 0..8 {
        let t = task_spawn("slab-task", slab_task, 0, PRIO_MED);
        task_join(t);
    }
    let second = crate::task_slab::stats();
    let heap_second = crate::alloc::stats().0;
    let frames_second = crate::frames::stats();

    let before = crate::task_slab::stats();
    let heap_before = crate::alloc::stats().0;
    let frames_before = crate::frames::stats();
    let p0 = spawn_on(0, "slab-parent", slab_parent, 0, PRIO_MED);
    let p1 = spawn_on(1, "slab-parent", slab_parent, 1, PRIO_MED);
    task_join(p0);
    task_join(p1);
    let after = crate::task_slab::stats();
    let heap_after = crate::alloc::stats().0;
    let frames_after = crate::frames::stats();

    let ok = first.free == second.free
        && first.allocated == second.allocated
        && first.slab_bytes == second.slab_bytes
        && heap_first == heap_second
        && frames_first == frames_second
        && before.free == after.free
        && before.allocated == after.allocated
        && before.slab_bytes == after.slab_bytes
        && heap_before == heap_after
        && frames_before == frames_after;
    crate::println!(
        "[slab] free={} allocated={} slabs={} bytes={} stress_iters={} {}",
        after.free,
        after.allocated,
        after.slabs,
        after.slab_bytes,
        SLAB_STRESS_ITERS,
        onoff(ok)
    );
    ok
}

/// Counting semaphore: initial-count accounting, then two producer
/// tasks post and this task consumes through the blocking path.
fn rtos_sem_test() -> bool {
    if RTOS_SEM2.count() != 2 {
        return false;
    }
    RTOS_SEM2.wait(); // tokens available: must not block
    RTOS_SEM2.wait();
    if RTOS_SEM2.count() != 0 {
        return false;
    }

    RTOS_SEM_GOT.store(0, Ordering::Relaxed);
    task_spawn("sem-a", sem_producer, 0, PRIO_MED);
    task_spawn("sem-b", sem_producer, 1, PRIO_MED);
    for _ in 0..RTOS_SEM_WANT {
        RTOS_SEM.wait(); // blocks until a producer posts
        RTOS_SEM_GOT.fetch_add(1, Ordering::Relaxed);
    }
    RTOS_SEM_GOT.load(Ordering::Relaxed) == RTOS_SEM_WANT
}

extern "C" fn sem_producer(arg: usize) {
    for i in 0..3 {
        let mut x: u64 = ((arg as u64) << 32) | i as u64;
        for _ in 0..20_000 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        }
        core::hint::black_box(x);
        RTOS_SEM.post();
    }
    task_exit();
}

/// Bounded message queue: FIFO order plus blocking in both directions.
fn rtos_queue_test() -> bool {
    RTOS_QUEUE_BAD.store(false, Ordering::Relaxed);
    task_spawn("q-prod", queue_producer, 0, PRIO_MED);
    for i in 0..RTOS_QUEUE_MSGS {
        let got = RTOS_QUEUE.recv();
        if got != i {
            RTOS_QUEUE_BAD.store(true, Ordering::Relaxed);
        }
    }
    // All messages consumed; the producer has nothing left to send.
    !RTOS_QUEUE_BAD.load(Ordering::Relaxed) && RTOS_QUEUE.len() == 0
}

extern "C" fn queue_producer(_arg: usize) {
    for i in 0..RTOS_QUEUE_MSGS {
        RTOS_QUEUE.send(i);
    }
    task_exit();
}

/// task_sleep: the calling task blocks for N ticks and is woken by the
/// timer that armed it.
fn rtos_sleep_test() -> bool {
    let t0 = cpu::this_cpu().ticks.load(Ordering::Relaxed);
    timers::task_sleep(RTOS_SLEEP_WANT);
    let elapsed = cpu::this_cpu().ticks.load(Ordering::Relaxed) - t0;
    // One-tick granularity: elapsed must reach the wanted sleep, and a
    // healthy system wakes far sooner than 1000 ticks (10 s).
    elapsed >= RTOS_SLEEP_WANT && elapsed < 1000
}

/// Timers: cancel before expiry, stale-ID rejection, slot reuse, a chain of
/// one-shots re-armed by a low-rate refiller, and a callback that re-arms
/// itself from task context.
fn rtos_timer_test() -> bool {
    RTOS_TIMER_FIRES.store(0, Ordering::Relaxed);
    RTOS_TIMER_BAD.store(false, Ordering::Relaxed);

    // A far-future one-shot: rearm it, cancel it (it must never fire),
    // and verify its slot is reusable.
    let far = trap::rdtime() + 1000 * trap::TICK_INTERVAL;
    let id = timers::timer_start(far, timer_never, 0).expect("timer: slot");
    let near = trap::rdtime() + 500 * trap::TICK_INTERVAL;
    if !timers::timer_rearm(id, near) {
        return false;
    }
    if !timers::timer_cancel(id) {
        return false;
    }
    let id2 = timers::timer_start(far, timer_never, 0).expect("timer: slot reuse");
    // The old handle must not cancel or rearm the reused slot.
    let stale_rejected = !timers::timer_cancel(id) && !timers::timer_rearm(id, near);
    if !timers::timer_cancel(id2) || !stale_rejected {
        return false;
    }

    // Chain: one initial shot plus RTOS_TIMER_WANT-1 refills.
    let first = trap::rdtime() + trap::TICK_INTERVAL;
    timers::timer_start(first, timer_tick_cb, 0).expect("timer: slot");
    task_spawn("timer-refill", timer_refiller, 0, PRIO_LOW);

    let chain_limit = trap::rdtime() + 200 * trap::TICK_INTERVAL;
    while RTOS_TIMER_FIRES.load(Ordering::Acquire) < RTOS_TIMER_WANT
        && trap::rdtime() < chain_limit
    {
        yield_now();
    }
    let chain_ok = !RTOS_TIMER_BAD.load(Ordering::Relaxed)
        && RTOS_TIMER_FIRES.load(Ordering::Relaxed) == RTOS_TIMER_WANT;

    // Deferred callbacks run in task context and may re-arm their own timer.
    TIMER_SELF_FIRES.store(0, Ordering::Relaxed);
    TIMER_SELF_BAD.store(false, Ordering::Relaxed);
    let self_deadline = trap::rdtime() + trap::TICK_INTERVAL;
    timers::timer_start(self_deadline, timer_rearm_cb, 0).expect("timer: self-rearm");
    let self_limit = trap::rdtime() + 100 * trap::TICK_INTERVAL;
    while TIMER_SELF_FIRES.load(Ordering::Acquire) < 3 && trap::rdtime() < self_limit {
        yield_now();
    }
    let self_ok = TIMER_SELF_FIRES.load(Ordering::Acquire) == 3
        && !TIMER_SELF_BAD.load(Ordering::Acquire);

    crate::println!(
        "[timer] stale_id={} self_rearm={} {}",
        if stale_rejected { "rejected" } else { "FAIL" },
        TIMER_SELF_FIRES.load(Ordering::Relaxed),
        onoff(chain_ok && self_ok)
    );
    chain_ok && self_ok
}

fn timer_never(_slot: &timers::TimerSlot) {
    // Must never run: the timer is cancelled well before its deadline.
    RTOS_TIMER_BAD.store(true, Ordering::Relaxed);
}

fn timer_tick_cb(_slot: &timers::TimerSlot) {
    RTOS_TIMER_FIRES.fetch_add(1, Ordering::Relaxed);
}

fn timer_rearm_cb(slot: &timers::TimerSlot) {
    let n = TIMER_SELF_FIRES.fetch_add(1, Ordering::AcqRel) + 1;
    if n < 3 {
        let next = trap::rdtime() + trap::TICK_INTERVAL;
        if !timers::timer_rearm(slot.id(), next) {
            TIMER_SELF_BAD.store(true, Ordering::Release);
        }
    }
}

extern "C" fn timer_refiller(_arg: usize) {
    for _ in 1..RTOS_TIMER_WANT {
        // Wake about one tick after the previous fire, then re-arm.
        timers::task_sleep(1);
        let next = trap::rdtime() + trap::TICK_INTERVAL;
        timers::timer_start(next, timer_tick_cb, 0).expect("timer-refill: slot");
    }
    task_exit();
}

/// task_join: wait for a spawned task to exit.
fn rtos_join_test() -> bool {
    RTOS_JOIN_WORK.store(false, Ordering::Relaxed);
    let t = task_spawn("join-me", join_target, 0, PRIO_HIGH);
    task_join(t);
    RTOS_JOIN_WORK.load(Ordering::Acquire)
}

extern "C" fn join_target(_arg: usize) {
    let mut x: u64 = 0x1234_5678;
    for _ in 0..100_000 {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    }
    core::hint::black_box(x);
    RTOS_JOIN_WORK.store(true, Ordering::Release);
    task_exit(); // posts this task's join semaphore
}

/// QEMU virt has the SiFive test finisher at 0x0010_0000. On RP2350 there
/// is no finisher (0x0010_0000 is read-only flash), so just park.
pub fn exit_qemu(code: u32) -> ! {
    cpu::disable_irqs();
    let _ = code;
    #[cfg(not(rp2350))]
    {
        let value = if code == 0 {
            0x5555
        } else {
            (code << 16) | 0x3333
        };
        unsafe {
            (0x10_0000 as *mut u32).write_volatile(value);
        }
    }
    loop {
        core::hint::spin_loop();
    }
}
