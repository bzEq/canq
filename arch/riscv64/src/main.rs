//! canq: a minimal SMP RISC-V 64 kernel.
//!
//! Context switching follows Linux (`__schedule` / `context_switch` /
//! `switch_to` / `finish_task_switch`); blocking synchronization follows
//! Solaris turnstiles (FIFO/priority wait queue + direct ownership handoff
//! + priority inheritance + priority-ceiling mutexes).
//!
//! 0.7 development scope: kernel threads plus user processes/threads sharing
//! refcounted Sv39 address spaces, U-mode, a minimal ecall ABI, a sorted
//! per-mm VMA table with mmap/munmap/mprotect, batched concurrent per-mm TLB
//! shootdown, a sleepable per-mm range lock, runtime page-table reclamation,
//! a timer queue with blocking sleep, fork/wait/exit status, and
//! implementation-level Kani/runtime/Loom verification plus a seeded syscall
//! fuzzer.  The ready queue is global; tasks are pinned unless a test leaves
//! them unpinned.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]
// `Task` is an enum that derefs to `TaskData`; raw kernel task pointers are
// validated by the scheduler, so field access through them is intentional.
#![allow(dangerous_implicit_autorefs)]

extern crate alloc;

mod arch_traits;
mod asid_alloc;
mod asm;
mod console;
mod cpu;
mod devfs;
mod epoll;
mod eventfd;
mod exec;
mod frame_alloc;
mod frames;
mod fs;
mod futex;
mod irq;
mod mm;
mod oom;
mod paging;
mod paging_core;
mod ramfb;
mod vmalloc;
mod pipe;
mod panic;
mod procfs;
mod proc;
mod pty;
mod refcount;
mod sbi;
mod sched;
mod sem;
mod signal;
mod signalfd;
mod slab_kernel;
mod sync;
mod timer;
mod timerfd;
mod trace;
mod unix_socket;
mod tmpfs;
mod trap;
mod tty;
mod user;
mod vfs;
mod virtio_blk;
mod virtio_input;

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use canq_common::boot::{BootInfo, BootOps};
use cpu::MAX_CPUS;
use paging_core::{pte_pa, PteFlags};
use sched::{
    spawn_on, spawn_on_stealable, task_exit, yield_now, PRIO_HIGH, PRIO_IDLE, PRIO_LOW, PRIO_MED,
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

// Priority-ceiling mutex test state.
static CEILING: CeilingMutex<usize> = CeilingMutex::new(0, PRIO_HIGH);
static CEILING_HELD: AtomicBool = AtomicBool::new(false);
static CEILING_RELEASE: AtomicBool = AtomicBool::new(false);
static CEILING_H_TRYING: AtomicBool = AtomicBool::new(false);
static CEILING_H_DONE: AtomicBool = AtomicBool::new(false);
static CEILING_L_DONE: AtomicBool = AtomicBool::new(false);
static CEILING_L_EPRIO: AtomicU8 = AtomicU8::new(0);
static CEILING_L_WHILE: AtomicU8 = AtomicU8::new(0);
static CEILING_L_AFTER: AtomicU8 = AtomicU8::new(0);
static CEILING_VALUE: AtomicUsize = AtomicUsize::new(0);

// Nested-turnstile priority-restoration test state.
static NEST_A: Mutex<u64> = Mutex::new(0);
static NEST_B: Mutex<u64> = Mutex::new(0);
static NEST_MARK: AtomicU32 = AtomicU32::new(0);
static NEST_AFTER_B: AtomicU8 = AtomicU8::new(0);
static NEST_AFTER_A: AtomicU8 = AtomicU8::new(0);
static NEST_DONE: AtomicBool = AtomicBool::new(false);

const NEST_M_BLOCKED: u32 = 1 << 0;
const NEST_H_BLOCKED: u32 = 1 << 1;
const NEST_M_DONE: u32 = 1 << 2;
const NEST_H_DONE: u32 = 1 << 3;

// Multi-hop turnstile chain test state: H -> A (L) -> B (X).
static CHAIN_A: Mutex<u64> = Mutex::new(0);
static CHAIN_B: Mutex<u64> = Mutex::new(0);
static CHAIN_MARK: AtomicU32 = AtomicU32::new(0);
static CHAIN_X_BEFORE: AtomicU8 = AtomicU8::new(0);
static CHAIN_X_AFTER: AtomicU8 = AtomicU8::new(0);
static CHAIN_L_BEFORE: AtomicU8 = AtomicU8::new(0);
static CHAIN_L_AFTER: AtomicU8 = AtomicU8::new(0);
static CHAIN_DONE: AtomicBool = AtomicBool::new(false);
const CHAIN_L_DONE: u32 = 1 << 0;
const CHAIN_H_DONE: u32 = 1 << 1;

// Timer sleep ordering test state.
static SLEEP_DONE: AtomicUsize = AtomicUsize::new(0);
static SLEEP_SEQ: AtomicUsize = AtomicUsize::new(0);
static SLEEP_A_SEQ: AtomicUsize = AtomicUsize::new(0);
static SLEEP_B_SEQ: AtomicUsize = AtomicUsize::new(0);
static SLEEP_MANY_DONE: AtomicUsize = AtomicUsize::new(0);
static SLEEP_PROBE_WAKES: AtomicUsize = AtomicUsize::new(0);

// Global-queue test state.
const WS_TASKS: usize = 8;
const WS_PRIO: u8 = 3;
const WS_WORK: usize = 2_000_000;
static WS_GO: AtomicBool = AtomicBool::new(false);
static WS_DONE: AtomicUsize = AtomicUsize::new(0);
static WS_MASK: AtomicUsize = AtomicUsize::new(0);

// Task struct reclamation test.
const RECLAIM_BATCH: usize = 64;
const RECLAIM_ROUNDS: usize = 4;
static RECLAIM_DONE: AtomicUsize = AtomicUsize::new(0);

// TLB shootdown test state.
const SHOOT_VA: usize = 0x5000_0000;
const SHOOT2_VA: [usize; MAX_CPUS] = [
    0x5000_1000,
    0x5000_2000,
    0x5000_3000,
    0x5000_4000,
];
const SHOOT2_ROUNDS: usize = 8;
const SHOOT_FAULT_VA: usize = 0x5000_5000;
static SHOOT_GO: AtomicBool = AtomicBool::new(false);
static SHOOT_DONE: AtomicBool = AtomicBool::new(false);
static SHOOT2_DONE: AtomicUsize = AtomicUsize::new(0);
static SHOOT2_READY: AtomicUsize = AtomicUsize::new(0);
static TOUCH_MASK: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL_ALLOCATOR: crate::slab_kernel::KernelAllocator =
    crate::slab_kernel::KernelAllocator;

#[alloc_error_handler]
fn alloc_error(layout: core::alloc::Layout) -> ! {
    panic!(
        "kernel allocation failed: size={} align={}",
        layout.size(),
        layout.align()
    );
}

struct RiscvBoot {
    /// Kernel CPU index.  VF2 enters on hardware hart 1 but has no HSM, so
    /// the bring-up kernel maps it to CPU 0 and runs single-hart.
    hartid: usize,
    hw_hartid: usize,
    dtb: usize,
    info: BootInfo,
}

impl RiscvBoot {
    fn new(hartid: usize, dtb: usize) -> Self {
        let hw_hartid = hartid;
        let hartid = if cfg!(board_vf2) { 0 } else { hartid };
        assert!(hartid < MAX_CPUS, "hartid out of range");
        // U-Boot's `go` passes its argv pointer in a1, while `bootm` passes
        // the real FDT.  Only trust a1 when it actually has FDT magic;
        // otherwise fall back to visionfive2's fdt_addr_r.
        let dtb = if cfg!(board_vf2) && !crate::fs::valid_dtb(dtb) {
            0x4600_0000
        } else {
            dtb
        };
        Self {
            hartid,
            hw_hartid,
            dtb,
            info: BootInfo::new("riscv64", hartid, MAX_CPUS),
        }
    }
}

impl BootOps for RiscvBoot {
    fn info(&self) -> BootInfo {
        self.info
    }

    fn early(&mut self) {
        console::init();
        crate::println!();
        crate::println!("canq: RISC-V64 multicore kernel");
        crate::println!("canq: Linux-style context switch + Solaris-style turnstiles");
        crate::println!("canq: priority inheritance enabled");
        crate::println!(
            "canq: boot hart {} (kernel CPU {}), {MAX_CPUS} harts configured",
            self.hw_hartid,
            self.hartid
        );

        cpu::set_this_cpu(self.hartid);
        cpu::enable_fpu();
        trap::init_trap_vector();
        canq_common::cpu::self_test::<cpu::RiscvCpu>();
    }

    fn memory(&mut self) {
        // Physical memory first: task stacks are allocated from here.  The
        // DTB and an optional QEMU -initrd live in RAM; reserve both before
        // any frame can be handed out.
        frames::init();
        let initrd = crate::fs::init_from_dtb(self.dtb);
        if let Some((start, end)) = initrd {
            crate::println!(
                "canq: initrd {start:#x}..{end:#x} ({} MiB)",
                (end - start) / (1024 * 1024)
            );
            assert!(
                start >= frames::MEMORY_START && end <= frames::MEMORY_END,
                "initrd outside managed RAM; set U-Boot initrd_high to 0x48000000"
            );
            frames::reserve_phys(start, end);
        }
        crate::fs::init_index();
        crate::trace::set_enabled(crate::fs::trace_requested());
        crate::trace::set_all_probes(crate::fs::trace_all_requested());
        crate::trace::boot(crate::trace::BOOT_START, self.hartid as u64, self.dtb as u64);
        let dtb_size = crate::fs::dtb_size();
        if dtb_size != 0
            && self.dtb >= frames::MEMORY_START
            && self.dtb.saturating_add(dtb_size) <= frames::MEMORY_END
        {
            frames::reserve_phys(self.dtb, self.dtb + dtb_size);
        }
        frames::self_test();
        let (free_frames, _, reserved_frames) = frames::stats();
        crate::trace::boot(
            crate::trace::BOOT_FRAMES,
            free_frames as u64,
            reserved_frames as u64,
        );

        // Idle contexts for every hart (their stacks are the boot stacks).
        for c in 0..MAX_CPUS {
            sched::create_idle(c);
        }

        spawn_tests();
    }

    fn paging(&mut self) {
        // Build and install the Sv39 kernel address space. All kernel
        // accesses are identity mapped; text is RX, rodata R, everything
        // else RW NX.
        paging::init();
        paging::enable();
        #[cfg(board_vf2)]
        crate::println!("canq: VF2 ASIDLEN=0; full TLB flush on mm switches");
        vmalloc::init_root();
        paging::self_test();
        crate::futex::shared_key_self_test();
        crate::trace::boot(crate::trace::BOOT_PAGING, 0, 0);
    }

    fn irq(&mut self) {
        trap::init_timer();

        // The PLIC lives in device MMIO, so it is reachable only after
        // paging.
        irq::init();
        irq::init_local();
        assert!(
            console::init_rx_irq(),
            "console: UART0 RX interrupt registration failed"
        );
        crate::println!(
            "canq: UART0 RX interrupt enabled (PLIC source {})",
            console::UART0_SOURCE
        );
        crate::trace::boot(
            crate::trace::BOOT_IRQ,
            console::UART0_SOURCE as u64,
            0,
        );
    }

    fn smp(&mut self) {
        #[cfg(board_vf2)]
        {
            crate::println!("canq: VF2 OpenSBI has no HSM; running on one U74 hart");
            crate::trace::boot(crate::trace::BOOT_SMP, 1, self.hw_hartid as u64);
            irq::init_local();
            return;
        }
        #[cfg(not(board_vf2))]
        {
            // OpenSBI only entered us on the boot hart, so start the others
            // through SBI HSM; each one enters secondary_entry() in boot.S
            // and parks on KERNEL_READY until device discovery is complete.
            for h in 0..MAX_CPUS {
                if h != self.hartid {
                    let err = sbi::hart_start(h, asm::secondary_entry as usize, 0);
                    crate::println!("canq: hart {h} start -> {err}");
                }
            }
            crate::trace::boot(
                crate::trace::BOOT_SMP,
                MAX_CPUS as u64,
                self.hartid as u64,
            );
            // OpenSBI's warm init may have cleared this hart's S-mode PLIC
            // enables and SEIE while starting the others; re-arm after the
            // HSM calls.
            irq::init_local();
        }
    }

    fn devices(&mut self) {
        tmpfs::self_test();

        // The slab self-test compares per-class `in_use` snapshots.  Run it
        // on the boot hart while the APs are parked and before any task can
        // exit, so no other CPU can allocate or free a block while the
        // snapshots are taken.
        assert!(
            crate::slab_kernel::self_test(),
            "slab allocator self-test failed"
        );
        assert!(
            crate::slab_kernel::fallback_self_test(),
            "fallback allocator self-test failed"
        );
        assert!(
            crate::slab_kernel::page_self_test(),
            "page reclaim self-test failed"
        );
        crate::vmalloc::self_test();
        assert!(
            crate::slab_kernel::large_self_test(),
            "large chunk allocator self-test failed"
        );
        assert!(
            crate::slab_kernel::virtual_segment_self_test(),
            "virtual segment self-test failed"
        );
        assert!(
            crate::slab_kernel::alloc_self_test(),
            "Box/Vec allocator self-test failed"
        );
        crate::vmalloc::enable_reclaim();

        #[cfg(not(board_vf2))]
        {
            if ramfb::init() {
                crate::println!("canq: ramfb {}x{} XRGB8888", ramfb::WIDTH, ramfb::HEIGHT);
            } else {
                crate::println!("canq: no ramfb display");
            }
            let inputs = virtio_input::init();
            if inputs != 0 {
                crate::println!("canq: {inputs} virtio input device(s)");
            } else {
                crate::println!("canq: no virtio input device");
            }

            if virtio_blk::init() {
                crate::println!(
                    "canq: virtio-blk {} MiB",
                    virtio_blk::capacity_sectors() / 2048
                );
                if tmpfs::PERSIST.load_persistent() {
                    crate::println!("canq: /persist loaded from disk");
                } else {
                    crate::println!("canq: /persist disk image unusable; running volatile");
                }
            } else {
                crate::println!("canq: no virtio-blk device; /persist is volatile");
            }
            crate::trace::boot(crate::trace::BOOT_DEVICES, inputs as u64, 0);
            arch_traits::bindings();
            canq_common::arch::Console::write_bytes(
                &arch_traits::CONSOLE,
                b"canq: arch console trait ok\n",
            );
            let present = inputs.min(arch_traits::INPUTS.len());
            let input_refs: [&dyn canq_common::arch::InputDevice; 2] =
                [&arch_traits::INPUTS[0], &arch_traits::INPUTS[1]];
            let block: Option<&dyn canq_common::arch::BlockDevice> = if virtio_blk::present() {
                Some(&arch_traits::BLOCK)
            } else {
                None
            };
            let summary = canq_common::arch::summarize(
                &arch_traits::TIMER,
                block,
                &input_refs[..present],
            );
            crate::println!(
                "canq: arch devices timer={}Hz block={}MiB inputs={}",
                summary.timer_hz,
                summary.block_sectors / 2048,
                summary.inputs
            );
        }
        #[cfg(board_vf2)]
        {
            crate::println!("canq: VisionFive 2: QEMU virtio/fb devices not probed");
            crate::trace::boot(crate::trace::BOOT_DEVICES, 0, 0);
        }
    }

    fn scheduler(&mut self) -> ! {
        // Device discovery is complete: release the APs parked in
        // secondary_entry() and enter the scheduler.
        KERNEL_READY.store(true, Ordering::Release);
        crate::println!("canq: entering scheduler on hart {}", self.hartid);
        crate::trace::boot(
            crate::trace::BOOT_SCHEDULER,
            self.hartid as u64,
            0,
        );
        sched::idle_loop()
    }
}

#[no_mangle]
pub extern "C" fn rust_main(hartid: usize, dtb: usize) -> ! {
    let mut boot = RiscvBoot::new(hartid, dtb);
    canq_common::boot::run(&mut boot)
}

#[no_mangle]
pub extern "C" fn rust_secondary(hartid: usize) -> ! {
    while !KERNEL_READY.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    cpu::set_this_cpu(hartid);
    cpu::enable_fpu();
    trap::init_trap_vector();
    paging::enable();
    trap::init_timer();
    irq::init_local();
    sched::idle_loop()
}

#[cfg(board_vf2)]
extern "C" fn vf2_main(_arg: usize) {
    crate::println!(
        "canq: VF2 bootstrap task running on CPU {}",
        cpu::this_cpu().id
    );
    if crate::fs::init_requested() {
        loop {
            crate::println!("canq: VF2: starting /sbin/init");
            let status = crate::user::run_init();
            crate::println!("canq: VF2: /sbin/init exited with {status}; restarting");
            crate::tty::set_termios(crate::tty::DEFAULT);
            crate::timer::sleep_ms(250);
        }
    }
    loop {
        if crate::fs::lookup(b"bin/sh").is_some() {
            crate::println!("canq: VF2: starting interactive /bin/sh on UART0");
        } else {
            crate::println!("canq: VF2: starting built-in UART shell");
        }
        let status = crate::user::run_shell_once();
        crate::println!("canq: VF2: shell exited with status {status}; restarting");
        // A shell may leave raw termios state behind; reset the console for
        // the next login/prompt.
        crate::tty::set_termios(crate::tty::DEFAULT);
        crate::timer::sleep_ms(100);
    }
}

fn spawn_tests() {
    #[cfg(board_vf2)]
    {
        // The shell and clang spawn children, so the VF2 path needs the
        // regular reaper and async executor as well.
        spawn_on(0, "reaper", sched::reaper_main, 0, PRIO_IDLE + 1);
        exec::init();
        spawn_on(0, "vf2-main", vf2_main, 0, PRIO_MED);
        return;
    }

    // The reaper owns children whose parent exited before reaping them.
    spawn_on(0, "reaper", sched::reaper_main, 0, PRIO_IDLE + 1);
    exec::init();

    if crate::fs::fuzz_requested() {
        spawn_on(
            0,
            "fuzz-boot",
            fuzz_boot,
            crate::fs::fuzz_seed() as usize,
            PRIO_CHECKER,
        );
        return;
    }

    if crate::fs::gfx_requested() {
        spawn_on(0, "gfx-boot", gfx_boot, 0, PRIO_CHECKER);
        return;
    }

    if crate::fs::init_requested() {
        spawn_on(0, "init-boot", init_boot, 0, PRIO_CHECKER);
        return;
    }

    // Hold SHARED across yields so the workers take the turnstile blocking
    // path.  The hog stays in the worker priority band but is spawned first,
    // so FIFO selection runs it before the workers on CPU 0; the dedicated PI
    // tests below cover priority donation.
    spawn_on(0, "hog", hog, 0, PRIO_MED);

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

extern "C" fn fuzz_boot(arg: usize) {
    let seed = arg as u64;
    let status = user::run_fuzz(seed, crate::fs::fuzz_iters());
    if status == 0 {
        crate::println!("FUZZ PASSED seed={seed}");
        exit_qemu(0);
    } else {
        crate::println!("FUZZ FAILED seed={seed} status={status}");
        exit_qemu(1);
    }
}

extern "C" fn gfx_boot(_arg: usize) {
    ramfb::fill(0x0010_1820);
    let status = user::run_gfx();
    if status == 0 {
        crate::println!("ALL TESTS PASSED");
        exit_qemu(0);
    } else {
        crate::println!("GFX FAILED: status={status}");
        exit_qemu(status as u32);
    }
}

extern "C" fn init_boot(_arg: usize) {
    let status = user::run_init();
    if status == 0 {
        crate::println!("ALL TESTS PASSED");
        exit_qemu(0);
    } else {
        crate::println!("INIT FAILED: status={status}");
        exit_qemu(status as u32);
    }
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
    assert!(
        crate::vmalloc::lifecycle_self_test(),
        "VMALLOC lifecycle self-test failed"
    );
    assert!(crate::oom::policy_self_test(), "OOM policy self-test failed");

    let value = *SHARED.lock();
    let blocked = SHARED.blocked_count();
    let (free_frames, allocated_frames, reserved_frames) = frames::stats();
    crate::println!("[test] counter={value} expected={EXPECTED} turnstile_blocks={blocked}");

    // ---- global ready queue: every online CPU pulls from the same queue ----
    WS_GO.store(false, Ordering::Relaxed);
    WS_DONE.store(0, Ordering::Relaxed);
    WS_MASK.store(0, Ordering::Relaxed);
    for i in 0..WS_TASKS {
        spawn_on_stealable(0, "ws-worker", ws_worker, i, WS_PRIO);
    }
    WS_GO.store(true, Ordering::Release);
    let ws_all = (1usize << WS_TASKS) - 1;
    while WS_DONE.load(Ordering::Acquire) != ws_all {
        yield_now();
    }
    let ws_cpus = WS_MASK.load(Ordering::Acquire);
    let ws_ok = ws_cpus.count_ones() >= 2;
    crate::println!(
        "[test] global queue: cpus={ws_cpus:#x} {}",
        if ws_ok { "ok" } else { "FAILED" }
    );

    // ---- Task struct reclamation: repeated spawn/exit must reuse blocks ----
    let task_size = core::mem::size_of::<sched::Task>();
    let task_align = core::mem::align_of::<sched::Task>();

    // Let tasks left over from the earlier tests finish reaping so the
    // baseline is stable.  A system task that allocates a Task block in the
    // middle of the measurement would make the chunk count noisy.
    let mut last_freed = sched::task_reclaimed_count();
    let mut stable = 0;
    let mut spins = 0;
    while stable < 1000 {
        yield_now();
        let now = sched::task_reclaimed_count();
        if now == last_freed {
            stable += 1;
        } else {
            last_freed = now;
            stable = 0;
        }
        spins += 1;
        assert!(spins < 1_000_000, "task reclamation drain stalled");
    }

    let reclaim_before = sched::task_reclaimed_count();
    let task_in_use_before = crate::slab_kernel::in_use_for(task_size, task_align);
    RECLAIM_DONE.store(0, Ordering::Relaxed);
    let mut chunks_after_first = 0;
    let mut chunks_last = 0;
    let mut round = 0;
    while round < RECLAIM_ROUNDS {
        let mut n = 0;
        while n < RECLAIM_BATCH {
            spawn_on(0, "reclaim", reclaim_worker, 0, PRIO_MED);
            n += 1;
        }
        let done_target = (round + 1) * RECLAIM_BATCH;
        let freed_target = reclaim_before + done_target;
        let mut spins = 0;
        while RECLAIM_DONE.load(Ordering::Acquire) < done_target {
            yield_now();
            spins += 1;
            assert!(spins < 1_000_000, "task reclamation stalled (done)");
        }
        while sched::task_reclaimed_count() < freed_target
            || crate::slab_kernel::in_use_for(task_size, task_align) > task_in_use_before
        {
            yield_now();
            spins += 1;
            assert!(spins < 1_000_000, "task reclamation stalled (free)");
        }
        chunks_last = crate::slab_kernel::chunks_for(task_size, task_align);
        if round == 0 {
            chunks_after_first = chunks_last;
        }
        round += 1;
    }
    let task_in_use_after = crate::slab_kernel::in_use_for(task_size, task_align);
    // `chunks` is the high-water mark for concurrent Task structs; it may
    // grow once if the final batches overlap a leftover task, but live
    // blocks must return to the baseline.  The free counter proves the
    // structs were returned to the slab rather than leaked.
    let reclaim_ok = task_in_use_after <= task_in_use_before
        && sched::task_reclaimed_count() >= reclaim_before + RECLAIM_BATCH * RECLAIM_ROUNDS;
    crate::println!(
        "[test] task reclaim: freed={} in_use={}->{} chunks={}->{} done={} {}",
        sched::task_reclaimed_count().saturating_sub(reclaim_before),
        task_in_use_before,
        task_in_use_after,
        chunks_after_first,
        chunks_last,
        RECLAIM_DONE.load(Ordering::Acquire),
        if reclaim_ok { "ok" } else { "FAILED" }
    );

    crate::println!(
        "[test] frames: free={free_frames} allocated={allocated_frames} reserved={reserved_frames}"
    );

    // ---- TLB shootdown scenario (all online harts) ----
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

    // ---- four concurrent kernel shootdowns, one per hart ----
    paging::reset_max_concurrent_shootdowns();
    let all_harts = if MAX_CPUS >= 4 {
        0xf
    } else {
        (1usize << MAX_CPUS) - 1
    };
    let mut total_requests = 0;
    for _ in 0..SHOOT2_ROUNDS {
        let mut pages = [const { None }; MAX_CPUS];
        for (hart, &va) in SHOOT2_VA.iter().enumerate() {
            let frame = frames::alloc_frame().expect("shoot2: frame");
            paging::map_page(va, frame.address(), PteFlags::kernel_rw()).expect("shoot2: map");
            pages[hart] = Some(frame);
        }
        paging::flush_tlb();

        SHOOT2_DONE.store(0, Ordering::Relaxed);
        SHOOT2_READY.store(0, Ordering::Relaxed);
        let requests_before = paging::shootdown_requests();
        // Create every worker before any of them can run: a worker on this
        // CPU must not win a timer preemption and spin at the barrier while
        // the remaining workers have not been spawned yet.
        let flags = cpu::irq_save();
        for (hart, &va) in SHOOT2_VA.iter().enumerate() {
            spawn_on(hart, "shoot", shoot_worker, va, PRIO_HIGH);
        }
        cpu::irq_restore(flags);
        while SHOOT2_DONE.load(Ordering::Acquire) & all_harts != all_harts {
            yield_now();
        }
        let requests = paging::shootdown_requests() - requests_before;
        assert!(
            requests >= MAX_CPUS,
            "expected one shootdown request per hart"
        );
        total_requests += requests;
        for frame in pages.iter().flatten() {
            frames::free_frame(*frame).expect("shoot2: free frame");
        }
    }
    assert!(
        total_requests >= MAX_CPUS * SHOOT2_ROUNDS,
        "not enough concurrent shootdown requests"
    );
    let max_active = paging::max_concurrent_shootdowns();
    assert!(
        max_active >= MAX_CPUS,
        "shootdown requests did not overlap (max {max_active})"
    );
    crate::println!(
        "[paging] concurrent shootdowns ok: {total_requests} requests in {SHOOT2_ROUNDS} rounds, max {max_active} in flight"
    );

    // ---- shootdown IPI fault injection: lost and duplicate delivery ----
    shootdown_fault_test();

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

    // ---- priority-ceiling mutex: the holder runs at the ceiling ----
    CEILING_HELD.store(false, Ordering::Relaxed);
    CEILING_RELEASE.store(false, Ordering::Relaxed);
    CEILING_H_TRYING.store(false, Ordering::Relaxed);
    CEILING_H_DONE.store(false, Ordering::Relaxed);
    CEILING_L_DONE.store(false, Ordering::Relaxed);
    CEILING_L_EPRIO.store(0, Ordering::Relaxed);
    CEILING_L_WHILE.store(0, Ordering::Relaxed);
    CEILING_L_AFTER.store(0, Ordering::Relaxed);
    CEILING_VALUE.store(0, Ordering::Relaxed);
    let blocked_before = CEILING.blocked_count();
    spawn_on(0, "ceiling-low", ceiling_low, 0, PRIO_LOW);
    while !CEILING_HELD.load(Ordering::Acquire) {
        yield_now();
    }
    let ceiling_held = CEILING_L_EPRIO.load(Ordering::Relaxed);
    spawn_on(0, "ceiling-high", ceiling_high, 0, PRIO_HIGH);
    while CEILING.blocked_count() == blocked_before
        && !CEILING_H_DONE.load(Ordering::Acquire)
    {
        yield_now();
    }
    let ceiling_blocked = CEILING.blocked_count() > blocked_before;
    CEILING_RELEASE.store(true, Ordering::Release);
    while !CEILING_H_DONE.load(Ordering::Acquire) || !CEILING_L_DONE.load(Ordering::Acquire) {
        yield_now();
    }
    let ceiling_while = CEILING_L_WHILE.load(Ordering::Relaxed);
    let ceiling_after = CEILING_L_AFTER.load(Ordering::Relaxed);
    let ceiling_value = CEILING_VALUE.load(Ordering::Relaxed);
    let ceiling_ok = ceiling_held == PRIO_HIGH
        && ceiling_blocked
        && ceiling_while == PRIO_HIGH
        && ceiling_after == PRIO_LOW
        && ceiling_value == 2;
    crate::println!(
        "[test] ceiling: held={ceiling_held} (want {PRIO_HIGH}), blocked={ceiling_blocked}, while={ceiling_while}, after={ceiling_after} (want {PRIO_LOW}), value={ceiling_value} {}",
        if ceiling_ok { "ok" } else { "FAILED" }
    );

    // ---- nested turnstiles: releasing one lock must not drop priority ----
    turnstile_nested_test();

    // ---- multi-hop donation: H -> A(L) -> B(X) ----
    turnstile_chain_test();

    // ---- timer queue: shorter sleep wakes first ----
    SLEEP_DONE.store(0, Ordering::Relaxed);
    SLEEP_SEQ.store(0, Ordering::Relaxed);
    SLEEP_A_SEQ.store(0, Ordering::Relaxed);
    SLEEP_B_SEQ.store(0, Ordering::Relaxed);
    spawn_on(1, "sleep-a", sleep_worker, 0, PRIO_HIGH);
    spawn_on(2, "sleep-b", sleep_worker, 1, PRIO_HIGH);
    while SLEEP_DONE.load(Ordering::Acquire) & 0b11 != 0b11 {
        yield_now();
    }
    let a_seq = SLEEP_A_SEQ.load(Ordering::Acquire);
    let b_seq = SLEEP_B_SEQ.load(Ordering::Acquire);
    assert!(a_seq != 0 && b_seq != 0, "timer sleep lost a wakeup");
    assert!(a_seq < b_seq, "short sleep did not wake first");
    assert_eq!(timer::pending(), 0, "timer queue not empty after sleep");
    crate::println!("[test] timer: short sleep woke first (seq {a_seq} < {b_seq})");

    SLEEP_MANY_DONE.store(0, Ordering::Relaxed);
    for i in 0..8 {
        spawn_on(1 + (i & 1), "sleep-many", sleep_many_worker, i, PRIO_HIGH);
    }
    let many_mask = (1usize << 8) - 1;
    while SLEEP_MANY_DONE.load(Ordering::Acquire) & many_mask != many_mask {
        yield_now();
    }
    assert_eq!(timer::pending(), 0, "timer queue not empty after stress");
    crate::println!("[test] timer: 8 concurrent sleepers woke, queue empty");

    // ---- timer: an early tick must not pop; a duplicated tick wakes once ----
    SLEEP_PROBE_WAKES.store(0, Ordering::Relaxed);
    spawn_on(1, "timer-probe", timer_probe_worker, 0, PRIO_HIGH);
    while timer::pending() == 0 {
        yield_now();
    }
    assert_eq!(timer::pending(), 1, "timer probe did not arm exactly one timer");
    cpu::disable_irqs();
    timer::handle_expired(trap::rdtime());
    assert_eq!(
        timer::pending(),
        1,
        "early timer tick popped a future deadline"
    );
    timer::handle_expired(u64::MAX);
    timer::handle_expired(u64::MAX);
    cpu::enable_irqs();
    while SLEEP_PROBE_WAKES.load(Ordering::Acquire) == 0 {
        yield_now();
    }
    assert_eq!(
        SLEEP_PROBE_WAKES.load(Ordering::Acquire),
        1,
        "duplicate timer expiry woke the task more than once"
    );
    assert_eq!(timer::pending(), 0, "timer queue not empty after probe");
    crate::println!("[test] timer: early expiry ignored, duplicate expiry woke once");
    let timer_ids_ok = timer::tests();

    // ---- interrupt controller, top halves and async bottom halves ----
    let plic_ok = irq::tests();
    let exec_ok = exec::tests();
    let irq_ok = plic_ok && exec_ok;

    // ---- user mode, address spaces, syscalls, per-mm shootdown ----
    user::run_tests();

    // Optional interactive shell, requested by the QEMU bootargs.
    if crate::fs::shell_requested() {
        user::run_shell();
    }

    if crate::fs::trace_requested() {
        crate::trace::dump();
    }

    if value == EXPECTED
        && blocked > 0
        && pi_ok
        && ceiling_ok
        && ws_ok
        && reclaim_ok
        && irq_ok
        && timer_ids_ok
    {
        crate::println!("ALL TESTS PASSED");
        exit_qemu(0);
    } else {
        crate::println!(
            "TEST FAILED: value={value} expected={EXPECTED} blocked={blocked} pi_ok={pi_ok} ceiling_ok={ceiling_ok} ws_ok={ws_ok} reclaim_ok={reclaim_ok} irq_ok={irq_ok} timer_ids_ok={timer_ids_ok}"
        );
        exit_qemu(1);
    }
}

/// Low-priority lock holder in the nested-turnstile test.
extern "C" fn nest_low(_arg: usize) {
    let a = NEST_A.lock();
    let b = NEST_B.lock();

    // M blocks on B (donating PRIO_MED) while L still holds A.
    spawn_on(0, "nest-m", nest_med, 0, PRIO_MED);
    yield_now();
    while unsafe { (*sched::current_task()).eprio() } < PRIO_MED {
        yield_now();
    }

    // H blocks on A (donating PRIO_HIGH).
    spawn_on(0, "nest-h", nest_high, 0, PRIO_HIGH);
    yield_now();
    while unsafe { (*sched::current_task()).eprio() } < PRIO_HIGH {
        yield_now();
    }
    unsafe { sched::check_pi(sched::current_task()) };

    // Releasing B must not lower L below H's donation on A.
    drop(b);
    let after_b = unsafe { (*sched::current_task()).eprio() };
    NEST_AFTER_B.store(after_b, Ordering::Release);
    unsafe { sched::check_pi(sched::current_task()) };

    // Releasing the last contended lock drops L back to its base priority.
    drop(a);
    let after_a = unsafe { (*sched::current_task()).eprio() };
    NEST_AFTER_A.store(after_a, Ordering::Release);
    unsafe { sched::check_pi(sched::current_task()) };

    while NEST_MARK.load(Ordering::Acquire) & (NEST_M_DONE | NEST_H_DONE)
        != (NEST_M_DONE | NEST_H_DONE)
    {
        yield_now();
    }
    NEST_DONE.store(true, Ordering::Release);
    task_exit();
}

/// Medium waiter in the nested-turnstile test (blocks on B).
extern "C" fn nest_med(_arg: usize) {
    NEST_MARK.fetch_or(NEST_M_BLOCKED, Ordering::Release);
    {
        let mut b = NEST_B.lock();
        *b += 1;
    }
    NEST_MARK.fetch_or(NEST_M_DONE, Ordering::Release);
    task_exit();
}

/// High waiter in the nested-turnstile test (blocks on A).
extern "C" fn nest_high(_arg: usize) {
    NEST_MARK.fetch_or(NEST_H_BLOCKED, Ordering::Release);
    {
        let mut a = NEST_A.lock();
        *a += 1;
    }
    NEST_MARK.fetch_or(NEST_H_DONE, Ordering::Release);
    task_exit();
}

/// Verify that releasing one of two contended turnstiles preserves the
/// priority inherited from the other, and that the last release restores
/// the base priority.
fn turnstile_nested_test() {
    NEST_MARK.store(0, Ordering::Relaxed);
    NEST_AFTER_B.store(0, Ordering::Relaxed);
    NEST_AFTER_A.store(0, Ordering::Relaxed);
    NEST_DONE.store(false, Ordering::Relaxed);

    spawn_on(0, "nest-low", nest_low, 0, PRIO_LOW);
    while !NEST_DONE.load(Ordering::Acquire) {
        yield_now();
    }

    let after_b = NEST_AFTER_B.load(Ordering::Acquire);
    let after_a = NEST_AFTER_A.load(Ordering::Acquire);
    assert_eq!(
        after_b, PRIO_HIGH,
        "releasing one turnstile dropped the other's inherited priority"
    );
    assert_eq!(
        after_a, PRIO_LOW,
        "last turnstile release did not restore the base priority"
    );
    assert_eq!(
        NEST_MARK.load(Ordering::Acquire) & (NEST_M_DONE | NEST_H_DONE),
        NEST_M_DONE | NEST_H_DONE,
        "nested turnstile waiters did not finish"
    );
    crate::println!(
        "[test] turnstile: nested release kept eprio={after_b}, final eprio={after_a}"
    );
}

/// Low-priority tail of the multi-hop chain: X holds B.
extern "C" fn chain_x(_arg: usize) {
    let b = CHAIN_B.lock();

    // L blocks on B while holding A, donating PRIO_MED to X.
    spawn_on(0, "chain-l", chain_l, 0, PRIO_MED);
    yield_now();
    while unsafe { (*sched::current_task()).eprio() } < PRIO_MED {
        yield_now();
    }

    // H blocks on A, donating PRIO_HIGH through L to X.
    spawn_on(0, "chain-h", chain_h, 0, PRIO_HIGH);
    yield_now();
    while unsafe { (*sched::current_task()).eprio() } < PRIO_HIGH {
        yield_now();
    }
    CHAIN_X_BEFORE.store(unsafe { (*sched::current_task()).eprio() }, Ordering::Release);
    unsafe { sched::check_pi(sched::current_task()) };

    // Hand B to L; X no longer owns a contended lock.
    drop(b);
    CHAIN_X_AFTER.store(unsafe { (*sched::current_task()).eprio() }, Ordering::Release);
    unsafe { sched::check_pi(sched::current_task()) };

    while CHAIN_MARK.load(Ordering::Acquire) & (CHAIN_L_DONE | CHAIN_H_DONE)
        != (CHAIN_L_DONE | CHAIN_H_DONE)
    {
        yield_now();
    }
    CHAIN_DONE.store(true, Ordering::Release);
    task_exit();
}

/// Middle of the chain: L owns A and blocks on X's B.
extern "C" fn chain_l(_arg: usize) {
    let a = CHAIN_A.lock();
    {
        let mut b = CHAIN_B.lock();
        *b += 1;
        CHAIN_L_BEFORE.store(unsafe { (*sched::current_task()).eprio() }, Ordering::Release);
        unsafe { sched::check_pi(sched::current_task()) };

        // H waits on A; releasing A must leave L at its base priority
        // because it still owns B (which has no waiters).
        drop(a);
        CHAIN_L_AFTER.store(unsafe { (*sched::current_task()).eprio() }, Ordering::Release);
        unsafe { sched::check_pi(sched::current_task()) };
    }
    CHAIN_MARK.fetch_or(CHAIN_L_DONE, Ordering::Release);
    task_exit();
}

/// Head of the chain: H blocks on A.
extern "C" fn chain_h(_arg: usize) {
    {
        let mut a = CHAIN_A.lock();
        *a += 1;
    }
    CHAIN_MARK.fetch_or(CHAIN_H_DONE, Ordering::Release);
    task_exit();
}

/// Verify two-hop priority propagation and unstaged restoration.
fn turnstile_chain_test() {
    CHAIN_MARK.store(0, Ordering::Relaxed);
    CHAIN_X_BEFORE.store(0, Ordering::Relaxed);
    CHAIN_X_AFTER.store(0, Ordering::Relaxed);
    CHAIN_L_BEFORE.store(0, Ordering::Relaxed);
    CHAIN_L_AFTER.store(0, Ordering::Relaxed);
    CHAIN_DONE.store(false, Ordering::Relaxed);

    spawn_on(0, "chain-x", chain_x, 0, PRIO_LOW);
    while !CHAIN_DONE.load(Ordering::Acquire) {
        yield_now();
    }

    let x_before = CHAIN_X_BEFORE.load(Ordering::Acquire);
    let x_after = CHAIN_X_AFTER.load(Ordering::Acquire);
    let l_before = CHAIN_L_BEFORE.load(Ordering::Acquire);
    let l_after = CHAIN_L_AFTER.load(Ordering::Acquire);
    assert_eq!(
        x_before, PRIO_HIGH,
        "two-hop donation did not reach the tail owner"
    );
    assert_eq!(
        x_after, PRIO_LOW,
        "tail owner did not restore its base priority"
    );
    assert_eq!(
        l_before, PRIO_HIGH,
        "middle owner lost the head waiter's donation"
    );
    assert_eq!(
        l_after, PRIO_MED,
        "middle owner did not restore after releasing A"
    );
    crate::println!(
        "[test] turnstile: chain X={x_before}->{x_after}, L={l_before}->{l_after}"
    );
}

/// One unpinned task for the global-queue test.
extern "C" fn ws_worker(arg: usize) {
    while !WS_GO.load(Ordering::Acquire) {
        yield_now();
    }
    let cpu = cpu::this_cpu().id as usize;
    WS_MASK.fetch_or(1usize << cpu, Ordering::Release);
    let mut x = arg as u64 ^ 0x9e37_79b9_7f4a_7c15;
    for _ in 0..WS_WORK {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
    }
    core::hint::black_box(x);
    WS_DONE.fetch_or(1usize << arg, Ordering::Release);
    task_exit();
}

/// One short-lived kernel task for the Task reclamation test.
extern "C" fn reclaim_worker(_arg: usize) {
    RECLAIM_DONE.fetch_add(1, Ordering::Release);
    task_exit();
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
    let eprio = unsafe { (*sched::current_task()).eprio() };
    PI_L_EPRIO.store(eprio, Ordering::Relaxed);

    *g += 100;
    drop(g); // unlock: hand off to H and restore L's priority

    // The lock is released, so the inherited priority must be gone.
    let eprio_after = unsafe { (*sched::current_task()).eprio() };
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

/// Low-priority holder in the priority-ceiling test.
extern "C" fn ceiling_low(_arg: usize) {
    let mut value = CEILING.lock();
    *value += 1;
    let held = unsafe { (*sched::current_task()).eprio() };
    CEILING_L_EPRIO.store(held, Ordering::Release);
    unsafe { sched::check_pi(sched::current_task()) };
    CEILING_HELD.store(true, Ordering::Release);

    // Sleep while holding the ceiling mutex so the checker can spawn the
    // high-priority waiter and observe it blocking; the owner runs at the
    // ceiling whenever it wakes.
    while !CEILING_RELEASE.load(Ordering::Acquire) {
        timer::sleep_ms(10);
    }
    let while_held = unsafe { (*sched::current_task()).eprio() };
    CEILING_L_WHILE.store(while_held, Ordering::Release);

    drop(value);
    let after = unsafe { (*sched::current_task()).eprio() };
    CEILING_L_AFTER.store(after, Ordering::Release);
    CEILING_L_DONE.store(true, Ordering::Release);
    task_exit();
}

/// High-priority waiter in the priority-ceiling test.
extern "C" fn ceiling_high(_arg: usize) {
    CEILING_H_TRYING.store(true, Ordering::Release);
    let mut value = CEILING.lock();
    *value += 1;
    CEILING_VALUE.store(*value, Ordering::Release);
    drop(value);
    CEILING_H_DONE.store(true, Ordering::Release);
    task_exit();
}

/// Inject a lost and a duplicated shootdown IPI.  Both must complete with
/// every target acknowledging exactly once; the lost IPI must exercise the
/// bounded retry path.
fn shootdown_fault_test() {
    let frame = frames::alloc_frame().expect("shoot-fault: frame");
    let mut round = 0;
    while round < 3 {
        paging::map_page(SHOOT_FAULT_VA, frame.address(), PteFlags::kernel_rw())
            .expect("shoot-fault: map");
        paging::flush_tlb();
        let retries_before = paging::shootdown_retries();
        match round {
            0 => paging::set_ipi_fault(paging::IpiFault::DropFirst),
            1 => paging::set_ipi_fault(paging::IpiFault::DuplicateFirst),
            _ => paging::set_ipi_fault(paging::IpiFault::None),
        }
        let old = paging::unmap_page(SHOOT_FAULT_VA).expect("shoot-fault: unmap");
        assert_eq!(pte_pa(old), frame.address());
        paging::check_idle_slots();
        if round == 0 {
            assert!(
                paging::shootdown_retries() > retries_before,
                "lost IPI did not trigger a retry"
            );
        }
        round += 1;
    }
    frames::free_frame(frame).expect("shoot-fault: free frame");
    crate::println!("[paging] IPI faults: lost IPI retried, duplicate ignored");
}

/// Sleep for 20 ms (arg 0) or 100 ms (arg 1), then record wake order.
extern "C" fn sleep_worker(arg: usize) {
    let ms = if arg == 0 { 20 } else { 100 };
    timer::sleep_ms(ms);
    let seq = SLEEP_SEQ.fetch_add(1, Ordering::Release) + 1;
    if arg == 0 {
        SLEEP_A_SEQ.store(seq, Ordering::Release);
    } else {
        SLEEP_B_SEQ.store(seq, Ordering::Release);
    }
    SLEEP_DONE.fetch_or(1usize << arg, Ordering::Release);
    task_exit();
}

/// One of eight concurrent sleepers with staggered deadlines.
extern "C" fn sleep_many_worker(arg: usize) {
    let ms = 10 + ((arg as u64 * 13) % 70);
    timer::sleep_ms(ms);
    SLEEP_MANY_DONE.fetch_or(1usize << arg, Ordering::Release);
    task_exit();
}

/// Single sleeper used to test early and duplicated timer expiry.
extern "C" fn timer_probe_worker(_arg: usize) {
    timer::sleep_ms(1000);
    SLEEP_PROBE_WAKES.fetch_add(1, Ordering::Release);
    task_exit();
}

/// Unmap one kernel page from a non-boot hart for the concurrent-shootdown
/// test.
extern "C" fn shoot_worker(va: usize) {
    let bit = 1usize << cpu::this_cpu().id;
    SHOOT2_READY.fetch_or(bit, Ordering::Release);
    let all = (1usize << MAX_CPUS) - 1;
    while SHOOT2_READY.load(Ordering::Acquire) & all != all {
        core::hint::spin_loop();
    }
    paging::unmap_page(va).expect("shoot2: unmap");
    SHOOT2_DONE.fetch_or(bit, Ordering::Release);
    task_exit();
}

/// Touch a mapping on a remote CPU, then wait for the shootdown test.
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

/// QEMU virt has the SiFive test finisher at 0x0010_0000.
pub fn exit_qemu(code: u32) -> ! {
    cpu::disable_irqs();
    #[cfg(board_vf2)]
    {
        crate::println!("canq: VF2 test exit code {code}");
        loop {
            cpu::wfi();
        }
    }
    #[cfg(not(board_vf2))]
    {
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
}
