//! Minimal user program for Canq.
//!
//! The kernel passes a mode in a0:
//!   0 - normal test: syscalls, stack, .bss, and bad-pointer handling
//!   1 - write to a kernel address; the kernel must kill this task
//!   2 - touch a kernel-provided scratch page, then wait for the kernel to
//!       unmap it; the next access must fault after the TLB shootdown
//!
//! Everything is linked at 4 GiB (see user.ld), inside the user window that
//! the kernel owns in root page-table entry 4.

#![no_std]
#![no_main]

use core::arch::asm;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

const SYS_WRITE: usize = 1;
const SYS_EXIT: usize = 2;
const SYS_YIELD: usize = 3;
const SYS_GETPID: usize = 4;
const SYS_TOUCHED: usize = 5;
const SYS_MMAP: usize = 6;
const SYS_MUNMAP: usize = 7;
const SYS_CLONE: usize = 8;
const SYS_SLEEP: usize = 9;
const SYS_FORK: usize = 10;
const SYS_WAIT: usize = 11;
const SYS_MPROTECT: usize = 12;
const SYS_WAITPID: usize = 13;
const SYS_EXECVE: usize = 14;
const SYS_READ: usize = 15;
const SYS_OPENAT: usize = 16;
const SYS_CLOSE: usize = 19;
const SYS_LSEEK: usize = 20;

const MODE_FUZZ: usize = 6;
const MODE_MPROTECT: usize = 7;
const MODE_MPROTECT_FAULT: usize = 8;
const MODE_WAITPID: usize = 9;
const MODE_ORPHAN: usize = 10;
const MODE_EXEC: usize = 11;
const MODE_FPU: usize = 12;
const MODE_FS: usize = 13;
const MODE_MUSL: usize = 14;
const MODE_MUSL_DYN: usize = 15;
const MODE_MUSL_SHARED: usize = 16;
const MODE_CLANG: usize = 17;
const MODE_CLANG_COMPILE: usize = 18;
const MODE_CLANG_LINK: usize = 19;
const MODE_CLANG_RUN: usize = 20;
const MODE_SHELL: usize = 21;
const MODE_SHELL_INTERACTIVE: usize = 22;
const MODE_LINUX_THREAD: usize = 23;
const MODE_PERSIST: usize = 24;
const MODE_GFX: usize = 26;
const MODE_INIT: usize = 25;

const WNOHANG: usize = 1;

const O_WRONLY: usize = 1;
const O_RDWR: usize = 2;
const O_CREAT: usize = 0x40;
const O_TRUNC: usize = 0x200;

const PROT_READ: usize = 1;
const PROT_WRITE: usize = 2;
const PROT_EXEC: usize = 4;
const PAGE_SIZE: usize = 4096;

/// Must match `mm::USER_SCRATCH_VA` in the kernel.
const SCRATCH_VA: usize = 0x1_00a0_0000;
const SCRATCH_MAGIC: u64 = 0x4341_4e51_544c_4231; // "CANQTLB1"

static mut BSS: [u64; 16] = [0; 16];
static DATA: AtomicU64 = AtomicU64::new(0xC0FF_EE00_1234_5678);

// Shared by the main thread and the clone()d helper thread.
static THREAD_TOUCHED: AtomicUsize = AtomicUsize::new(0);
static THREAD_GO: AtomicUsize = AtomicUsize::new(0);
static THREAD_READY_MAIN: AtomicUsize = AtomicUsize::new(0);
static THREAD_READY_HELPER: AtomicUsize = AtomicUsize::new(0);
static THREAD_B_VA: AtomicUsize = AtomicUsize::new(0);
static THREAD_EXIT_DONE: AtomicUsize = AtomicUsize::new(0);

// Linux CLONE_THREAD/futex test state.
static LT_WORD: AtomicU32 = AtomicU32::new(0);
static LT_START: AtomicU32 = AtomicU32::new(0);
static LT_GO: AtomicU32 = AtomicU32::new(0);
static LT_PTID: AtomicI32 = AtomicI32::new(0);
static LT_CTID: AtomicI32 = AtomicI32::new(0);
static LT_CHILD_TID: AtomicI32 = AtomicI32::new(0);
static LT_CHILD_PID: AtomicI32 = AtomicI32::new(0);
static LT_TIMEOUT: [i64; 2] = [0, 5_000_000];
static LT_SLEEP_READY: AtomicU32 = AtomicU32::new(0);
static LT_SLEEP_WORD: AtomicU32 = AtomicU32::new(0);
static LT_SLEEP_PTID: AtomicI32 = AtomicI32::new(0);

core::arch::global_asm!(
    r#"
    .section .text
    .global linux_thread_start
linux_thread_start:
    addi a1, a1, -16
    sd a5, 0(a1)
    sd a6, 8(a1)
    li a7, 220
    ecall
    beqz a0, 3f
    ret
3:
    ld a1, 0(sp)
    ld a0, 8(sp)
    jalr a1
    li a7, 93
    ecall
"#
);

extern "C" {
    fn linux_thread_start(
        flags: usize,
        stack: usize,
        parent_tid: *mut i32,
        tls: usize,
        child_tid: *mut i32,
        func: extern "C" fn(usize) -> !,
        arg: usize,
    ) -> isize;
}

core::arch::global_asm!(
    r#"
    .section .text
    .global t0_ecall_preserved
    t0_ecall_preserved:
        li t0, 0x5a5a
        li a7, 4
        li a0, 0
        ecall
        li a0, 0
        li t1, 0x5a5a
        bne t0, t1, 1f
        li a0, 1
    1:
        ret

    .global tp_ecall_preserved
    tp_ecall_preserved:
        li tp, 0x1234
        li a7, 4
        li a0, 0
        ecall
        li a0, 0
        li t1, 0x1234
        bne tp, t1, 1f
        li a0, 1
    1:
        li tp, 0
        ret
    "#
);

extern "C" {
    /// Returns 1 if t0 survived an ecall round-trip.
    fn t0_ecall_preserved() -> usize;
    /// Returns 1 if tp survived an ecall round-trip.
    fn tp_ecall_preserved() -> usize;
}

fn syscall3(n: usize, a0: usize, a1: usize, a2: usize) -> isize {
    let ret: usize;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a7") n,
            options(nostack),
        );
    }
    ret as isize
}

fn syscall6(
    n: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let ret: usize;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") a4,
            in("a5") a5,
            in("a7") n,
            options(nostack),
        );
    }
    ret as isize
}

fn syscall4(n: usize, a0: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let ret: usize;
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a0 => ret,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a7") n,
            options(nostack),
        );
    }
    ret as isize
}

fn write(bytes: &[u8]) -> isize {
    syscall3(SYS_WRITE, bytes.as_ptr() as usize, bytes.len(), 0)
}

fn exit(code: usize) -> ! {
    let _ = syscall3(SYS_EXIT, code, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn getpid() -> isize {
    syscall3(SYS_GETPID, 0, 0, 0)
}

fn yield_now() {
    let _ = syscall3(SYS_YIELD, 0, 0, 0);
}

fn touched() {
    let _ = syscall3(SYS_TOUCHED, 0, 0, 0);
}

fn mmap(len: usize, prot: usize) -> isize {
    syscall3(SYS_MMAP, len, prot, 0)
}

fn mmap_shared(len: usize, prot: usize, fd: isize) -> isize {
    syscall6(222, 0, len, prot, 1, fd as usize, 0)
}

fn munmap(addr: usize, len: usize) -> isize {
    syscall3(SYS_MUNMAP, addr, len, 0)
}

fn mprotect(addr: usize, len: usize, prot: usize) -> isize {
    syscall3(SYS_MPROTECT, addr, len, prot)
}

fn clone(entry: usize, stack: usize, arg: usize, cpu: usize) -> isize {
    syscall4(SYS_CLONE, entry, stack, arg, cpu)
}

fn sleep(ms: usize) -> isize {
    syscall3(SYS_SLEEP, ms, 0, 0)
}

fn fork() -> isize {
    syscall3(SYS_FORK, 0, 0, 0)
}

fn wait(pid: isize) -> isize {
    syscall3(SYS_WAIT, pid as usize, 0, 0)
}

fn waitpid(pid: isize, status: *mut u32, options: usize) -> isize {
    syscall3(SYS_WAITPID, pid as usize, status as usize, options)
}

fn openat(path: &[u8], flags: usize) -> isize {
    syscall3(SYS_OPENAT, 0, path.as_ptr() as usize, flags)
}

fn mkdirat(path: &[u8], mode: usize) -> isize {
    syscall3(34, (-100isize) as usize, path.as_ptr() as usize, mode)
}

fn ioctl(fd: isize, request: usize, arg: usize) -> isize {
    syscall3(29, fd as usize, request, arg)
}

fn write_fd(fd: isize, buf: &[u8]) -> isize {
    syscall3(64, fd as usize, buf.as_ptr() as usize, buf.len())
}

fn read_fd(fd: isize, buf: &mut [u8]) -> isize {
    syscall3(SYS_READ, fd as usize, buf.as_mut_ptr() as usize, buf.len())
}

fn close_fd(fd: isize) -> isize {
    syscall3(SYS_CLOSE, fd as usize, 0, 0)
}

fn lseek_fd(fd: isize, offset: usize, whence: usize) -> isize {
    syscall3(SYS_LSEEK, fd as usize, offset, whence)
}

fn execve_args(path: &[u8], argv: &[*const u8], envp: &[*const u8]) -> isize {
    syscall3(
        SYS_EXECVE,
        path.as_ptr() as usize,
        argv.as_ptr() as usize,
        envp.as_ptr() as usize,
    )
}

/// Exercise the user stack: fill it, checksum it, and return the checksum.
fn stack_checksum() -> u64 {
    let mut buf = [0u8; 256];
    let mut i = 0;
    while i < buf.len() {
        buf[i] = b'a' + (i % 26) as u8;
        i += 1;
    }
    let mut sum = 0u64;
    for &b in &buf {
        sum = sum.wrapping_add(b as u64);
    }
    sum
}

fn normal() -> ! {
    write(b"[user] hello from U-mode\n");
    let pid = getpid();
    if pid <= 0 {
        exit(1);
    }

    // .bss must have been zeroed by the loader; .data and the user stack
    // must be writable.
    let bss = unsafe { &mut *core::ptr::addr_of_mut!(BSS) };
    if bss.iter().any(|&v| v != 0) {
        exit(2);
    }
    bss[0] = 0x1234_5678_9abc_def0;
    if bss[0] != 0x1234_5678_9abc_def0 {
        exit(3);
    }

    // Initialized .data must have been copied by the loader and be writable.
    if DATA.load(Ordering::Relaxed) != 0xC0FF_EE00_1234_5678 {
        exit(11);
    }
    DATA.store(0x0BAD_F00D_DEAD_BEEF, Ordering::Relaxed);
    if DATA.load(Ordering::Relaxed) != 0x0BAD_F00D_DEAD_BEEF {
        exit(12);
    }

    // Trap entry/return must preserve the user's t0 and tp.
    if unsafe { t0_ecall_preserved() } != 1 {
        exit(13);
    }
    if unsafe { tp_ecall_preserved() } != 1 {
        exit(14);
    }

    if stack_checksum() == 0 {
        exit(4);
    }

    // A bad user pointer must be rejected by usercopy, not fault.
    let bad = syscall3(SYS_WRITE, 0x8000_0000, 8, 0);
    if bad >= 0 {
        exit(5);
    }

    // Unknown syscalls return -ENOSYS.
    let enosys = syscall3(0xdead, 0, 0, 0);
    if enosys >= 0 {
        exit(6);
    }

    // mmap rejects W|X and zero length; munmap rejects addresses outside the
    // mmap window.
    if mmap(PAGE_SIZE, PROT_READ | PROT_WRITE | 4) >= 0 {
        exit(15);
    }
    if mmap(0, PROT_READ) >= 0 {
        exit(16);
    }
    // PROT_NONE reserves a VMA without installing a leaf PTE.
    let reserved = mmap(PAGE_SIZE, 0);
    if reserved < 0 {
        exit(18);
    }
    if munmap(reserved as usize, PAGE_SIZE) != 0 {
        exit(18);
    }
    if munmap(0, PAGE_SIZE) >= 0 {
        exit(17);
    }

    for _ in 0..3 {
        yield_now();
    }

    if sleep(10) != 0 {
        exit(19);
    }

    write(b"[user] syscalls, stack, .bss and usercopy checks passed\n");
    exit(0);
}

fn fault_test() -> ! {
    write(b"[user] fault test: writing kernel memory\n");
    unsafe {
        core::ptr::write_volatile(0x8000_0000 as *mut u64, 0xdead_beef);
    }
    // If the store above did not fault, the kernel is broken.
    exit(7);
}

fn tlb_test() -> ! {
    write(b"[user] TLB test: touching scratch page\n");
    let v = unsafe { core::ptr::read_volatile(SCRATCH_VA as *const u64) };
    if v != SCRATCH_MAGIC {
        exit(8);
    }
    // Tell the kernel the translation is cached and it may unmap the page.
    touched();

    // After the kernel's shootdown this must fault.  If the stale translation
    // survives, the loop times out and exits with a failure code instead.
    let mut spins = 0u64;
    loop {
        unsafe {
            core::ptr::read_volatile(SCRATCH_VA as *const u64);
        }
        spins += 1;
        if spins > 2_000_000 {
            exit(9);
        }
    }
}

fn mmap_test() -> ! {
    const PAGES: usize = 8;
    write(b"[user] mmap test: mapping eight pages\n");
    let base = mmap(PAGES * PAGE_SIZE, PROT_READ | PROT_WRITE);
    if base <= 0 {
        exit(20);
    }
    let base = base as usize;

    unsafe {
        let p = base as *mut u64;
        p.write_volatile(0x4d4d_4150_5f54_4553);
        if p.read_volatile() != 0x4d4d_4150_5f54_4553 {
            exit(21);
        }
    }

    // Free the whole range.  The VA free-list must hand the first four pages
    // back on the next mmap(), with fresh zero-filled frames.
    if munmap(base, PAGES * PAGE_SIZE) != 0 {
        exit(22);
    }
    let reuse = mmap(4 * PAGE_SIZE, PROT_READ | PROT_WRITE);
    if reuse <= 0 {
        exit(23);
    }
    if reuse as usize != base {
        exit(24);
    }
    let zero = unsafe { (base as *const u64).read_volatile() };
    if zero != 0 {
        exit(25);
    }
    if munmap(base, 4 * PAGE_SIZE) != 0 {
        exit(26);
    }

    // This access must now fault; the kernel records stval == base.
    unsafe {
        core::ptr::read_volatile(base as *const u64);
    }
    // If the unmap did not take effect, report failure instead of looping.
    exit(27);
}

extern "C" fn thread_helper(shared_va: usize) -> ! {
    // Read once so this hart's TLB caches the translation.
    unsafe {
        core::ptr::read_volatile(shared_va as *const u64);
    }
    THREAD_TOUCHED.store(1, Ordering::Release);

    let mut spins = 0u64;
    while THREAD_GO.load(Ordering::Acquire) == 0 {
        core::hint::spin_loop();
        spins += 1;
        if spins > 20_000_000 {
            exit(30);
        }
    }

    THREAD_READY_HELPER.store(1, Ordering::Release);
    spins = 0;
    while THREAD_READY_MAIN.load(Ordering::Acquire) == 0 {
        core::hint::spin_loop();
        spins += 1;
        if spins > 20_000_000 {
            exit(31);
        }
    }

    // Run a concurrent munmap with the main thread: both harts are in the
    // same mm, so each shootdown must target the other hart.
    let b = THREAD_B_VA.load(Ordering::Acquire);
    if munmap(b, PAGE_SIZE) != 0 {
        exit(32);
    }

    // The main thread unmaps shared_va.  This access must fault after the
    // per-mm shootdown reaches this hart.
    spins = 0;
    loop {
        unsafe {
            core::ptr::read_volatile(shared_va as *const u64);
        }
        spins += 1;
        if spins > 20_000_000 {
            exit(33);
        }
    }
}

extern "C" fn exit_helper(_arg: usize) -> ! {
    THREAD_EXIT_DONE.store(1, Ordering::Release);
    exit(0);
}

fn thread_test() -> ! {
    write(b"[user] thread test: two harts share one mm\n");

    let stack = mmap(4 * PAGE_SIZE, PROT_READ | PROT_WRITE);
    if stack <= 0 {
        exit(34);
    }
    let stack2 = mmap(4 * PAGE_SIZE, PROT_READ | PROT_WRITE);
    if stack2 <= 0 {
        exit(41);
    }
    let b = mmap(PAGE_SIZE, PROT_READ | PROT_WRITE);
    if b <= 0 {
        exit(35);
    }
    let d = mmap(PAGE_SIZE, PROT_READ | PROT_WRITE);
    if d <= 0 {
        exit(42);
    }
    // Map the shared page last so the kernel test can compare the helper's
    // fault address with LAST_MMAP_VA.
    let a = mmap(PAGE_SIZE, PROT_READ | PROT_WRITE);
    if a <= 0 {
        exit(36);
    }

    const D_MAGIC: u64 = 0x5448_5245_4144_5f31;
    unsafe {
        (d as *mut u64).write_volatile(D_MAGIC);
    }

    THREAD_B_VA.store(b as usize, Ordering::Release);
    THREAD_TOUCHED.store(0, Ordering::Release);
    THREAD_GO.store(0, Ordering::Release);
    THREAD_READY_MAIN.store(0, Ordering::Release);
    THREAD_READY_HELPER.store(0, Ordering::Release);
    THREAD_EXIT_DONE.store(0, Ordering::Release);

    let stack_top = stack as usize + 4 * PAGE_SIZE;
    let tid = clone(thread_helper as usize, stack_top, a as usize, 2);
    if tid <= 0 {
        exit(37);
    }

    let mut spins = 0u64;
    while THREAD_TOUCHED.load(Ordering::Acquire) == 0 {
        yield_now();
        spins += 1;
        if spins > 20_000_000 {
            exit(38);
        }
    }

    THREAD_GO.store(1, Ordering::Release);
    THREAD_READY_MAIN.store(1, Ordering::Release);
    spins = 0;
    while THREAD_READY_HELPER.load(Ordering::Acquire) == 0 {
        core::hint::spin_loop();
        spins += 1;
        if spins > 20_000_000 {
            exit(39);
        }
    }

    // fork() must reject a process that still has another thread.
    if fork() >= 0 {
        exit(47);
    }

    if munmap(a as usize, PAGE_SIZE) != 0 {
        exit(40);
    }

    // A second helper exits first.  Its address-space reference must be
    // dropped without destroying the mm; the main thread then keeps using
    // `d`, which would fault if the page tables had been freed early.
    let tid2 = clone(exit_helper as usize, stack2 as usize + 4 * PAGE_SIZE, 0, 1);
    if tid2 <= 0 {
        exit(43);
    }
    spins = 0;
    while THREAD_EXIT_DONE.load(Ordering::Acquire) == 0 {
        yield_now();
        spins += 1;
        if spins > 20_000_000 {
            exit(44);
        }
    }
    // The helper runs on this CPU; the yields let finish_task_switch() reap
    // it and drop its reference before the check below.
    for _ in 0..8 {
        yield_now();
    }
    let value = unsafe { (d as *const u64).read_volatile() };
    if value != D_MAGIC {
        exit(45);
    }
    unsafe {
        (d as *mut u64).write_volatile(D_MAGIC ^ 0xffff);
        if (d as *const u64).read_volatile() != D_MAGIC ^ 0xffff {
            exit(46);
        }
    }
    exit(0);
}

fn fork_test() -> ! {
    write(b"[user] fork test: private copy and exit status\n");
    let page = mmap(PAGE_SIZE, PROT_READ | PROT_WRITE);
    if page <= 0 {
        exit(50);
    }
    let page = page as usize;
    const PARENT_VALUE: u64 = 0x5041_5245_4e54_5f31;
    unsafe {
        (page as *mut u64).write_volatile(PARENT_VALUE);
    }
    if wait(-2) >= 0 {
        exit(54);
    }
    if wait(-1) >= 0 {
        exit(55);
    }

    let pid = fork();
    if pid < 0 {
        exit(51);
    }
    if pid == 0 {
        // Child: the page is a private copy; exit with a known status.
        unsafe {
            (page as *mut u64).write_volatile(0x4348_494c_445f_3031);
        }
        exit(42);
    }

    let status = wait(pid);
    if status != 42 {
        exit(52);
    }
    let value = unsafe { (page as *const u64).read_volatile() };
    if value != PARENT_VALUE {
        exit(53);
    }
    write(b"[user] fork test: child status 42, parent page unchanged\n");
    exit(0);
}

/// Deterministic syscall fuzzer.  The seed is fixed so a failure is
/// reproducible; the operation mix covers mapping reuse, partial unmaps,
/// invalid arguments, sleeps, yields and fork/wait.
fn fuzz_test() -> ! {
    const ITERS: usize = 10_000;
    const SLOTS: usize = 8;
    const FORKS: usize = 4;
    const SLEEPS: usize = 10;
    const FORK_STEP: usize = ITERS / (FORKS + 1);
    const SLEEP_STEP: usize = ITERS / (SLEEPS + 1);

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }

    write(b"[user] syscall fuzz: 10000 seeded operations\n");
    let mut rng = Rng(0x0bad_c0de_1234_5678);
    let mut va = [0usize; SLOTS];
    let mut pages = [0usize; SLOTS];
    let mut pat = [0u64; SLOTS];
    let mut read_only = [false; SLOTS];
    let mut iter = 0;
    let mut forks = 0;
    let mut sleeps = 0;

    while iter < ITERS {
        // Periodically flip a writable mapping to read-only and back, so the
        // fuzzer exercises mprotect and its per-mm shootdown.
        if iter % 257 == 128 {
            let slot = rng.below(SLOTS);
            if pages[slot] != 0 && !read_only[slot] {
                if mprotect(va[slot], pages[slot] * PAGE_SIZE, PROT_READ) != 0 {
                    exit(94);
                }
                let mut page = 0;
                while page < pages[slot] {
                    let p = (va[slot] + page * PAGE_SIZE) as *const u64;
                    if unsafe { p.read_volatile() } != pat[slot] {
                        exit(95);
                    }
                    page += 1;
                }
                if mprotect(
                    va[slot],
                    pages[slot] * PAGE_SIZE,
                    PROT_READ | PROT_WRITE,
                ) != 0
                {
                    exit(96);
                }
            }
        }

        // Kernel-visible timing and process-lifecycle operations at fixed
        // points, independent of the random opcode stream.
        if iter != 0 && iter % SLEEP_STEP == SLEEP_STEP / 2 && sleeps < SLEEPS {
            if sleep(rng.below(10)) != 0 {
                exit(73);
            }
            sleeps += 1;
        }
        if iter != 0 && iter % FORK_STEP == FORK_STEP - 1 && forks < FORKS {
            let status = 1 + rng.below(120);
            let pid = fork();
            if pid < 0 {
                exit(74);
            }
            if pid == 0 {
                exit(status);
            }
            if wait(pid) != status as isize {
                exit(75);
            }
            forks += 1;
        }

        let op = rng.below(16);
        if op < 5 {
            // Reuse a free slot, evicting a live mapping if necessary.
            let mut slot = SLOTS;
            let mut s = 0;
            while s < SLOTS {
                if pages[s] == 0 {
                    slot = s;
                    break;
                }
                s += 1;
            }
            if slot == SLOTS {
                slot = rng.below(SLOTS);
                if munmap(va[slot], pages[slot] * PAGE_SIZE) != 0 {
                    exit(60);
                }
                pages[slot] = 0;
            }

            let n = 1 + rng.below(4);
            let ro = rng.below(4) == 0;
            let prot = if ro { PROT_READ } else { PROT_READ | PROT_WRITE };
            let mapped = mmap(n * PAGE_SIZE, prot);
            if mapped <= 0 {
                exit(61);
            }
            va[slot] = mapped as usize;
            pages[slot] = n;
            read_only[slot] = ro;
            pat[slot] = rng.next() | 1;
            let mut page = 0;
            while page < n {
                let p = (va[slot] + page * PAGE_SIZE) as *mut u64;
                if ro {
                    if unsafe { p.read_volatile() } != 0 {
                        exit(62);
                    }
                } else {
                    unsafe { p.write_volatile(pat[slot]) };
                }
                page += 1;
            }
        } else if op < 9 {
            let slot = rng.below(SLOTS);
            if pages[slot] == 0 {
                if munmap(0, PAGE_SIZE) >= 0 {
                    exit(63);
                }
            } else {
                let n = pages[slot];
                let choice = rng.below(3);
                if n > 1 && choice == 0 {
                    if munmap(va[slot], PAGE_SIZE) != 0 {
                        exit(64);
                    }
                    va[slot] += PAGE_SIZE;
                    pages[slot] -= 1;
                } else if n > 1 && choice == 1 {
                    if munmap(va[slot] + (n - 1) * PAGE_SIZE, PAGE_SIZE) != 0 {
                        exit(65);
                    }
                    pages[slot] -= 1;
                } else {
                    if munmap(va[slot], n * PAGE_SIZE) != 0 {
                        exit(66);
                    }
                    pages[slot] = 0;
                }
            }
        } else if op < 11 {
            let mut s = 0;
            while s < SLOTS {
                if pages[s] != 0 {
                    let expect = if read_only[s] { 0 } else { pat[s] };
                    let mut page = 0;
                    while page < pages[s] {
                        let p = (va[s] + page * PAGE_SIZE) as *const u64;
                        if unsafe { p.read_volatile() } != expect {
                            exit(67);
                        }
                        page += 1;
                    }
                }
                s += 1;
            }
        } else if op == 11 {
            if syscall3(0xdead, 0, 0, 0) >= 0 {
                exit(68);
            }
            if mmap(0, PROT_READ) >= 0 {
                exit(69);
            }
            if mmap(PAGE_SIZE, PROT_READ | PROT_WRITE | 4) >= 0 {
                exit(70);
            }
            if munmap(0, PAGE_SIZE) >= 0 {
                exit(71);
            }
        } else {
            yield_now();
        }
        iter += 1;
    }

    let mut s = 0;
    while s < SLOTS {
        if pages[s] != 0 && munmap(va[s], pages[s] * PAGE_SIZE) != 0 {
            exit(76);
        }
        s += 1;
    }
    write(b"[user] syscall fuzz: mappings cleaned\n");
    exit(0)
}

fn waitpid_test() -> ! {
    write(b"[user] waitpid test: status pointer and child reaping\n");

    let pid = fork();
    if pid < 0 {
        exit(100);
    }
    if pid == 0 {
        exit(42);
    }
    let mut status: u32 = 0;
    let got = waitpid(pid, &mut status, 0);
    if got != pid || status != 42 {
        exit(101);
    }
    if waitpid(-1, &mut status, 0) >= 0 {
        exit(102);
    }
    if waitpid(-2, &mut status, 0) >= 0 {
        exit(103);
    }

    let pid = fork();
    if pid < 0 {
        exit(104);
    }
    if pid == 0 {
        if sleep(20) != 0 {
            exit(7);
        }
        exit(7);
    }
    // WNOHANG must report the running child without reaping it.
    if waitpid(pid, &mut status, WNOHANG) != 0 {
        exit(105);
    }
    // A bad status pointer must return EFAULT without reaping the child.
    if waitpid(pid, 0x8000_0000 as *mut u32, 0) >= 0 {
        exit(106);
    }
    let got = waitpid(pid, &mut status, 0);
    if got != pid || status != 7 {
        exit(107);
    }
    if waitpid(-1, &mut status, 0) >= 0 {
        exit(108);
    }
    write(b"[user] waitpid test: pid, status, EFAULT and ECHILD passed\n");
    exit(0);
}

fn orphan_test() -> ! {
    write(b"[user] orphan test: parent exits before child\n");
    let pid = fork();
    if pid < 0 {
        exit(110);
    }
    if pid == 0 {
        if sleep(50) != 0 {
            exit(111);
        }
        exit(42);
    }
    // Parent exits immediately; the kernel must reparent the sleeping child.
    exit(0);
}

#[allow(clippy::manual_c_str_literals)]
fn exec_test() -> ! {
    write(b"[user] exec test: replacing the process image\n");
    let path = b"/bin/canq-user\0";
    let argv = [path.as_ptr(), b"0\0".as_ptr(), core::ptr::null()];
    let envp = [b"CANQ=1\0".as_ptr(), core::ptr::null()];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(120);
    }
    exit(121);
}

fn musl_test() -> ! {
    write(b"[user] musl test: exec a static musl hello\n");
    let path = b"/bin/hello\0";
    let argv = [b"hello\0".as_ptr(), core::ptr::null()];
    let envp = [b"CANQ=1\0".as_ptr(), core::ptr::null()];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(150);
    }
    exit(151);
}

fn musl_dyn_test() -> ! {
    write(b"[user] musl-dyn test: exec a PIE with ld-musl\n");
    let path = b"/bin/hello-dyn\0";
    let argv = [b"hello-dyn\0".as_ptr(), core::ptr::null()];
    let envp = [b"LD_LIBRARY_PATH=/lib\0".as_ptr(), core::ptr::null()];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(152);
    }
    exit(153);
}

fn musl_shared_test() -> ! {
    write(b"[user] musl-shared test: exec a PIE with libfoo.so\n");
    let path = b"/bin/hello-shared\0";
    let argv = [b"hello-shared\0".as_ptr(), core::ptr::null()];
    let envp = [b"LD_LIBRARY_PATH=/lib\0".as_ptr(), core::ptr::null()];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(154);
    }
    exit(155);
}

fn clang_test() -> ! {
    write(b"[user] clang test: exec /bin/clang --version\n");
    let path = b"/bin/clang\0";
    let argv = [b"clang\0".as_ptr(), b"--version\0".as_ptr(), core::ptr::null()];
    let envp = [
        b"LD_LIBRARY_PATH=/lib\0".as_ptr(),
        b"PATH=/bin\0".as_ptr(),
        core::ptr::null(),
    ];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(156);
    }
    exit(157);
}

fn clang_compile_test() -> ! {
    write(b"[user] clang compile test: -c /hello_world.c -o /tmp/hello.o\n");
    let path = b"/bin/clang\0";
    let argv = [
        b"clang\0".as_ptr(),
        b"-c\0".as_ptr(),
        b"/hello_world.c\0".as_ptr(),
        b"-o\0".as_ptr(),
        b"/tmp/hello.o\0".as_ptr(),
        b"-fPIE\0".as_ptr(),
        b"-fno-stack-protector\0".as_ptr(),
        b"-mno-relax\0".as_ptr(),
        b"-isystem\0".as_ptr(),
        b"/usr/include\0".as_ptr(),
        b"-fintegrated-as\0".as_ptr(),
        b"-fintegrated-cc1\0".as_ptr(),
        b"-resource-dir\0".as_ptr(),
        b"/usr/lib/clang/23\0".as_ptr(),
        core::ptr::null(),
    ];
    let envp = [
        b"LD_LIBRARY_PATH=/lib\0".as_ptr(),
        b"PATH=/bin\0".as_ptr(),
        core::ptr::null(),
    ];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(158);
    }
    exit(159);
}

fn clang_link_test() -> ! {
    write(b"[user] clang link test: ld.lld libc hello world\n");
    let path = b"/bin/ld.lld\0";
    let argv = [
        b"ld.lld\0".as_ptr(),
        b"-pie\0".as_ptr(),
        b"--no-relax\0".as_ptr(),
        b"--threads=1\0".as_ptr(),
        b"-dynamic-linker\0".as_ptr(),
        b"/lib/ld-musl-riscv64.so.1\0".as_ptr(),
        b"-o\0".as_ptr(),
        b"/tmp/hello\0".as_ptr(),
        b"/usr/lib/Scrt1.o\0".as_ptr(),
        b"/usr/lib/crti.o\0".as_ptr(),
        b"/tmp/hello.o\0".as_ptr(),
        b"-L/lib\0".as_ptr(),
        b"-lc\0".as_ptr(),
        b"/usr/lib/libclang_rt.builtins-riscv64.a\0".as_ptr(),
        b"/usr/lib/crtn.o\0".as_ptr(),
        core::ptr::null(),
    ];
    let envp = [
        b"LD_LIBRARY_PATH=/lib\0".as_ptr(),
        b"PATH=/bin\0".as_ptr(),
        core::ptr::null(),
    ];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(160);
    }
    exit(161);
}

fn clang_run_test() -> ! {
    write(b"[user] clang run test: exec /tmp/hello\n");
    let path = b"/tmp/hello\0";
    let argv = [b"hello\0".as_ptr(), core::ptr::null()];
    let envp = [core::ptr::null()];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(162);
    }
    exit(163);
}

fn shell_interactive_test() -> ! {
    write(b"[user] shell: starting interactive /bin/sh\n");
    let path = b"/bin/sh\0";
    let argv = [b"sh\0".as_ptr(), b"-i\0".as_ptr(), core::ptr::null()];
    let envp = [
        b"PATH=/bin\0".as_ptr(),
        b"HOME=/\0".as_ptr(),
        b"TERM=dumb\0".as_ptr(),
        core::ptr::null(),
    ];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(166);
    }
    exit(167);
}

fn shell_test() -> ! {
    write(b"[user] shell test: exec /bin/sh -c echo\n");
    let path = b"/bin/sh\0";
    let argv = [
        b"sh\0".as_ptr(),
        b"-c\0".as_ptr(),
        b"echo shell-ok\0".as_ptr(),
        core::ptr::null(),
    ];
    let envp = [
        b"PATH=/bin\0".as_ptr(),
        b"HOME=/\0".as_ptr(),
        core::ptr::null(),
    ];
    let result = execve_args(path, &argv, &envp);
    if result < 0 {
        exit(164);
    }
    exit(165);
}

fn fpu_test() -> ! {
    write(b"[user] FPU test: alternating 64-bit floating point\n");
    let mut x = 1.5f64;
    let mut i = 0;
    while i < 32 {
        x *= 2.0;
        i += 1;
        yield_now();
    }
    if x != 1.5 * 4294967296.0 {
        exit(130);
    }
    write(b"[user] FPU test: registers preserved across switches\n");
    exit(0);
}

fn linux_gettid() -> isize {
    syscall3(178, 0, 0, 0)
}

fn linux_getpid() -> isize {
    syscall3(172, 0, 0, 0)
}

fn futex_wait(addr: usize, expected: u32, timeout: usize) -> isize {
    syscall4(98, addr, 0, expected as usize, timeout)
}

fn futex_wake(addr: usize, count: usize) -> isize {
    syscall3(98, addr, 1, count)
}

extern "C" fn linux_thread_child(_arg: usize) -> ! {
    LT_CHILD_TID.store(linux_gettid() as i32, Ordering::Release);
    LT_CHILD_PID.store(linux_getpid() as i32, Ordering::Release);
    while LT_START.load(Ordering::Acquire) == 0 {
        yield_now();
    }
    LT_CTID.store(linux_gettid() as i32, Ordering::Release);
    LT_WORD.store(1, Ordering::Release);
    let _ = futex_wake(LT_WORD.as_ptr() as usize, 1);
    while LT_GO.load(Ordering::Acquire) == 0 {
        yield_now();
    }
    syscall3(93, 0, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

extern "C" fn linux_sleeper(_arg: usize) -> ! {
    LT_SLEEP_READY.store(1, Ordering::Release);
    let _ = futex_wait(LT_SLEEP_WORD.as_ptr() as usize, 0, 0);
    syscall3(93, 0, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn linux_thread_test() -> ! {
    write(b"[user] linux thread/futex test\n");
    let stack = mmap(2 * PAGE_SIZE, PROT_READ | PROT_WRITE);
    if stack <= 0 {
        exit(170);
    }
    let stack_top = stack as usize + 2 * PAGE_SIZE;
    let pid = linux_getpid();
    let tid = linux_gettid();
    if pid <= 0 || pid != tid {
        exit(171);
    }

    LT_WORD.store(0, Ordering::Release);
    LT_START.store(0, Ordering::Release);
    LT_GO.store(0, Ordering::Release);
    LT_PTID.store(0, Ordering::Release);
    LT_CTID.store(0, Ordering::Release);
    LT_CHILD_TID.store(0, Ordering::Release);
    LT_CHILD_PID.store(0, Ordering::Release);

    const FLAGS: usize = 0x0000_0100 // CLONE_VM
        | 0x0000_0200 // CLONE_FS
        | 0x0000_0400 // CLONE_FILES
        | 0x0000_0800 // CLONE_SIGHAND
        | 0x0001_0000 // CLONE_THREAD
        | 0x0004_0000 // CLONE_SYSVSEM
        | 0x0010_0000 // CLONE_PARENT_SETTID
        | 0x0020_0000; // CLONE_CHILD_CLEARTID
    let child = unsafe {
        linux_thread_start(
            FLAGS,
            stack_top,
            LT_PTID.as_ptr(),
            0,
            LT_CTID.as_ptr(),
            linux_thread_child,
            0,
        )
    };
    if child <= 0 {
        exit(172);
    }
    let child = child as i32;
    let mut spins = 0u64;
    while LT_PTID.load(Ordering::Acquire) != child {
        yield_now();
        spins += 1;
        if spins > 100_000 {
            exit(173);
        }
    }

    // A timed wait on an unchanged word must expire.
    let timeout = futex_wait(LT_WORD.as_ptr() as usize, 0, LT_TIMEOUT.as_ptr() as usize);
    if timeout != -110 {
        exit(174);
    }

    LT_START.store(1, Ordering::Release);
    let mut result = futex_wait(LT_WORD.as_ptr() as usize, 0, 0);
    while result == -4 {
        result = futex_wait(LT_WORD.as_ptr() as usize, 0, 0);
    }
    if result != 0 && result != -11 {
        exit(175);
    }
    if LT_WORD.load(Ordering::Acquire) != 1 {
        exit(176);
    }

    spins = 0;
    while LT_CTID.load(Ordering::Acquire) != child {
        yield_now();
        spins += 1;
        if spins > 100_000 {
            exit(177);
        }
    }
    LT_GO.store(1, Ordering::Release);
    while LT_CTID.load(Ordering::Acquire) != 0 {
        let r = futex_wait(LT_CTID.as_ptr() as usize, child as u32, 0);
        if r != 0 && r != -11 && r != -4 {
            exit(178);
        }
    }
    if LT_CHILD_TID.load(Ordering::Acquire) == tid as i32
        || LT_CHILD_TID.load(Ordering::Acquire) <= 0
    {
        exit(179);
    }
    if LT_CHILD_PID.load(Ordering::Acquire) != pid as i32 {
        exit(180);
    }

    // A second thread blocks forever in futex(); exit_group must wake it and
    // let the address space be reaped by the kernel harness.
    let stack2 = mmap(2 * PAGE_SIZE, PROT_READ | PROT_WRITE);
    if stack2 <= 0 {
        exit(181);
    }
    LT_SLEEP_READY.store(0, Ordering::Release);
    LT_SLEEP_WORD.store(0, Ordering::Release);
    LT_SLEEP_PTID.store(0, Ordering::Release);
    let sleeper = unsafe {
        linux_thread_start(
            FLAGS,
            stack2 as usize + 2 * PAGE_SIZE,
            LT_SLEEP_PTID.as_ptr(),
            0,
            core::ptr::null_mut(),
            linux_sleeper,
            0,
        )
    };
    if sleeper <= 0 {
        exit(182);
    }
    spins = 0;
    while LT_SLEEP_READY.load(Ordering::Acquire) == 0 {
        yield_now();
        spins += 1;
        if spins > 100_000 {
            exit(183);
        }
    }
    // Let the sleeper actually enqueue its polling timer, so exit_group also
    // exercises early timer cancellation.
    let _ = sleep(30);
    write(b"[user] linux thread/futex: ok\n");
    syscall3(94, 0, 0, 0); // exit_group
    loop {
        core::hint::spin_loop();
    }
}

fn read_file(path: &[u8], buf: &mut [u8]) -> Option<usize> {
    let fd = openat(path, 0);
    if fd < 0 {
        return None;
    }
    let mut total = 0usize;
    loop {
        if total >= buf.len() {
            break;
        }
        let n = read_fd(fd, &mut buf[total..]);
        if n <= 0 {
            break;
        }
        total += n as usize;
    }
    let _ = close_fd(fd);
    Some(total)
}

fn token_eq(token: *const u8, want: &[u8]) -> bool {
    let mut i = 0;
    loop {
        let byte = unsafe { *token.add(i) };
        if byte == 0 {
            return i == want.len();
        }
        if i >= want.len() || byte != want[i] {
            return false;
        }
        i += 1;
    }
}

unsafe fn token_slice<'a>(ptr: *const u8) -> &'a [u8] {
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    core::slice::from_raw_parts(ptr, len)
}

fn run_program(argv: &[*const u8]) -> isize {
    let pid = fork();
    if pid < 0 {
        return -1;
    }
    if pid == 0 {
        let envp = [
            b"PATH=/bin\0".as_ptr(),
            b"HOME=/\0".as_ptr(),
            b"TERM=dumb\0".as_ptr(),
            core::ptr::null(),
        ];
        let path = unsafe { token_slice(argv[0]) };
        let _ = execve_args(path, argv, &envp);
        exit(127);
    }
    wait(pid)
}

fn init_run_actions(config: &mut [u8], len: usize) -> isize {
    let mut last = 0isize;
    let mut start = 0usize;
    while start < len {
        let mut end = start;
        while end < len && config[end] != b'\n' {
            end += 1;
        }
        if end < len {
            config[end] = 0;
        }
        let line_end = if end < len { end } else { len };
        let line = &mut config[start..line_end];
        let mut lead = 0usize;
        while lead < line.len()
            && (line[lead] == b' ' || line[lead] == b'\t' || line[lead] == b'\r')
        {
            lead += 1;
        }
        let line = &mut line[lead..];
        if line.is_empty() || line[0] == b'#' {
            start = end + 1;
            continue;
        }

        let mut argv = [core::ptr::null::<u8>(); 9];
        let mut argc = 0usize;
        let mut i = 0usize;
        while i < line.len() && argc < 8 {
            while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
                i += 1;
            }
            if i >= line.len() {
                break;
            }
            let begin = i;
            while i < line.len() && line[i] != b' ' && line[i] != b'\t' {
                i += 1;
            }
            if i < line.len() {
                line[i] = 0;
                i += 1;
            }
            argv[argc] = unsafe { line.as_ptr().add(begin) };
            argc += 1;
        }
        if argc == 0 {
            start = end + 1;
            continue;
        }
        if token_eq(argv[0], b"sysinit") || token_eq(argv[0], b"once") {
            if argc >= 2 {
                write(b"[init] running: ");
                // The command token is NUL-terminated by the tokenizer.
                let mut p = argv[1];
                loop {
                    let b = unsafe { *p };
                    if b == 0 {
                        break;
                    }
                    let one = [b];
                    let _ = write(&one);
                    p = unsafe { p.add(1) };
                }
                write(b"\n");
                last = run_program(&argv[1..argc + 1]);
            }
        } else if token_eq(argv[0], b"shell") {
            let shell = [
                b"/bin/sh\0".as_ptr(),
                b"-i\0".as_ptr(),
                core::ptr::null(),
            ];
            write(b"[init] starting shell\n");
            last = run_program(&shell);
        } else {
            write(b"[init] unknown action\n");
        }
        start = end + 1;
    }
    last
}

fn init_main() -> ! {
    write(b"[init] canq init\n");
    let mut config = [0u8; 2050];
    let last;
    if let Some(len) = read_file(b"/etc/init.conf\0", &mut config[..2048]) {
        last = init_run_actions(&mut config, len);
    } else {
        write(b"[init] no /etc/init.conf; defaulting\n");
        if openat(b"/etc/rcS\0", 0) >= 3 {
            let script = [
                b"/bin/sh\0".as_ptr(),
                b"/etc/rcS\0".as_ptr(),
                core::ptr::null(),
            ];
            let _ = run_program(&script);
        }
        let shell = [
            b"/bin/sh\0".as_ptr(),
            b"-i\0".as_ptr(),
            core::ptr::null(),
        ];
        last = run_program(&shell);
    }
    write(b"[init] exiting\n");
    exit(if last < 0 { 1 } else { last as usize & 0xff });
}

fn gfx_test() -> ! {
    write(b"[user] gfx: drawing framebuffer\n");
    let fd = openat(b"/dev/fb0\0", O_RDWR);
    if fd < 3 {
        exit(220);
    }
    let mut vinfo = [0u8; 160];
    if ioctl(fd, 0x4600, vinfo.as_mut_ptr() as usize) != 0 {
        exit(225);
    }
    if u32::from_ne_bytes(vinfo[0..4].try_into().unwrap()) != 1024
        || u32::from_ne_bytes(vinfo[4..8].try_into().unwrap()) != 768
        || u32::from_ne_bytes(vinfo[24..28].try_into().unwrap()) != 32
    {
        exit(226);
    }
    let mut finfo = [0u8; 80];
    if ioctl(fd, 0x4602, finfo.as_mut_ptr() as usize) != 0 {
        exit(227);
    }
    if u32::from_ne_bytes(finfo[52..56].try_into().unwrap()) != 4096 {
        exit(228);
    }
    const FB_LEN: usize = 1024 * 768 * 4;
    let fb = mmap_shared(FB_LEN, PROT_READ | PROT_WRITE, fd);
    if fb <= 0 {
        exit(221);
    }
    let base = fb as usize;
    const COLORS: [u32; 8] = [
        0x00ff_0000,
        0x0000_ff00,
        0x0000_00ff,
        0x00ff_ff00,
        0x00ff_00ff,
        0x0000_ffff,
        0x00ff_ffff,
        0x0020_4080,
    ];
    let mut y = 0usize;
    while y < 768 {
        let color = COLORS[(y / 96) % COLORS.len()];
        let mut x = 0usize;
        while x < 1024 {
            unsafe { ((base + y * 4096 + x * 4) as *mut u32).write_volatile(color) };
            x += 1;
        }
        y += 1;
    }
    write(b"[user] gfx: framebuffer ready\n");
    let evfd = openat(b"/dev/event0\0", 0);
    if evfd < 3 {
        exit(222);
    }
    let mut name = [0u8; 32];
    if ioctl(evfd, 0x8020_4506, name.as_mut_ptr() as usize) != 0 {
        exit(229);
    }
    if &name[..4] != b"QEMU" {
        exit(231);
    }
    let mut evbits = [0u8; 8];
    if ioctl(evfd, 0x8008_4520, evbits.as_mut_ptr() as usize) != 0
        || evbits[0] & 0x03 != 0x03
    {
        exit(230);
    }
    let mut event = [0u8; 24];
    let n = read_fd(evfd, &mut event);
    if n != 24 {
        exit(223);
    }
    let kind = u16::from_ne_bytes(event[16..18].try_into().unwrap());
    let code = u16::from_ne_bytes(event[18..20].try_into().unwrap());
    let value = i32::from_ne_bytes(event[20..24].try_into().unwrap());
    if kind != 1 {
        exit(224);
    }
    write(b"[user] gfx: key event\n");
    let _ = code;

    // The second event device is the absolute tablet.
    let tfd = openat(b"/dev/event1\0", 0);
    if tfd < 3 {
        exit(232);
    }
    let mut abs = [0u8; 24];
    if ioctl(tfd, 0x8018_4540, abs.as_mut_ptr() as usize) != 0 {
        exit(233);
    }
    if i32::from_ne_bytes(abs[8..12].try_into().unwrap()) != 1023 {
        exit(234);
    }
    let _ = close_fd(tfd);

    // A shared framebuffer mapping must not free the ramfb pages when it is
    // removed; address-space destruction would double-free them otherwise.
    if munmap(base, FB_LEN) != 0 {
        exit(235);
    }
    let _ = value;
    exit(0);
}

fn persist_test() -> ! {
    write(b"[user] persist test: /persist create/write/read\n");
    const TEXT: &[u8] = b"canq-persist-v1\n";
    let mut previous = [0u8; 16];
    let old = openat(b"/persist/selftest.txt\0", 0);
    if old >= 3 {
        let n = read_fd(old, &mut previous);
        let _ = close_fd(old);
        if n == 10 && &previous[..10] == b"short-tail" {
            write(b"[user] persist test: previous data survived\n");
        }
    }
    let fd = openat(
        b"/persist/selftest.txt\0",
        O_CREAT | O_TRUNC | O_RDWR,
    );
    if fd < 3 {
        exit(190);
    }
    if write_fd(fd, TEXT) != TEXT.len() as isize {
        exit(191);
    }
    if lseek_fd(fd, 0, 0) != 0 {
        exit(192);
    }
    let mut buf = [0u8; 32];
    if read_fd(fd, &mut buf) != TEXT.len() as isize {
        exit(193);
    }
    if &buf[..TEXT.len()] != TEXT {
        exit(194);
    }
    if close_fd(fd) != 0 {
        exit(195);
    }

    // Truncate and append through a different descriptor.
    let fd = openat(b"/persist/selftest.txt\0", O_RDWR | O_TRUNC);
    if fd < 3 {
        exit(196);
    }
    if write_fd(fd, b"short") != 5 {
        exit(197);
    }
    if close_fd(fd) != 0 {
        exit(198);
    }
    let fd = openat(b"/persist/selftest.txt\0", O_WRONLY);
    if fd < 3 {
        exit(199);
    }
    if lseek_fd(fd, 0, 2) != 5 {
        exit(200);
    }
    if write_fd(fd, b"-tail") != 5 {
        exit(201);
    }
    if close_fd(fd) != 0 {
        exit(202);
    }
    let fd = openat(b"/persist/selftest.txt\0", 0);
    if fd < 3 {
        exit(203);
    }
    let n = read_fd(fd, &mut buf);
    if n != 10 || &buf[..10] != b"short-tail" {
        exit(204);
    }
    if close_fd(fd) != 0 {
        exit(205);
    }

    // A write past EOF must zero-fill the hole, including on disk.
    let fd = openat(b"/persist/gap.txt\0", O_RDWR | O_CREAT | O_TRUNC);
    if fd < 3 {
        exit(206);
    }
    if lseek_fd(fd, 10, 0) != 10 {
        exit(207);
    }
    if write_fd(fd, b"X") != 1 {
        exit(208);
    }
    if lseek_fd(fd, 0, 0) != 0 {
        exit(209);
    }
    let n = read_fd(fd, &mut buf);
    if n != 11 || buf[..10].iter().any(|&b| b != 0) || buf[10] != b'X' {
        exit(210);
    }
    if close_fd(fd) != 0 {
        exit(211);
    }

    // Directories are implicit in the flat on-disk name table, but an
    // explicit mkdir entry must survive reboots too.
    let made = mkdirat(b"/persist/pdir\0", 0o755);
    if made < 0 && made != -17 {
        exit(212);
    }
    let fd = openat(b"/persist/pdir/nested.txt\0", O_RDWR | O_CREAT | O_TRUNC);
    if fd < 3 {
        exit(213);
    }
    if write_fd(fd, b"nested") != 6 {
        exit(214);
    }
    if lseek_fd(fd, 0, 0) != 0 {
        exit(215);
    }
    let n = read_fd(fd, &mut buf);
    if n != 6 || &buf[..6] != b"nested" {
        exit(216);
    }
    if close_fd(fd) != 0 {
        exit(217);
    }
    write(b"[user] persist test: ok\n");
    exit(0);
}

fn fs_test() -> ! {
    write(b"[user] fs test: open/read/lseek/close\n");
    let fd = openat(b"/hello.txt\0", 0);
    if fd < 3 {
        exit(140);
    }
    let mut buf = [0u8; 32];
    let n = read_fd(fd, &mut buf);
    if n != 21 || &buf[..21] != b"hello from initramfs\n" {
        exit(141);
    }
    if lseek_fd(fd, 0, 0) != 0 {
        exit(142);
    }
    let n = read_fd(fd, &mut buf[..5]);
    if n != 5 || &buf[..5] != b"hello" {
        exit(143);
    }
    if close_fd(fd) != 0 {
        exit(144);
    }
    if close_fd(fd) >= 0 {
        exit(145);
    }
    if openat(b"/missing\0", 0) >= 0 {
        exit(146);
    }
    write(b"[user] fs test: initramfs file read\n");

    // VFS pseudo filesystems: procfs and devfs are mounted at /proc and /dev.
    let fd = openat(b"/proc/version\0", 0);
    if fd < 3 {
        exit(147);
    }
    let n = read_fd(fd, &mut buf);
    if n <= 0 || &buf[..14] != b"Linux version " {
        exit(148);
    }
    if close_fd(fd) != 0 {
        exit(149);
    }
    let fd = openat(b"/dev/null\0", 0);
    if fd < 3 {
        exit(150);
    }
    if read_fd(fd, &mut buf) != 0 {
        exit(151);
    }
    if close_fd(fd) != 0 {
        exit(152);
    }
    write(b"[user] fs test: procfs and devfs read\n");
    exit(0);
}

fn mprotect_test() -> ! {
    write(b"[user] mprotect test: changing protections\n");
    let base = mmap(2 * PAGE_SIZE, PROT_READ | PROT_WRITE);
    if base <= 0 {
        exit(80);
    }
    let base = base as usize;
    unsafe {
        (base as *mut u64).write_volatile(0x4d50_524f_5445_4354);
        ((base + PAGE_SIZE) as *mut u64).write_volatile(0x4d50_524f_5445_4355);
    }

    if mprotect(base, PAGE_SIZE, PROT_READ) != 0 {
        exit(81);
    }
    if unsafe { (base as *const u64).read_volatile() } != 0x4d50_524f_5445_4354 {
        exit(82);
    }
    if mprotect(base, PAGE_SIZE, PROT_READ | PROT_WRITE) != 0 {
        exit(83);
    }
    unsafe { (base as *mut u64).write_volatile(0x4d50_524f_5445_4356) };

    if mprotect(base, 0, PROT_READ) >= 0 {
        exit(84);
    }
    if mprotect(base, PAGE_SIZE, PROT_READ | PROT_WRITE | PROT_EXEC) >= 0 {
        exit(85);
    }
    if mprotect(base + 1, PAGE_SIZE, PROT_READ) >= 0 {
        exit(86);
    }
    if mprotect(base, 3 * PAGE_SIZE, PROT_READ) >= 0 {
        exit(87);
    }
    if munmap(base, 2 * PAGE_SIZE) != 0 {
        exit(88);
    }
    write(b"[user] mprotect test: split/merge and validation passed\n");
    exit(0);
}

fn mprotect_fault_test() -> ! {
    write(b"[user] mprotect fault test: writing a read-only page\n");
    let base = mmap(PAGE_SIZE, PROT_READ | PROT_WRITE);
    if base <= 0 {
        exit(90);
    }
    let base = base as usize;
    unsafe { (base as *mut u64).write_volatile(0x524f_5041_4745_5f31) };
    if mprotect(base, PAGE_SIZE, PROT_READ) != 0 {
        exit(91);
    }
    let value = unsafe { (base as *const u64).read_volatile() };
    if value != 0x524f_5041_4745_5f31 {
        exit(92);
    }
    // Must fault: the PTE no longer has write permission.
    unsafe { (base as *mut u64).write_volatile(0xdead_beef) };
    exit(93);
}

unsafe fn argv0_is_init(argv: *const *const u8) -> bool {
    if argv.is_null() {
        return false;
    }
    let arg = *argv;
    if arg.is_null() {
        return false;
    }
    let mut len = 0usize;
    while *arg.add(len) != 0 && len < 64 {
        len += 1;
    }
    let path = core::slice::from_raw_parts(arg, len);
    path == b"init" || (len >= 5 && path.ends_with(b"/init"))
}

unsafe fn entry_mode(argv: *const *const u8) -> usize {
    if argv.is_null() {
        return 10;
    }
    if argv0_is_init(argv) {
        return MODE_INIT;
    }
    let arg = *argv.add(1);
    if arg.is_null() {
        return 10;
    }
    let mut mode = 0usize;
    let mut i = 0;
    while i < 3 {
        let byte = *arg.add(i);
        if byte == 0 {
            return mode;
        }
        if !byte.is_ascii_digit() {
            return 10;
        }
        mode = mode * 10 + (byte - b'0') as usize;
        i += 1;
    }
    10
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
#[no_mangle]
pub extern "C" fn _start(_argc: usize, argv: *const *const u8) -> ! {
    let mode = unsafe { entry_mode(argv) };
    match mode {
        0 => normal(),
        1 => fault_test(),
        2 => tlb_test(),
        3 => mmap_test(),
        4 => thread_test(),
        5 => fork_test(),
        MODE_FUZZ => fuzz_test(),
        MODE_MPROTECT => mprotect_test(),
        MODE_MPROTECT_FAULT => mprotect_fault_test(),
        MODE_WAITPID => waitpid_test(),
        MODE_ORPHAN => orphan_test(),
        MODE_EXEC => exec_test(),
        MODE_FPU => fpu_test(),
        MODE_FS => fs_test(),
        MODE_MUSL => musl_test(),
        MODE_MUSL_DYN => musl_dyn_test(),
        MODE_MUSL_SHARED => musl_shared_test(),
        MODE_CLANG => clang_test(),
        MODE_CLANG_COMPILE => clang_compile_test(),
        MODE_CLANG_LINK => clang_link_test(),
        MODE_CLANG_RUN => clang_run_test(),
        MODE_SHELL => shell_test(),
        MODE_SHELL_INTERACTIVE => shell_interactive_test(),
        MODE_LINUX_THREAD => linux_thread_test(),
        MODE_PERSIST => persist_test(),
        MODE_GFX => gfx_test(),
        MODE_INIT => init_main(),
        _ => exit(10),
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    exit(127)
}
