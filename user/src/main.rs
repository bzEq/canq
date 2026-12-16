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
const SYS_CLOSE: usize = 57;
const SYS_LSEEK: usize = 62;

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
const MODE_IPC: usize = 27;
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

const AT_FDCWD: usize = (-100isize) as usize;
const O_RDONLY: usize = 0;
const O_DIRECTORY: usize = 0x1_0000;
const O_NONBLOCK: usize = 0x800;
const O_CLOEXEC: usize = 0x8_0000;

const LINUX_GETCWD: usize = 17;
const LINUX_EVENTFD2: usize = 19;
const LINUX_CHDIR: usize = 49;
const LINUX_OPENAT: usize = 56;
const LINUX_CLOSE: usize = 57;
const LINUX_LSEEK: usize = 62;
const LINUX_READ: usize = 63;
const LINUX_WRITE: usize = 64;
const LINUX_PREAD64: usize = 67;
const LINUX_EPOLL_CREATE1: usize = 20;
const LINUX_DUP: usize = 23;
const LINUX_DUP3: usize = 24;
const LINUX_FCNTL: usize = 25;
const LINUX_UNLINKAT: usize = 35;
const LINUX_PIPE2: usize = 59;
const LINUX_GETDENTS64: usize = 61;
const LINUX_READLINKAT: usize = 78;
const LINUX_NEWFSTATAT: usize = 79;
const LINUX_FSTAT: usize = 80;
const LINUX_TIMERFD_CREATE: usize = 85;
const LINUX_NANOSLEEP: usize = 101;
const LINUX_CLOCK_GETTIME: usize = 113;
const LINUX_SCHED_GETAFFINITY: usize = 123;
const LINUX_UNAME: usize = 160;
const LINUX_GETRUSAGE: usize = 165;
const LINUX_GETTIMEOFDAY: usize = 169;
const LINUX_GETPID: usize = 172;
const LINUX_GETPPID: usize = 173;
const LINUX_GETTID: usize = 178;
const LINUX_SOCKET: usize = 198;
const LINUX_SOCKETPAIR: usize = 199;
const LINUX_MUNMAP: usize = 215;
const LINUX_MMAP: usize = 222;
const LINUX_MPROTECT: usize = 226;
const LINUX_MADVISE: usize = 233;
const LINUX_GETRANDOM: usize = 278;
const LINUX_MEMFD_CREATE: usize = 279;
const LINUX_FACCESSAT2: usize = 439;

const MAP_PRIVATE: usize = 0x02;
const MAP_ANONYMOUS: usize = 0x20;

/// Must match `mm::USER_SCRATCH_VA` in the kernel.
const SCRATCH_VA: usize = 0x1_00a0_0000;
const SCRATCH_MAGIC: u64 = 0x4341_4e51_544c_4231; // "CANQTLB1"

static mut BSS: [u64; 16] = [0; 16];
static DATA: AtomicU64 = AtomicU64::new(0xC0FF_EE00_1234_5678);
static mut FUZZ_BUF: [u8; 512] = [0; 512];
static FUZZ_PATHS: [&[u8]; 8] = [
    b"/dev/null\0",
    b"/dev/zero\0",
    b"/hello.txt\0",
    b"/tmp/canq-fuzz-file\0",
    b"/tmp\0",
    b"/\0",
    b"/does-not-exist\0",
    b".\0",
];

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
static SIGINFO_SEEN: AtomicUsize = AtomicUsize::new(0);
static SIGNAL_PARENT: AtomicUsize = AtomicUsize::new(0);
static PI_WORD: AtomicU32 = AtomicU32::new(0);
static PI_LOW_READY: AtomicU32 = AtomicU32::new(0);
static PI_HIGH_WAITING: AtomicU32 = AtomicU32::new(0);
static PI_MED_START: AtomicU32 = AtomicU32::new(0);
static PI_LOW_DONE: AtomicU32 = AtomicU32::new(0);
static PI_HIGH_DONE: AtomicU32 = AtomicU32::new(0);
static PI_MED_DONE: AtomicU32 = AtomicU32::new(0);
static PI_SEQ: AtomicU32 = AtomicU32::new(0);
static PI_LOW_SEQ: AtomicU32 = AtomicU32::new(0);
static PI_HIGH_SEQ: AtomicU32 = AtomicU32::new(0);
static PI_MED_SEQ: AtomicU32 = AtomicU32::new(0);
static PI2_WORD: AtomicU32 = AtomicU32::new(0);
static PI_DEAD_WORD: AtomicU32 = AtomicU32::new(0);
static PI_RQ_COND: AtomicU32 = AtomicU32::new(0);
static PI_RQ_MUTEX: AtomicU32 = AtomicU32::new(0);
static PI_RQ_STARTED: AtomicU32 = AtomicU32::new(0);
static PI_RQ_DONE: AtomicU32 = AtomicU32::new(0);
static PI_RQ_RESULT: AtomicU32 = AtomicU32::new(0);
static FUTEX_BS_WORD: AtomicU32 = AtomicU32::new(0);
static FUTEX_BS_STARTED: AtomicU32 = AtomicU32::new(0);
static FUTEX_BS_DONE: AtomicU32 = AtomicU32::new(0);
static FUTEX_BS_RESULT: AtomicU32 = AtomicU32::new(0);

#[repr(C)]
struct RobustHead {
    next: usize,
    futex_offset: isize,
    pending: usize,
}

#[repr(C)]
struct RobustEntry {
    next: usize,
    word: AtomicU32,
}

static mut ROBUST_HEAD: RobustHead = RobustHead {
    next: 0,
    futex_offset: -8,
    pending: 0,
};

static mut ROBUST_ENTRY: RobustEntry = RobustEntry {
    next: 0,
    word: AtomicU32::new(0),
};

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

    // Anonymous mappings may be W|X for a JIT; mprotect still rejects W|X.
    // The zero-length and out-of-range checks remain below.
    let jit = mmap(PAGE_SIZE, PROT_READ | PROT_WRITE | PROT_EXEC);
    if jit < 0 {
        exit(15);
    }
    let code = jit as *mut u32;
    unsafe { code.write_volatile(0x0000_8067) }; // ret
    unsafe { core::arch::asm!("fence.i") };
    let jit_fn: extern "C" fn() = unsafe { core::mem::transmute(jit as usize) };
    jit_fn();
    if munmap(jit as usize, PAGE_SIZE) != 0 {
        exit(20);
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

fn write_dec(mut value: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    write(&buf[i..]);
}

fn fuzz_ptr(rng: &mut Rng, valid: usize, len: usize) -> usize {
    match rng.below(8) {
        0 => 0,
        1 => 1,
        2 => 0x8000_0000,
        3 => usize::MAX.wrapping_sub(len),
        4 => 0x1_0000_0000_0000,
        5 => 0xdead_beef,
        _ => valid,
    }
}

fn fuzz_path(rng: &mut Rng) -> (&'static [u8], usize) {
    let path = FUZZ_PATHS[rng.below(FUZZ_PATHS.len())];
    (path, path.as_ptr() as usize)
}

fn open_random(rng: &mut Rng) -> isize {
    let (path, ptr) = fuzz_path(rng);
    let flags = match rng.below(5) {
        0 => O_RDONLY,
        1 => O_RDWR,
        2 => O_WRONLY,
        3 => O_RDONLY | O_NONBLOCK,
        _ => O_RDONLY | O_CLOEXEC,
    };
    let ptr = fuzz_ptr(rng, ptr, path.len());
    syscall4(LINUX_OPENAT, AT_FDCWD, ptr, flags, 0)
}

/// Random syscall arguments over a safe allowlist.  The goal is to drive
/// copy_from_user/copy_to_user, path lookup, descriptor lookup and mapping
/// validation with invalid pointers and unusual values.  Operations that
/// could kill or block the fuzzer forever (exit, execve, kill, futex, clone
/// and unbounded reads on the console) are deliberately excluded.
fn raw_syscall_fuzz(rng: &mut Rng, iters: usize) {
    let buf = core::ptr::addr_of_mut!(FUZZ_BUF) as usize;
    let mut timespec = [0u8; 16];
    let mut clock_buf = [0u8; 16];
    let mut timeval = [0u8; 16];
    let mut stat = [0u8; 256];
    let mut dirbuf = [0u8; 512];
    let mut mask = [0u8; 16];
    let mut pipefd = [0u8; 8];
    let mut sv = [0u8; 8];

    let mut i = 0;
    while i < iters {
        let valid = |rng: &mut Rng, len: usize| fuzz_ptr(rng, buf, len);
        match rng.below(25) {
            0 => {
                let len = 1 + rng.below(256);
                let ptr = valid(rng, len);
                let _ = syscall3(LINUX_GETCWD, ptr, len, 0);
            }
            1 => {
                let ptr = valid(rng, 512);
                let _ = syscall3(LINUX_UNAME, ptr, 0, 0);
            }
            2 => {
                let tv = fuzz_ptr(rng, timeval.as_mut_ptr() as usize, 16);
                let tz = fuzz_ptr(rng, 0, 0);
                let _ = syscall3(LINUX_GETTIMEOFDAY, tv, tz, 0);
            }
            3 => {
                let clock = rng.below(8);
                let ts = fuzz_ptr(rng, clock_buf.as_mut_ptr() as usize, 16);
                let _ = syscall3(LINUX_CLOCK_GETTIME, clock, ts, 0);
            }
            4 => {
                let st = fuzz_ptr(rng, stat.as_mut_ptr() as usize, stat.len());
                let _ = syscall3(LINUX_GETRUSAGE, rng.below(4), st, 0);
            }
            5 => {
                let m = fuzz_ptr(rng, mask.as_mut_ptr() as usize, mask.len());
                let _ = syscall3(LINUX_SCHED_GETAFFINITY, 0, mask.len(), m);
            }
            6 | 7 | 8 => {
                let fd = open_random(rng);
                if fd >= 0 {
                    let len = 1 + rng.below(256);
                    let ptr = valid(rng, len);
                    match rng.below(3) {
                        0 => {
                            let _ = syscall3(LINUX_READ, fd as usize, ptr, len);
                        }
                        1 => {
                            let _ = syscall3(LINUX_WRITE, fd as usize, ptr, len);
                        }
                        _ => {
                            let off = rng.next() as usize;
                            let _ = syscall4(LINUX_PREAD64, fd as usize, ptr, len, off);
                        }
                    }
                    let _ = syscall3(LINUX_CLOSE, fd as usize, 0, 0);
                }
            }
            9 => {
                let fd = open_random(rng);
                if fd >= 0 {
                    let whence = rng.below(4);
                    let off = rng.next() as usize;
                    let _ = syscall3(LINUX_LSEEK, fd as usize, off, whence);
                    let _ = syscall3(LINUX_CLOSE, fd as usize, 0, 0);
                }
            }
            10 => {
                let fd = open_random(rng);
                if fd >= 0 {
                    let st = fuzz_ptr(rng, stat.as_mut_ptr() as usize, stat.len());
                    let _ = syscall3(LINUX_FSTAT, fd as usize, st, 0);
                    let _ = syscall3(LINUX_CLOSE, fd as usize, 0, 0);
                }
            }
            11 => {
                let (path, ptr) = fuzz_path(rng);
                let ptr = fuzz_ptr(rng, ptr, path.len());
                let st = fuzz_ptr(rng, stat.as_mut_ptr() as usize, stat.len());
                let flags = rng.below(2) << 8;
                let _ = syscall4(LINUX_NEWFSTATAT, AT_FDCWD, ptr, st, flags);
            }
            12 => {
                let (path, ptr) = fuzz_path(rng);
                let ptr = fuzz_ptr(rng, ptr, path.len());
                let fd = syscall4(
                    LINUX_OPENAT,
                    AT_FDCWD,
                    ptr,
                    O_RDONLY | O_CLOEXEC,
                    0,
                );
                if fd >= 0 {
                    let _ = syscall3(LINUX_CLOSE, fd as usize, 0, 0);
                }
            }
            13 => {
                let (path, ptr) = fuzz_path(rng);
                let ptr = fuzz_ptr(rng, ptr, path.len());
                let len = rng.below(256);
                let out = valid(rng, len);
                let _ = syscall4(LINUX_READLINKAT, AT_FDCWD, ptr, out, len);
            }
            14 => {
                let (path, ptr) = fuzz_path(rng);
                let ptr = fuzz_ptr(rng, ptr, path.len());
                let _ = syscall4(
                    LINUX_FACCESSAT2,
                    AT_FDCWD,
                    ptr,
                    rng.below(8),
                    rng.below(4),
                );
            }
            15 => {
                let fd = syscall4(
                    LINUX_OPENAT,
                    AT_FDCWD,
                    b"/\0".as_ptr() as usize,
                    O_RDONLY | O_DIRECTORY,
                    0,
                );
                if fd >= 0 {
                    let len = 1 + rng.below(256);
                    let out = fuzz_ptr(rng, dirbuf.as_mut_ptr() as usize, len);
                    let _ = syscall3(LINUX_GETDENTS64, fd as usize, out, len);
                    let _ = syscall3(LINUX_CLOSE, fd as usize, 0, 0);
                }
            }
            16 => {
                let r = syscall3(
                    LINUX_PIPE2,
                    pipefd.as_mut_ptr() as usize,
                    if rng.below(2) == 0 { O_CLOEXEC } else { 0 },
                    0,
                );
                if r == 0 {
                    let a = u32::from_ne_bytes(pipefd[0..4].try_into().unwrap()) as isize;
                    let b = u32::from_ne_bytes(pipefd[4..8].try_into().unwrap()) as isize;
                    let _ = syscall3(LINUX_CLOSE, a as usize, 0, 0);
                    let _ = syscall3(LINUX_CLOSE, b as usize, 0, 0);
                }
            }
            17 => {
                let fd = match rng.below(4) {
                    0 => syscall3(LINUX_EVENTFD2, rng.below(4), rng.below(2) << 11, 0),
                    1 => syscall3(LINUX_TIMERFD_CREATE, rng.below(8), rng.below(2) << 11, 0),
                    2 => syscall3(LINUX_EPOLL_CREATE1, rng.below(2) << 19, 0, 0),
                    _ => syscall3(
                        LINUX_MEMFD_CREATE,
                        b"fuzz\0".as_ptr() as usize,
                        rng.below(4),
                        0,
                    ),
                };
                if fd >= 0 {
                    let _ = syscall3(LINUX_CLOSE, fd as usize, 0, 0);
                }
            }
            18 => {
                let fd = open_random(rng);
                if fd >= 0 {
                    let _ = syscall3(
                        LINUX_FCNTL,
                        fd as usize,
                        rng.below(6),
                        rng.below(64),
                    );
                    let dup = if rng.below(2) == 0 {
                        syscall3(LINUX_DUP, fd as usize, 0, 0)
                    } else {
                        syscall3(LINUX_DUP3, fd as usize, 63, 0)
                    };
                    if dup >= 0 {
                        let _ = syscall3(LINUX_CLOSE, dup as usize, 0, 0);
                    }
                    let _ = syscall3(LINUX_CLOSE, fd as usize, 0, 0);
                }
            }
            19 => {
                if rng.below(2) == 0 {
                    let fd = syscall3(
                        LINUX_SOCKET,
                        1 + rng.below(2),
                        rng.below(3),
                        rng.below(2),
                    );
                    if fd >= 0 {
                        let _ = syscall3(LINUX_CLOSE, fd as usize, 0, 0);
                    }
                } else {
                    let r = syscall4(
                        LINUX_SOCKETPAIR,
                        1,
                        rng.below(2),
                        0,
                        sv.as_mut_ptr() as usize,
                    );
                    if r == 0 {
                        let a = u32::from_ne_bytes(sv[0..4].try_into().unwrap()) as isize;
                        let b = u32::from_ne_bytes(sv[4..8].try_into().unwrap()) as isize;
                        let _ = syscall3(LINUX_CLOSE, a as usize, 0, 0);
                        let _ = syscall3(LINUX_CLOSE, b as usize, 0, 0);
                    }
                }
            }
            20 => {
                let len = PAGE_SIZE * (1 + rng.below(4));
                let prot = (rng.next() as usize) & 0xf;
                let addr = syscall6(
                    LINUX_MMAP,
                    0,
                    len,
                    prot,
                    MAP_PRIVATE | MAP_ANONYMOUS,
                    usize::MAX,
                    0,
                );
                if addr > 0 {
                    let addr = addr as usize;
                    let _ = syscall3(LINUX_MPROTECT, addr, len, rng.next() as usize & 0xf);
                    let _ = syscall3(LINUX_MADVISE, addr, len, rng.below(30));
                    let _ = syscall3(LINUX_MUNMAP, addr, len, 0);
                }
            }
            21 => {
                let ns = rng.below(200_000) as u64;
                timespec = [0u8; 16];
                timespec[8..16].copy_from_slice(&ns.to_ne_bytes());
                let req = timespec.as_mut_ptr() as usize;
                let _ = syscall3(LINUX_NANOSLEEP, req, 0, 0);
            }
            22 => {
                let len = 1 + rng.below(256);
                let out = valid(rng, len);
                let _ = syscall3(LINUX_GETRANDOM, out, len, rng.below(4));
            }
            23 => {
                let _ = syscall3(LINUX_GETPID, rng.next() as usize, 0, 0);
                let _ = syscall3(LINUX_GETPPID, rng.next() as usize, 0, 0);
                let _ = syscall3(LINUX_GETTID, rng.next() as usize, 0, 0);
            }
            _ => {
                let _ = syscall6(
                    1000 + rng.below(1000),
                    rng.next() as usize,
                    rng.next() as usize,
                    rng.next() as usize,
                    rng.next() as usize,
                    rng.next() as usize,
                    rng.next() as usize,
                );
            }
        }
        i += 1;
    }

    let _ = syscall3(
        LINUX_UNLINKAT,
        AT_FDCWD,
        b"/tmp/canq-fuzz-file\0".as_ptr() as usize,
        0,
    );
}

/// Deterministic syscall fuzzer.  The seed and iteration count come from the
/// kernel boot command line; the fixed-seed self-test uses the defaults.
fn fuzz_test(seed: u64, iters: usize) -> ! {
    const SLOTS: usize = 8;
    let iters = core::cmp::min(iters, 1_000_000);
    const FORKS: usize = 4;
    const SLEEPS: usize = 10;
    let model_iters = core::cmp::max(iters, 100);
    let raw_iters = core::cmp::max(500, iters / 2);
    let fork_step = core::cmp::max(model_iters / (FORKS + 1), 1);
    let sleep_step = core::cmp::max(model_iters / (SLEEPS + 1), 1);

    write(b"[user] syscall fuzz: seed=");
    write_dec(seed);
    write(b" iters=");
    write_dec(iters as u64);
    write(b"\n");
    let mut rng = Rng(seed);
    let mut va = [0usize; SLOTS];
    let mut pages = [0usize; SLOTS];
    let mut pat = [0u64; SLOTS];
    let mut read_only = [false; SLOTS];
    let mut iter = 0;
    let mut forks = 0;
    let mut sleeps = 0;

    while iter < model_iters {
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
        if iter != 0 && iter % sleep_step == sleep_step / 2 && sleeps < SLEEPS {
            if sleep(rng.below(10)) != 0 {
                exit(73);
            }
            sleeps += 1;
        }
        if iter != 0 && iter % fork_step == fork_step - 1 && forks < FORKS {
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
            if mmap(PAGE_SIZE, PROT_READ | PROT_WRITE | 8) >= 0 {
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
    write(b"[user] syscall fuzz: mappings cleaned; raw phase\n");
    raw_syscall_fuzz(&mut rng, raw_iters);
    write(b"[user] syscall fuzz: raw phase done\n");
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
    if got != pid {
        exit(107);
    }
    if status != 7 {
        exit(109);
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
    if result >= 0 {
        exit(167);
    }
    // No BusyBox initramfs: stay usable with a small built-in shell instead
    // of exiting and leaving the serial console dead.
    write(b"[user] shell: /bin/sh unavailable; starting built-in shell\n");
    builtin_shell();
}

const TOKEN_MAX: usize = 16;
const TOKEN_BUF_LEN: usize = 512;

fn token_bytes<'a>(buf: &'a [u8], tokens: &[(usize, usize); TOKEN_MAX], index: usize) -> &'a [u8] {
    let (start, len) = tokens[index];
    &buf[start..start + len]
}

fn token_path<'a>(buf: &'a [u8], tokens: &[(usize, usize); TOKEN_MAX], index: usize) -> &'a [u8] {
    let (start, len) = tokens[index];
    &buf[start..start + len + 1]
}

fn shell_tokenize(
    line: &[u8],
    out: &mut [u8; TOKEN_BUF_LEN],
    tokens: &mut [(usize, usize); TOKEN_MAX],
) -> usize {
    let mut i = 0usize;
    let mut w = 0usize;
    let mut count = 0usize;
    while i < line.len() {
        while i < line.len()
            && (line[i] == b' ' || line[i] == b'\t' || line[i] == b'\r' || line[i] == b'\n')
        {
            i += 1;
        }
        if i >= line.len() || count == TOKEN_MAX {
            break;
        }
        let start = w;
        let mut quote = 0u8;
        while i < line.len() {
            let byte = line[i];
            if quote != 0 {
                if byte == quote {
                    quote = 0;
                    i += 1;
                    continue;
                }
                if w < out.len() {
                    out[w] = byte;
                    w += 1;
                }
                i += 1;
                continue;
            }
            if byte == b'\'' || byte == b'"' {
                quote = byte;
                i += 1;
                continue;
            }
            if byte == b' ' || byte == b'\t' || byte == b'\r' || byte == b'\n' {
                break;
            }
            if byte == b'\\' && i + 1 < line.len() {
                i += 1;
                if w < out.len() {
                    out[w] = line[i];
                    w += 1;
                }
                i += 1;
                continue;
            }
            if w < out.len() {
                out[w] = byte;
                w += 1;
            }
            i += 1;
        }
        if w >= out.len() {
            break;
        }
        let len = w - start;
        out[w] = 0;
        w += 1;
        tokens[count] = (start, len);
        count += 1;
    }
    count
}

fn parse_usize(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0usize;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as usize)?;
    }
    Some(value)
}

fn open_path(path_nul: &[u8], flags: usize) -> isize {
    if path_nul.is_empty() || *path_nul.last().unwrap() != 0 {
        return -22;
    }
    syscall4(
        LINUX_OPENAT,
        AT_FDCWD,
        path_nul.as_ptr() as usize,
        flags,
        0,
    )
}

fn shell_write(bytes: &[u8]) {
    let _ = write_fd(1, bytes);
}

fn shell_print_arg(prefix: &[u8], arg: &[u8]) {
    shell_write(prefix);
    shell_write(arg);
}

fn builtin_ls(path_nul: &[u8], display: &[u8]) {
    let fd = open_path(path_nul, O_RDONLY | O_DIRECTORY);
    if fd < 0 {
        shell_print_arg(b"ls: ", display);
        shell_write(b": cannot open directory\n");
        return;
    }
    let mut buf = [0u8; 512];
    loop {
        let n = syscall3(
            LINUX_GETDENTS64,
            fd as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
        );
        if n < 0 {
            shell_print_arg(b"ls: ", display);
            shell_write(b": read error\n");
            break;
        }
        if n == 0 {
            break;
        }
        let mut off = 0usize;
        let end = n as usize;
        while off + 20 <= end {
            let reclen =
                u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
            if reclen < 20 || off + reclen > end {
                break;
            }
            let name_off = off + 19;
            let mut name_end = name_off;
            while name_end < off + reclen && buf[name_end] != 0 {
                name_end += 1;
            }
            if name_end > name_off {
                shell_write(&buf[name_off..name_end]);
                shell_write(b"\n");
            }
            off += reclen;
        }
    }
    let _ = close_fd(fd);
}

fn builtin_cat(path_nul: &[u8], display: &[u8]) {
    let fd = open_path(path_nul, O_RDONLY);
    if fd < 0 {
        shell_print_arg(b"cat: ", display);
        shell_write(b": cannot open\n");
        return;
    }
    let mut buf = [0u8; 512];
    loop {
        let n = read_fd(fd, &mut buf);
        if n < 0 {
            shell_print_arg(b"cat: ", display);
            shell_write(b": read error\n");
            break;
        }
        if n == 0 {
            break;
        }
        shell_write(&buf[..n as usize]);
    }
    let _ = close_fd(fd);
}

fn uts_field(buf: &[u8; 390], offset: usize) {
    let raw = &buf[offset..offset + 65];
    let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    shell_write(&raw[..len]);
}

fn builtin_uname() {
    let mut buf = [0u8; 390];
    if syscall3(LINUX_UNAME, buf.as_mut_ptr() as usize, 0, 0) != 0 {
        shell_write(b"uname: failed\n");
        return;
    }
    uts_field(&buf, 0);
    shell_write(b" ");
    uts_field(&buf, 65);
    shell_write(b" ");
    uts_field(&buf, 130);
    shell_write(b" ");
    uts_field(&buf, 260);
    shell_write(b"\n");
}

fn builtin_ps() {
    let path = b"/proc\0";
    let fd = open_path(path, O_RDONLY | O_DIRECTORY);
    if fd < 0 {
        shell_write(b"ps: cannot open /proc\n");
        return;
    }
    let mut buf = [0u8; 512];
    loop {
        let n = syscall3(
            LINUX_GETDENTS64,
            fd as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
        );
        if n <= 0 {
            break;
        }
        let mut off = 0usize;
        let end = n as usize;
        while off + 20 <= end {
            let reclen =
                u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
            if reclen < 20 || off + reclen > end {
                break;
            }
            let name_off = off + 19;
            let mut name_end = name_off;
            while name_end < off + reclen && buf[name_end] != 0 {
                name_end += 1;
            }
            let name = &buf[name_off..name_end];
            if parse_usize(name).is_some() {
                let mut comm_path = [0u8; 64];
                let prefix = b"/proc/";
                let suffix = b"/comm\0";
                if prefix.len() + name.len() + suffix.len() <= comm_path.len() {
                    let mut pos = 0usize;
                    comm_path[pos..pos + prefix.len()].copy_from_slice(prefix);
                    pos += prefix.len();
                    comm_path[pos..pos + name.len()].copy_from_slice(name);
                    pos += name.len();
                    comm_path[pos..pos + suffix.len()].copy_from_slice(suffix);
                    pos += suffix.len();
                    shell_write(name);
                    shell_write(b" ");
                    let cfd = open_path(&comm_path[..pos], O_RDONLY);
                    if cfd >= 0 {
                        let mut comm = [0u8; 64];
                        let cn = read_fd(cfd, &mut comm);
                        if cn > 0 {
                            shell_write(&comm[..cn as usize]);
                        } else {
                            shell_write(b"?\n");
                        }
                        let _ = close_fd(cfd);
                    } else {
                        shell_write(b"?\n");
                    }
                }
            }
            off += reclen;
        }
    }
    let _ = close_fd(fd);
}

fn run_shell_command(
    path_nul: &[u8],
    display: &[u8],
    buf: &[u8; TOKEN_BUF_LEN],
    tokens: &[(usize, usize); TOKEN_MAX],
    count: usize,
) {
    let pid = fork();
    if pid < 0 {
        shell_write(b"sh: fork failed\n");
        return;
    }
    if pid == 0 {
        let mut argv = [core::ptr::null::<u8>(); TOKEN_MAX + 1];
        let mut i = 0usize;
        while i < count && i < TOKEN_MAX {
            argv[i] = unsafe { buf.as_ptr().add(tokens[i].0) };
            i += 1;
        }
        let envp = [
            b"PATH=/bin\0".as_ptr(),
            b"HOME=/\0".as_ptr(),
            b"TERM=dumb\0".as_ptr(),
            core::ptr::null(),
        ];
        let result = execve_args(path_nul, &argv[..count + 1], &envp);
        shell_print_arg(b"sh: ", display);
        shell_write(b": exec failed\n");
        let _ = result;
        exit(127);
    }
    let _ = wait(pid);
}

fn builtin_shell() -> ! {
    shell_write(b"canq built-in shell (type 'help' for commands)\n");
    let mut line = [0u8; TOKEN_BUF_LEN];
    loop {
        shell_write(b"canq> ");
        let n = read_fd(0, &mut line);
        if n < 0 {
            shell_write(b"\n");
            continue;
        }
        if n == 0 {
            shell_write(b"\n");
            exit(0);
        }
        let mut token_buf = [0u8; TOKEN_BUF_LEN];
        let mut tokens = [(0usize, 0usize); TOKEN_MAX];
        let count = shell_tokenize(&line[..n as usize], &mut token_buf, &mut tokens);
        if count == 0 {
            continue;
        }
        let cmd = token_bytes(&token_buf, &tokens, 0);
        if cmd == b"exit" || cmd == b"quit" {
            let status = if count > 1 {
                parse_usize(token_bytes(&token_buf, &tokens, 1)).unwrap_or(0)
            } else {
                0
            };
            exit(status);
        } else if cmd == b"help" {
            shell_write(
                b"built-in shell commands:\n\
  help                 show this help\n\
  echo [-n] [args...]  print arguments\n\
  pwd                  print working directory\n\
  cd [dir]             change directory\n\
  ls [dir]             list a directory\n\
  cat <file...>        print files\n\
  uname                print kernel release and machine\n\
  ps                   list processes\n\
  <command> [args...]  run /bin/<command> or an executable path\n\
  exit [status]        exit the shell\n\
A full BusyBox /bin/sh is used when the initramfs provides it.\n",
            );
        } else if cmd == b"echo" {
            let mut first = 1usize;
            let mut newline = true;
            if count > 1 && token_bytes(&token_buf, &tokens, 1) == b"-n" {
                newline = false;
                first = 2;
            }
            let mut i = first;
            while i < count {
                if i > first {
                    shell_write(b" ");
                }
                shell_write(token_bytes(&token_buf, &tokens, i));
                i += 1;
            }
            if newline {
                shell_write(b"\n");
            }
        } else if cmd == b"pwd" {
            let mut cwd = [0u8; 128];
            let ret = syscall3(LINUX_GETCWD, cwd.as_mut_ptr() as usize, cwd.len(), 0);
            if ret <= 0 {
                shell_write(b"pwd: failed\n");
            } else {
                let len = ret as usize;
                let end = len.saturating_sub(1);
                shell_write(&cwd[..end.min(cwd.len())]);
                shell_write(b"\n");
            }
        } else if cmd == b"cd" {
            let path = if count > 1 {
                token_path(&token_buf, &tokens, 1)
            } else {
                b"/\0"
            };
            let display = if count > 1 {
                token_bytes(&token_buf, &tokens, 1)
            } else {
                b"/"
            };
            if syscall3(LINUX_CHDIR, path.as_ptr() as usize, 0, 0) != 0 {
                shell_print_arg(b"cd: ", display);
                shell_write(b": failed\n");
            }
        } else if cmd == b"ls" {
            let (path, display) = if count > 1 {
                (
                    token_path(&token_buf, &tokens, 1),
                    token_bytes(&token_buf, &tokens, 1),
                )
            } else {
                (b".\0".as_slice(), b".".as_slice())
            };
            builtin_ls(path, display);
        } else if cmd == b"cat" {
            if count <= 1 {
                shell_write(b"cat: missing file\n");
            } else {
                let mut i = 1;
                while i < count {
                    builtin_cat(
                        token_path(&token_buf, &tokens, i),
                        token_bytes(&token_buf, &tokens, i),
                    );
                    i += 1;
                }
            }
        } else if cmd == b"uname" {
            builtin_uname();
        } else if cmd == b"ps" {
            builtin_ps();
        } else {
            let has_slash = cmd.contains(&b'/');
            if has_slash {
                run_shell_command(
                    token_path(&token_buf, &tokens, 0),
                    cmd,
                    &token_buf,
                    &tokens,
                    count,
                );
            } else {
                let mut path = [0u8; 128];
                let prefix = b"/bin/";
                if prefix.len() + cmd.len() + 1 <= path.len() {
                    path[..prefix.len()].copy_from_slice(prefix);
                    path[prefix.len()..prefix.len() + cmd.len()].copy_from_slice(cmd);
                    path[prefix.len() + cmd.len()] = 0;
                    let len = prefix.len() + cmd.len() + 1;
                    run_shell_command(&path[..len], cmd, &token_buf, &tokens, count);
                } else {
                    shell_print_arg(b"sh: ", cmd);
                    shell_write(b": command name too long\n");
                }
            }
        }
    }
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

fn futex_wait_bitset(addr: usize, expected: u32, bitset: u32) -> isize {
    syscall6(98, addr, 9, expected as usize, 0, 0, bitset as usize)
}

fn futex_wake_bitset(addr: usize, count: usize, bitset: u32) -> isize {
    syscall6(98, addr, 10, count, 0, 0, bitset as usize)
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
    if i32::from_ne_bytes(abs[8..12].try_into().unwrap()) != 32767 {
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

unsafe fn argv_str<'a>(argc: usize, argv: *const *const u8, index: usize) -> Option<&'a [u8]> {
    if argv.is_null() || index >= argc {
        return None;
    }
    let ptr = *argv.add(index);
    if ptr.is_null() {
        return None;
    }
    let mut len = 0;
    while len < 64 && *ptr.add(len) != 0 {
        len += 1;
    }
    Some(core::slice::from_raw_parts(ptr, len))
}

fn parse_dec(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u64;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u64)?;
    }
    Some(value)
}

unsafe fn argv_dec(argc: usize, argv: *const *const u8, index: usize) -> Option<u64> {
    parse_dec(argv_str(argc, argv, index)?)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
#[no_mangle]
pub extern "C" fn _start(argc: usize, argv: *const *const u8) -> ! {
    let mode = unsafe { entry_mode(argv) };
    let fuzz_seed = unsafe { argv_dec(argc, argv, 2) }.unwrap_or(0x0bad_c0de_1234_5678);
    let fuzz_iters = unsafe { argv_dec(argc, argv, 3) }.unwrap_or(10_000) as usize;
    match mode {
        0 => normal(),
        1 => fault_test(),
        2 => tlb_test(),
        3 => mmap_test(),
        4 => thread_test(),
        5 => fork_test(),
        MODE_FUZZ => fuzz_test(fuzz_seed, fuzz_iters),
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
        MODE_IPC => ipc_test(),
        MODE_INIT => init_main(),
        _ => exit(10),
    }
}


fn ppoll(fds: &mut [u8], nfds: usize, timeout: &[i64; 2]) -> isize {
    syscall3(73, fds.as_mut_ptr() as usize, nfds, timeout.as_ptr() as usize)
}

fn epoll_pwait(epfd: isize, events: &mut [u8], maxevents: usize, timeout_ms: isize) -> isize {
    syscall6(
        22,
        epfd as usize,
        events.as_mut_ptr() as usize,
        maxevents,
        timeout_ms as usize,
        0,
        0,
    )
}

fn fill_sockaddr(addr: &mut [u8; 110], path: &[u8]) -> usize {
    addr.fill(0);
    addr[0..2].copy_from_slice(&1u16.to_ne_bytes());
    addr[2..2 + path.len()].copy_from_slice(path);
    2 + path.len()
}

fn setprio(prio: usize) -> isize {
    syscall3(1002, prio, 0, 0)
}

fn futex_pi(addr: usize, op: usize) -> isize {
    syscall6(98, addr, op, 0, 0, 0, 0)
}

fn futex_wait_requeue_pi(cond: usize, expected: u32, timeout: usize, pi: usize) -> isize {
    syscall6(98, cond, 11, expected as usize, timeout, pi, 0)
}

fn futex_cmp_requeue_pi(
    cond: usize,
    nr_wake: usize,
    nr_requeue: usize,
    pi: usize,
    expected: u32,
) -> isize {
    syscall6(98, cond, 12, nr_wake, nr_requeue, pi, expected as usize)
}

fn pi_lock(addr: usize) -> isize {
    futex_pi(addr, 6)
}

fn pi_unlock(addr: usize) -> isize {
    futex_pi(addr, 7)
}

fn pi_trylock(addr: usize) -> isize {
    futex_pi(addr, 8)
}

fn pi_addr() -> usize {
    &PI_WORD as *const AtomicU32 as usize
}

fn pi2_addr() -> usize {
    &PI2_WORD as *const AtomicU32 as usize
}

fn pi_dead_addr() -> usize {
    &PI_DEAD_WORD as *const AtomicU32 as usize
}

fn pi_rq_cond_addr() -> usize {
    &PI_RQ_COND as *const AtomicU32 as usize
}

fn pi_rq_mutex_addr() -> usize {
    &PI_RQ_MUTEX as *const AtomicU32 as usize
}

extern "C" fn pi_low(_arg: usize) -> ! {
    let _ = setprio(8);
    if pi_trylock(pi_addr()) != 0 {
        exit(313);
    }
    PI_LOW_READY.store(1, Ordering::Release);
    while PI_HIGH_WAITING.load(Ordering::Acquire) == 0 {
        core::hint::spin_loop();
    }
    let mut n = 0u64;
    while n < 5_000_000 {
        n = n.wrapping_add(1);
    }
    if pi_unlock(pi_addr()) != 0 {
        exit(284);
    }
    PI_LOW_SEQ.store(PI_SEQ.fetch_add(1, Ordering::AcqRel) + 1, Ordering::Release);
    PI_LOW_DONE.store(1, Ordering::Release);
    exit(0);
}

extern "C" fn pi_high(_arg: usize) -> ! {
    let _ = setprio(24);
    while PI_LOW_READY.load(Ordering::Acquire) == 0 {
        let _ = sleep(1);
    }
    PI_HIGH_WAITING.store(1, Ordering::Release);
    if pi_trylock(pi_addr()) != -11 {
        exit(314);
    }
    if pi_lock(pi_addr()) != 0 {
        exit(285);
    }
    PI_HIGH_SEQ.store(PI_SEQ.fetch_add(1, Ordering::AcqRel) + 1, Ordering::Release);
    PI_HIGH_DONE.store(1, Ordering::Release);
    if pi_unlock(pi_addr()) != 0 {
        exit(286);
    }
    exit(0);
}

fn robust_word() -> u32 {
    unsafe { (*core::ptr::addr_of!(ROBUST_ENTRY)).word.load(Ordering::Acquire) }
}

fn robust_word_clear() {
    unsafe {
        (*core::ptr::addr_of!(ROBUST_ENTRY))
            .word
            .store(0, Ordering::Release);
    }
}

extern "C" fn robust_owner(_arg: usize) -> ! {
    let head = core::ptr::addr_of_mut!(ROBUST_HEAD);
    let entry = core::ptr::addr_of_mut!(ROBUST_ENTRY);
    unsafe {
        (*head).next = entry as usize;
        (*head).futex_offset = -8;
        (*head).pending = 0;
        (*entry).next = head as usize;
        (*entry).word.store(linux_gettid() as u32, Ordering::Release);
    }
    if syscall3(99, head as usize, 24, 0) != 0 {
        exit(370);
    }
    let mut got_head = 0usize;
    let mut got_len = 0usize;
    if syscall3(
        100,
        0,
        &mut got_head as *mut usize as usize,
        &mut got_len as *mut usize as usize,
    ) != 0
    {
        exit(371);
    }
    if got_head != head as usize || got_len != 24 {
        exit(372);
    }
    // Exit while the robust entry names this tid.  The exit walk must set
    // OWNER_DIED and clear the tid.
    exit(0);
}

extern "C" fn futex_bitset_waiter(_arg: usize) -> ! {
    FUTEX_BS_STARTED.store(1, Ordering::Release);
    let result = futex_wait_bitset(FUTEX_BS_WORD.as_ptr() as usize, 0, 0x2);
    FUTEX_BS_RESULT.store(result as u32, Ordering::Release);
    FUTEX_BS_DONE.store(1, Ordering::Release);
    exit(0);
}

extern "C" fn pi_requeue_waiter(_arg: usize) -> ! {
    PI_RQ_STARTED.store(1, Ordering::Release);
    let result = futex_wait_requeue_pi(pi_rq_cond_addr(), 0, 0, pi_rq_mutex_addr());
    if result != 0 {
        PI_RQ_RESULT.store(1, Ordering::Release);
        PI_RQ_DONE.store(1, Ordering::Release);
        exit(0);
    }
    let tid = linux_gettid() as u32;
    if PI_RQ_MUTEX.load(Ordering::Acquire) & 0x3fff_ffff != tid {
        PI_RQ_RESULT.store(2, Ordering::Release);
        PI_RQ_DONE.store(1, Ordering::Release);
        exit(0);
    }
    if pi_unlock(pi_rq_mutex_addr()) != 0 {
        PI_RQ_RESULT.store(3, Ordering::Release);
        PI_RQ_DONE.store(1, Ordering::Release);
        exit(0);
    }
    PI_RQ_RESULT.store(0, Ordering::Release);
    PI_RQ_DONE.store(1, Ordering::Release);
    exit(0);
}

extern "C" fn pi_dead_owner(_arg: usize) -> ! {
    if pi_lock(pi_dead_addr()) != 0 {
        exit(360);
    }
    // Exit without unlocking: the kernel must publish FUTEX_OWNER_DIED.
    exit(0);
}

extern "C" fn pi_medium(_arg: usize) -> ! {
    let _ = setprio(16);
    while PI_MED_START.load(Ordering::Acquire) == 0 {
        let _ = sleep(1);
    }
    let mut n = 0u64;
    while n < 30_000_000 {
        n = n.wrapping_add(1);
    }
    PI_MED_SEQ.store(PI_SEQ.fetch_add(1, Ordering::AcqRel) + 1, Ordering::Release);
    PI_MED_DONE.store(1, Ordering::Release);
    exit(0);
}

extern "C" fn sigusr1_handler(sig: usize, info: *const u8, _ctx: usize) -> usize {
    if sig == 10 && !info.is_null() {
        let signo = unsafe { core::ptr::read_volatile(info as *const u32) };
        if signo == 10 {
            SIGINFO_SEEN.store(2, Ordering::Release);
            return 0;
        }
    }
    SIGINFO_SEEN.store(1, Ordering::Release);
    0
}

extern "C" fn signal_thread(_arg: usize) -> ! {
    let _ = sleep(20);
    let _ = syscall3(129, SIGNAL_PARENT.load(Ordering::Acquire), 10, 0);
    let _ = syscall3(93, 0, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn ipc_test() -> ! {
    write(b"[user] ipc: starting\n");
    const AF_UNIX: usize = 1;
    const SOCK_STREAM: usize = 1;
    const POLLIN: u16 = 1;

    // socketpair stream.
    let mut sv = [0i32; 2];
    if syscall4(199, AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr() as usize) != 0 {
        exit(240);
    }
    let (a, b) = (sv[0] as isize, sv[1] as isize);
    if write_fd(a, b"hello-socket") != 12 {
        exit(241);
    }
    let mut fds = [0u8; 8];
    fds[0..4].copy_from_slice(&(b as i32).to_ne_bytes());
    fds[4..6].copy_from_slice(&POLLIN.to_ne_bytes());
    let timeout = [0i64, 200_000_000];
    if ppoll(&mut fds, 1, &timeout) != 1 {
        exit(242);
    }
    if u16::from_ne_bytes(fds[6..8].try_into().unwrap()) & POLLIN == 0 {
        exit(243);
    }
    let mut buf = [0u8; 32];
    if read_fd(b, &mut buf) != 12 || &buf[..12] != b"hello-socket" {
        exit(244);
    }
    if syscall3(210, a as usize, 1, 0) != 0 {
        exit(406);
    }
    let mut eof = [0u8; 1];
    if read_fd(b, &mut eof) != 0 {
        exit(407);
    }
    if syscall3(25, a as usize, 4, 0x800) != 0 {
        exit(315);
    }
    let mut nonblock = [0u8; 4];
    if read_fd(a, &mut nonblock) != -11 {
        exit(316);
    }
    let _ = syscall3(25, a as usize, 4, 0);
    let _ = close_fd(a);
    let _ = close_fd(b);

    // The desktop needs more than the old 64-endpoint global socket pool and
    // 64-fd per-process table (Xorg, D-Bus, GVFS and their clients).
    let mut pool = [0i32; 100];
    let mut i = 0;
    while i < 50 {
        let mut pair = [0i32; 2];
        if syscall4(199, AF_UNIX, SOCK_STREAM, 0, pair.as_mut_ptr() as usize) != 0 {
            exit(345);
        }
        pool[i * 2] = pair[0];
        pool[i * 2 + 1] = pair[1];
        i += 1;
    }
    i = 0;
    while i < 100 {
        let _ = close_fd(pool[i] as isize);
        i += 1;
    }
    write(b"[user] ipc: 50 socketpairs\n");

    // pipe2 with O_NONBLOCK.
    let mut pp = [0i32; 2];
    if syscall3(59, pp.as_mut_ptr() as usize, 0x800, 0) != 0 {
        exit(321);
    }
    let mut byte = [0u8; 1];
    if read_fd(pp[0] as isize, &mut byte) != -11 {
        exit(322);
    }
    if write_fd(pp[1] as isize, b"p") != 1 || read_fd(pp[0] as isize, &mut byte) != 1 || byte[0] != b'p' {
        exit(323);
    }
    let _ = close_fd(pp[0] as isize);
    let _ = close_fd(pp[1] as isize);

    // AF_UNIX datagram sendto/recvfrom.
    let dserver = syscall3(198, AF_UNIX, 2, 0);
    let dclient = syscall3(198, AF_UNIX, 2, 0);
    if dserver < 3 || dclient < 3 {
        exit(317);
    }
    let mut daddr = [0u8; 110];
    let dlen = fill_sockaddr(&mut daddr, b"/tmp/canq-dgram.sock");
    if syscall3(200, dserver as usize, daddr.as_ptr() as usize, dlen) != 0 {
        exit(318);
    }
    let mut payload = *b"dgram";
    if syscall6(
        206,
        dclient as usize,
        payload.as_mut_ptr() as usize,
        5,
        0,
        daddr.as_ptr() as usize,
        dlen,
    ) != 5
    {
        exit(319);
    }
    let mut dbuf = [0u8; 8];
    if syscall6(
        207,
        dserver as usize,
        dbuf.as_mut_ptr() as usize,
        8,
        0,
        0,
        0,
    ) != 5
        || &dbuf[..5] != b"dgram"
    {
        exit(320);
    }
    let _ = close_fd(dserver);
    let _ = close_fd(dclient);

    // eventfd.
    let ev = syscall3(19, 0, 0, 0);
    if ev < 3 {
        exit(245);
    }
    let one = 1u64.to_ne_bytes();
    if write_fd(ev, &one) != 8 {
        exit(246);
    }
    let mut value = [0u8; 8];
    if read_fd(ev, &mut value) != 8 || u64::from_ne_bytes(value) != 1 {
        exit(247);
    }
    let _ = close_fd(ev);

    // timerfd: 10 ms one-shot.
    let tf = syscall3(85, 1, 0, 0);
    if tf < 3 {
        exit(248);
    }
    let mut spec = [0u8; 32];
    spec[16..24].copy_from_slice(&0i64.to_ne_bytes());
    spec[24..32].copy_from_slice(&10_000_000i64.to_ne_bytes());
    if syscall4(86, tf as usize, 0, spec.as_ptr() as usize, 0) != 0 {
        exit(249);
    }
    let mut tfd = [0u8; 8];
    tfd[0..4].copy_from_slice(&(tf as i32).to_ne_bytes());
    tfd[4..6].copy_from_slice(&POLLIN.to_ne_bytes());
    let wait = [0i64, 500_000_000];
    if ppoll(&mut tfd, 1, &wait) != 1 {
        exit(250);
    }
    let mut expirations = [0u8; 8];
    if read_fd(tf, &mut expirations) != 8 || u64::from_ne_bytes(expirations) == 0 {
        exit(251);
    }
    let _ = close_fd(tf);

    // epoll with an eventfd.
    let ep = syscall3(20, 0, 0, 0);
    if ep < 3 {
        exit(252);
    }
    let ev = syscall3(19, 0, 0, 0);
    if ev < 3 {
        exit(253);
    }
    let mut event = [0u8; 16];
    event[0..4].copy_from_slice(&1u32.to_ne_bytes());
    event[8..16].copy_from_slice(&0x1234_5678u64.to_ne_bytes());
    if syscall4(21, ep as usize, 1, ev as usize, event.as_ptr() as usize) != 0 {
        exit(254);
    }
    let mut events = [0u8; 16];
    if epoll_pwait(ep, &mut events, 1, 0) != 0 {
        exit(255);
    }
    let one = 1u64.to_ne_bytes();
    if write_fd(ev, &one) != 8 {
        exit(256);
    }
    if epoll_pwait(ep, &mut events, 1, 100) != 1 {
        exit(257);
    }
    if u64::from_ne_bytes(events[8..16].try_into().unwrap()) != 0x1234_5678 {
        exit(258);
    }
    let _ = close_fd(ev);
    let _ = close_fd(ep);

    // Unix filesystem listener/connect/accept/peer credentials.
    let server = syscall3(198, AF_UNIX, SOCK_STREAM, 0);
    let client = syscall3(198, AF_UNIX, SOCK_STREAM, 0);
    if server < 3 || client < 3 {
        exit(259);
    }
    let mut addr = [0u8; 110];
    let addrlen = fill_sockaddr(&mut addr, b"/tmp/canq-ipc.sock");
    if syscall3(200, server as usize, addr.as_ptr() as usize, addrlen) != 0 {
        exit(260);
    }
    if syscall3(201, server as usize, 4, 0) != 0 {
        exit(261);
    }
    if syscall3(203, client as usize, addr.as_ptr() as usize, addrlen) != 0 {
        exit(262);
    }
    let accepted = syscall4(242, server as usize, 0, 0, 0);
    if accepted < 3 {
        exit(263);
    }
    let mut cred = [0u8; 12];
    let mut credlen = 12u32.to_ne_bytes();
    if syscall6(209, accepted as usize, 1, 17, cred.as_mut_ptr() as usize, credlen.as_mut_ptr() as usize, 0) != 0 {
        exit(264);
    }
    if u32::from_ne_bytes(cred[0..4].try_into().unwrap()) != getpid() as u32 {
        exit(265);
    }
    if write_fd(client, b"accepted") != 8 {
        exit(266);
    }
    let mut abuf = [0u8; 16];
    if read_fd(accepted, &mut abuf) != 8 || &abuf[..8] != b"accepted" {
        exit(267);
    }
    let mut st = [0u8; 128];
    if syscall4(
        79,
        (-100isize) as usize,
        b"/tmp/canq-ipc.sock\0".as_ptr() as usize,
        st.as_mut_ptr() as usize,
        0,
    ) != 0
    {
        exit(309);
    }
    if u32::from_ne_bytes(st[16..20].try_into().unwrap()) & 0xf000 != 0xc000 {
        exit(310);
    }
    if syscall3(
        35,
        (-100isize) as usize,
        b"/tmp/canq-ipc.sock\0".as_ptr() as usize,
        0,
    ) != 0
    {
        exit(311);
    }
    if syscall4(
        79,
        (-100isize) as usize,
        b"/tmp/canq-ipc.sock\0".as_ptr() as usize,
        st.as_mut_ptr() as usize,
        0,
    ) >= 0
    {
        exit(312);
    }
    let _ = close_fd(accepted);
    let _ = close_fd(client);
    let _ = close_fd(server);

    // /run and /dev/shm are writable tmpfs mounts.
    let fd = openat(b"/run/ipc.state\0", O_CREAT | O_TRUNC | O_RDWR);
    if fd < 3 || write_fd(fd, b"run-ok") != 6 || close_fd(fd) != 0 {
        exit(268);
    }
    let fd = openat(b"/dev/shm/ipc.shm\0", O_CREAT | O_TRUNC | O_RDWR);
    if fd < 3 || write_fd(fd, b"shm-ok") != 6 || close_fd(fd) != 0 {
        exit(269);
    }

    // A /dev/shm file mapped MAP_SHARED shares the tmpfs backing pages.
    let shfd = openat(b"/dev/shm/mapfile\0", O_CREAT | O_TRUNC | O_RDWR);
    if shfd < 3 || syscall3(46, shfd as usize, PAGE_SIZE, 0) != 0 {
        exit(324);
    }
    let shm = mmap_shared(PAGE_SIZE, PROT_READ | PROT_WRITE, shfd);
    if shm <= 0 {
        exit(325);
    }
    unsafe {
        core::ptr::copy_nonoverlapping(b"shm-map".as_ptr(), shm as *mut u8, 7);
    }
    if munmap(shm as usize, PAGE_SIZE) != 0 {
        exit(326);
    }
    let mut smbuf = [0u8; 7];
    if read_fd(shfd, &mut smbuf) != 7 || &smbuf != b"shm-map" {
        exit(327);
    }
    let _ = close_fd(shfd);

    // memfd + shared mapping.
    let mfd = syscall3(279, b"canq-ipc\0".as_ptr() as usize, 0, 0);
    if mfd < 3 {
        exit(270);
    }
    if syscall3(46, mfd as usize, PAGE_SIZE, 0) != 0 {
        exit(271);
    }
    let shared = mmap_shared(PAGE_SIZE, PROT_READ | PROT_WRITE, mfd);
    if shared <= 0 {
        exit(272);
    }
    let shared = shared as usize;
    unsafe {
        core::ptr::copy_nonoverlapping(b"memfd-shared".as_ptr(), shared as *mut u8, 12);
    }
    let mut mbuf = [0u8; 12];
    if read_fd(mfd, &mut mbuf) != 12 || &mbuf[..12] != b"memfd-shared" {
        exit(273);
    }
    if munmap(shared, PAGE_SIZE) != 0 {
        exit(274);
    }
    let _ = close_fd(mfd);

    // signalfd: block SIGUSR1, raise it, consume it through the fd.
    let sigmask = (1u64 << (10 - 1)).to_ne_bytes();
    if syscall4(135, 0, sigmask.as_ptr() as usize, 0, 8) != 0 {
        exit(304);
    }
    let sfd = syscall4(74, (-1isize) as usize, sigmask.as_ptr() as usize, 8, 0);
    if sfd < 3 {
        exit(305);
    }
    if syscall3(129, getpid() as usize, 10, 0) != 0 {
        exit(306);
    }
    let mut sinfo = [0u8; 128];
    if read_fd(sfd, &mut sinfo) != 128 || u32::from_ne_bytes(sinfo[0..4].try_into().unwrap()) != 10 {
        exit(307);
    }
    let _ = close_fd(sfd);
    if syscall4(135, 1, sigmask.as_ptr() as usize, 0, 8) != 0 {
        exit(308);
    }

    // SA_SIGINFO and SA_RESTART: a ppoll with a finite timeout must not return
    // EINTR when the only pending signal has SA_RESTART.
    let mut act = [0u8; 32];
    act[0..8].copy_from_slice(&(sigusr1_handler as usize as u64).to_ne_bytes());
    act[8..16].copy_from_slice(&(0x0000_0004u64 | 0x1000_0000u64).to_ne_bytes());
    if syscall4(134, 10, act.as_ptr() as usize, 0, 8) != 0 {
        exit(275);
    }
    let ev = syscall3(19, 0, 0, 0);
    if ev < 3 {
        exit(276);
    }
    let mut ign = [0u8; 32];
    ign[0..8].copy_from_slice(&1u64.to_ne_bytes());
    if syscall4(134, 17, ign.as_ptr() as usize, 0, 8) != 0 {
        exit(281);
    }
    let block_chld = (1u64 << 16).to_ne_bytes();
    if syscall4(135, 0, block_chld.as_ptr() as usize, 0, 8) != 0 {
        exit(282);
    }
    SIGNAL_PARENT.store(getpid() as usize, Ordering::Release);
    SIGINFO_SEEN.store(0, Ordering::Release);
    let stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
    if stack <= 0 {
        exit(277);
    }
    let child = clone(
        signal_thread as usize,
        stack as usize + 64 * 1024,
        0,
        1,
    );
    if child < 0 {
        exit(278);
    }
    let mut pfd = [0u8; 8];
    pfd[0..4].copy_from_slice(&(ev as i32).to_ne_bytes());
    pfd[4..6].copy_from_slice(&POLLIN.to_ne_bytes());
    let wait = [0i64, 100_000_000];
    let polled = ppoll(&mut pfd, 1, &wait);
    if polled != 0 {
        let mut msg = [0u8; 24];
        msg[..9].copy_from_slice(b"ipc poll=");
        let v = polled as i64;
        msg[16..24].copy_from_slice(&v.to_ne_bytes());
        let _ = write(&msg);
        exit(279);
    }
    let slept = sleep(30);
    let _ = slept;
    if SIGINFO_SEEN.load(Ordering::Acquire) != 2 {
        exit(280);
    }
    let _ = close_fd(ev);
    let _ = munmap(stack as usize, 64 * 1024);

    // SCM_RIGHTS over a stream socketpair.
    let mut sv = [0i32; 2];
    if syscall4(199, AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr() as usize) != 0 {
        exit(296);
    }
    let ev = syscall3(19, 0, 0, 0);
    if ev < 3 {
        exit(297);
    }
    let one = 1u64.to_ne_bytes();
    if write_fd(ev, &one) != 8 {
        exit(298);
    }
    let mut data = *b"x";
    let mut iov = [0u8; 16];
    iov[0..8].copy_from_slice(&(data.as_mut_ptr() as usize as u64).to_ne_bytes());
    iov[8..16].copy_from_slice(&1u64.to_ne_bytes());
    let mut ctrl = [0u8; 20];
    ctrl[0..8].copy_from_slice(&20u64.to_ne_bytes());
    ctrl[8..12].copy_from_slice(&1i32.to_ne_bytes());
    ctrl[12..16].copy_from_slice(&1i32.to_ne_bytes());
    ctrl[16..20].copy_from_slice(&(ev as i32).to_ne_bytes());
    let mut hdr = [0u8; 56];
    hdr[16..24].copy_from_slice(&(iov.as_ptr() as usize as u64).to_ne_bytes());
    hdr[24..32].copy_from_slice(&1u64.to_ne_bytes());
    hdr[32..40].copy_from_slice(&(ctrl.as_ptr() as usize as u64).to_ne_bytes());
    hdr[40..48].copy_from_slice(&20u64.to_ne_bytes());
    if syscall3(211, sv[0] as usize, hdr.as_ptr() as usize, 0) != 1 {
        exit(299);
    }
    let _ = close_fd(ev);
    let mut out_data = [0u8; 8];
    let mut out_iov = [0u8; 16];
    out_iov[0..8].copy_from_slice(&(out_data.as_mut_ptr() as usize as u64).to_ne_bytes());
    out_iov[8..16].copy_from_slice(&8u64.to_ne_bytes());
    let mut out_ctrl = [0u8; 128];
    let mut out_hdr = [0u8; 56];
    out_hdr[16..24].copy_from_slice(&(out_iov.as_ptr() as usize as u64).to_ne_bytes());
    out_hdr[24..32].copy_from_slice(&1u64.to_ne_bytes());
    out_hdr[32..40].copy_from_slice(&(out_ctrl.as_ptr() as usize as u64).to_ne_bytes());
    out_hdr[40..48].copy_from_slice(&128u64.to_ne_bytes());
    if syscall3(212, sv[1] as usize, out_hdr.as_ptr() as usize, 0) != 1
        || out_data[0] != b'x'
    {
        exit(300);
    }
    let cmsg_len = u64::from_ne_bytes(out_ctrl[0..8].try_into().unwrap());
    if cmsg_len != 20 {
        exit(301);
    }
    let got_fd = i32::from_ne_bytes(out_ctrl[16..20].try_into().unwrap());
    if got_fd < 3 {
        exit(302);
    }
    let mut got = [0u8; 8];
    if read_fd(got_fd as isize, &mut got) != 8 || u64::from_ne_bytes(got) != 1 {
        exit(303);
    }
    let _ = close_fd(got_fd as isize);
    let _ = close_fd(sv[0] as isize);
    let _ = close_fd(sv[1] as isize);

    // recvmsg with an iovec larger than the kernel staging buffer must
    // return the queued bytes instead of failing with EMSGSIZE.
    let mut sv = [0i32; 2];
    if syscall4(199, AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr() as usize) != 0 {
        exit(324);
    }
    if write_fd(sv[0] as isize, b"large-iov") != 9 {
        exit(325);
    }
    let mut big = [0u8; 20_000];
    let mut big_iov = [0u8; 16];
    big_iov[0..8].copy_from_slice(&(big.as_mut_ptr() as usize as u64).to_ne_bytes());
    big_iov[8..16].copy_from_slice(&(big.len() as u64).to_ne_bytes());
    let mut big_hdr = [0u8; 56];
    big_hdr[16..24].copy_from_slice(&(big_iov.as_ptr() as usize as u64).to_ne_bytes());
    big_hdr[24..32].copy_from_slice(&1u64.to_ne_bytes());
    if syscall3(212, sv[1] as usize, big_hdr.as_ptr() as usize, 0) != 9 {
        exit(326);
    }
    if &big[..9] != b"large-iov" {
        exit(327);
    }
    let _ = close_fd(sv[0] as isize);
    let _ = close_fd(sv[1] as isize);

    // PTY packet mode: VTE enables TIOCPKT and expects a status byte in
    // front of every master read.
    let master = openat(b"/dev/ptmx\0", O_RDWR | 0x100);
    if master < 3 {
        exit(328);
    }
    let mut ptyno = u32::MAX;
    if ioctl(master, 0x8004_5430, &mut ptyno as *mut u32 as usize) != 0 || ptyno >= 4 {
        exit(329);
    }
    let unlock = 0u32;
    if ioctl(master, 0x4004_5431, &unlock as *const u32 as usize) != 0 {
        exit(330);
    }
    let mut name = [0u8; 16];
    name[..9].copy_from_slice(b"/dev/pts/");
    name[9] = b'0' + ptyno as u8;
    name[10] = 0;
    let slave = openat(&name[..11], O_RDWR | 0x100);
    if slave < 3 {
        exit(331);
    }
    let one = 1u32;
    if ioctl(master, 0x5420, &one as *const u32 as usize) != 0 {
        exit(332);
    }
    if write_fd(slave, b"pty") != 3 {
        exit(333);
    }
    let mut packet = [0u8; 8];
    let n = read_fd(master, &mut packet);
    if n != 4 || packet[0] != 0 || &packet[1..4] != b"pty" {
        exit(334);
    }
    // With packet mode off, OPOST|ONLCR must turn NL into CR-NL or terminal
    // emulators keep the previous column and print a staircase.
    let zero = 0u32;
    if ioctl(master, 0x5420, &zero as *const u32 as usize) != 0 {
        exit(337);
    }
    if write_fd(slave, b"a\nb\n") != 4 {
        exit(338);
    }
    let mut cooked = [0u8; 8];
    let n = read_fd(master, &mut cooked);
    if n != 6 || &cooked[..6] != b"a\r\nb\r\n" {
        exit(340);
    }
    let _ = close_fd(master);
    let _ = close_fd(slave);

    write(b"[user] ipc: long-path\n");
    // A 66-byte path must resolve; the kernel path buffer used to be 64.
    let long_path = b"/long-directory-name-0123456789abc/long-file-name-0123456789abcdef\0";
    let fd = openat(long_path, 0);
    if fd < 3 {
        exit(335);
    }
    let mut long_buf = [0u8; 16];
    if read_fd(fd, &mut long_buf) != 9 || &long_buf[..9] != b"long-path" {
        exit(336);
    }
    let _ = close_fd(fd);

    write(b"[user] ipc: iovec\n");
    // readv/writev must accept more than the old eight iovecs.
    let mut sv = [0i32; 2];
    if syscall4(199, AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr() as usize) != 0 {
        exit(339);
    }
    let mut src = [0u8; 16];
    let mut iov = [0u8; 16 * 16];
    let mut i = 0;
    while i < 16 {
        src[i] = b'a' + i as u8;
        iov[i * 16..i * 16 + 8]
            .copy_from_slice(&((src.as_ptr() as usize + i) as u64).to_ne_bytes());
        iov[i * 16 + 8..i * 16 + 16].copy_from_slice(&1u64.to_ne_bytes());
        i += 1;
    }
    if syscall3(66, sv[0] as usize, iov.as_ptr() as usize, 16) != 16 {
        exit(340);
    }
    let mut dst = [0u8; 16];
    let mut out_iov = [0u8; 16 * 16];
    i = 0;
    while i < 16 {
        out_iov[i * 16..i * 16 + 8]
            .copy_from_slice(&((dst.as_ptr() as usize + i) as u64).to_ne_bytes());
        out_iov[i * 16 + 8..i * 16 + 16].copy_from_slice(&1u64.to_ne_bytes());
        i += 1;
    }
    if syscall3(65, sv[1] as usize, out_iov.as_ptr() as usize, 16) != 16 || dst != src {
        exit(341);
    }
    let _ = close_fd(sv[0] as isize);
    let _ = close_fd(sv[1] as isize);

    write(b"[user] ipc: sendmsg\n");
    // sendmsg must accept a payload larger than the old 4 KiB limit.
    let mut sv = [0i32; 2];
    if syscall4(199, AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr() as usize) != 0 {
        exit(342);
    }
    let payload = [0x5au8; 8192];
    let mut msg_iov = [0u8; 16];
    msg_iov[0..8].copy_from_slice(&(payload.as_ptr() as usize as u64).to_ne_bytes());
    msg_iov[8..16].copy_from_slice(&(payload.len() as u64).to_ne_bytes());
    let mut msg = [0u8; 56];
    msg[16..24].copy_from_slice(&(msg_iov.as_ptr() as usize as u64).to_ne_bytes());
    msg[24..32].copy_from_slice(&1u64.to_ne_bytes());
    if syscall3(211, sv[0] as usize, msg.as_ptr() as usize, 0) != payload.len() as isize {
        exit(343);
    }
    let mut out = [0u8; 8192];
    let mut out_iov = [0u8; 16];
    out_iov[0..8].copy_from_slice(&(out.as_mut_ptr() as usize as u64).to_ne_bytes());
    out_iov[8..16].copy_from_slice(&(out.len() as u64).to_ne_bytes());
    let mut out_msg = [0u8; 56];
    out_msg[16..24].copy_from_slice(&(out_iov.as_ptr() as usize as u64).to_ne_bytes());
    out_msg[24..32].copy_from_slice(&1u64.to_ne_bytes());
    if syscall3(212, sv[1] as usize, out_msg.as_ptr() as usize, 0) != out.len() as isize
        || out[0] != 0x5a
    {
        exit(344);
    }
    let _ = close_fd(sv[0] as isize);
    let _ = close_fd(sv[1] as isize);

    // A stream sendmsg larger than the staging buffer must return a short
    // count, not EMSGSIZE: Xlib sends large requests (for example
    // _NET_WM_ICON) this way and treats EMSGSIZE as a fatal IO error.
    let mut sv = [0i32; 2];
    if syscall4(199, AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr() as usize) != 0 {
        exit(346);
    }
    let large = [0xa5u8; 20 * 1024];
    let mut large_iov = [0u8; 16];
    large_iov[0..8].copy_from_slice(&(large.as_ptr() as usize as u64).to_ne_bytes());
    large_iov[8..16].copy_from_slice(&(large.len() as u64).to_ne_bytes());
    let mut large_msg = [0u8; 56];
    large_msg[16..24].copy_from_slice(&(large_iov.as_ptr() as usize as u64).to_ne_bytes());
    large_msg[24..32].copy_from_slice(&1u64.to_ne_bytes());
    let sent = syscall3(211, sv[0] as usize, large_msg.as_ptr() as usize, 0);
    if sent != 16 * 1024 {
        exit(347);
    }
    let mut large_out = [0u8; 20 * 1024];
    let mut large_out_iov = [0u8; 16];
    large_out_iov[0..8].copy_from_slice(&(large_out.as_mut_ptr() as usize as u64).to_ne_bytes());
    large_out_iov[8..16].copy_from_slice(&(large_out.len() as u64).to_ne_bytes());
    let mut large_out_msg = [0u8; 56];
    large_out_msg[16..24]
        .copy_from_slice(&(large_out_iov.as_ptr() as usize as u64).to_ne_bytes());
    large_out_msg[24..32].copy_from_slice(&1u64.to_ne_bytes());
    if syscall3(212, sv[1] as usize, large_out_msg.as_ptr() as usize, 0) != 16 * 1024
        || large_out[0] != 0xa5
    {
        exit(348);
    }
    let _ = close_fd(sv[0] as isize);
    let _ = close_fd(sv[1] as isize);

    // recvfrom on a stream socket with a buffer larger than the kernel's
    // staging area must return the available bytes instead of EMSGSIZE.
    // Glycin reads its D-Bus socket this way; a stale EMSGSIZE later
    // surfaced as Xlib's "Fatal IO error 90" in the panel.
    let mut sv = [0i32; 2];
    if syscall4(199, AF_UNIX, SOCK_STREAM | 0x800, 0, sv.as_mut_ptr() as usize) != 0 {
        exit(349);
    }
    let chunk = [0x7eu8; 4096];
    if write_fd(sv[0] as isize, &chunk) != chunk.len() as isize {
        exit(350);
    }
    let mut recv_buf = [0u8; 20 * 1024];
    let received = syscall6(
        207,
        sv[1] as usize,
        recv_buf.as_mut_ptr() as usize,
        recv_buf.len(),
        0,
        0,
        0,
    );
    if received != chunk.len() as isize {
        exit(351);
    }
    if recv_buf[0] != 0x7e || recv_buf[chunk.len() - 1] != 0x7e {
        exit(352);
    }
    let _ = close_fd(sv[0] as isize);
    let _ = close_fd(sv[1] as isize);

    write(b"[user] ipc: pi\n");
    // Priority-inheritance futex: low owns, high waits, medium spins.
    PI_WORD.store(0, Ordering::Release);
    PI_LOW_READY.store(0, Ordering::Release);
    PI_HIGH_WAITING.store(0, Ordering::Release);
    PI_MED_START.store(0, Ordering::Release);
    PI_LOW_DONE.store(0, Ordering::Release);
    PI_HIGH_DONE.store(0, Ordering::Release);
    PI_MED_DONE.store(0, Ordering::Release);
    PI_SEQ.store(0, Ordering::Release);
    let low_stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
    if low_stack <= 0 {
        exit(287);
    }
    if clone(pi_low as usize, low_stack as usize + 64 * 1024, 0, 1) <= 0 {
        exit(288);
    }
    let mut waits = 0;
    while PI_LOW_READY.load(Ordering::Acquire) == 0 && waits < 500 {
        let _ = sleep(1);
        waits += 1;
    }
    if PI_LOW_READY.load(Ordering::Acquire) == 0 {
        exit(289);
    }
    let high_stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
    if high_stack <= 0 {
        exit(290);
    }
    if clone(pi_high as usize, high_stack as usize + 64 * 1024, 0, 1) <= 0 {
        exit(291);
    }
    waits = 0;
    while PI_HIGH_WAITING.load(Ordering::Acquire) == 0 && waits < 500 {
        let _ = sleep(1);
        waits += 1;
    }
    let _ = sleep(50);
    let med_stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
    if med_stack <= 0 {
        exit(292);
    }
    if clone(pi_medium as usize, med_stack as usize + 64 * 1024, 0, 1) <= 0 {
        exit(293);
    }
    PI_MED_START.store(1, Ordering::Release);

    waits = 0;
    while (PI_LOW_DONE.load(Ordering::Acquire) == 0
        || PI_HIGH_DONE.load(Ordering::Acquire) == 0
        || PI_MED_DONE.load(Ordering::Acquire) == 0)
        && waits < 1000
    {
        let _ = sleep(10);
        waits += 1;
    }
    if PI_LOW_DONE.load(Ordering::Acquire) == 0
        || PI_HIGH_DONE.load(Ordering::Acquire) == 0
        || PI_MED_DONE.load(Ordering::Acquire) == 0
    {
        exit(294);
    }
    let low_seq = PI_LOW_SEQ.load(Ordering::Acquire);
    let high_seq = PI_HIGH_SEQ.load(Ordering::Acquire);
    let med_seq = PI_MED_SEQ.load(Ordering::Acquire);
    if low_seq == 0 || high_seq == 0 || med_seq == 0 || !(high_seq < med_seq) {
        exit(295);
    }

    // FUTEX_LOCK_PI2 is an alias for LOCK_PI on this kernel.
    PI2_WORD.store(0, Ordering::Release);
    if futex_pi(pi2_addr(), 13) != 0 {
        exit(361);
    }
    if futex_pi(pi2_addr(), 7) != 0 {
        exit(362);
    }

    // FUTEX_WAIT_REQUEUE_PI / FUTEX_CMP_REQUEUE_PI: a waiter on the
    // condition word must be requeued onto the PI mutex and acquire it.
    PI_RQ_COND.store(0, Ordering::Release);
    PI_RQ_MUTEX.store(0, Ordering::Release);
    PI_RQ_STARTED.store(0, Ordering::Release);
    PI_RQ_DONE.store(0, Ordering::Release);
    PI_RQ_RESULT.store(0, Ordering::Release);
    let rq_stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
    if rq_stack <= 0 {
        exit(377);
    }
    let rq_child = clone(
        pi_requeue_waiter as usize,
        rq_stack as usize + 64 * 1024,
        0,
        1,
    );
    if rq_child <= 0 {
        exit(378);
    }
    let mut rq_spins = 0u32;
    while PI_RQ_STARTED.load(Ordering::Acquire) == 0 {
        let _ = sleep(1);
        rq_spins += 1;
        if rq_spins > 2000 {
            exit(379);
        }
    }
    let mut requeued = 0;
    rq_spins = 0;
    while requeued == 0 {
        let result = futex_cmp_requeue_pi(
            pi_rq_cond_addr(),
            1,
            1,
            pi_rq_mutex_addr(),
            0,
        );
        if result < 0 {
            exit(380);
        }
        requeued = result;
        if requeued == 0 {
            let _ = sleep(1);
            rq_spins += 1;
            if rq_spins > 2000 {
                exit(381);
            }
        }
    }
    rq_spins = 0;
    while PI_RQ_DONE.load(Ordering::Acquire) == 0 {
        let _ = sleep(1);
        rq_spins += 1;
        if rq_spins > 2000 {
            exit(382);
        }
    }
    if PI_RQ_RESULT.load(Ordering::Acquire) != 0 {
        exit(383);
    }
    if PI_RQ_MUTEX.load(Ordering::Acquire) != 0 {
        exit(384);
    }
    write(b"[user] ipc: pi requeue\n");
    let _ = munmap(rq_stack as usize, 64 * 1024);

    // WAIT_BITSET/WAKE_BITSET: a wake with a disjoint bitset must leave the
    // waiter asleep, and a zero bitset is EINVAL.
    FUTEX_BS_WORD.store(0, Ordering::Release);
    FUTEX_BS_STARTED.store(0, Ordering::Release);
    FUTEX_BS_DONE.store(0, Ordering::Release);
    FUTEX_BS_RESULT.store(0, Ordering::Release);
    let bs_stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
    if bs_stack <= 0 {
        exit(395);
    }
    let bs_child = clone(
        futex_bitset_waiter as usize,
        bs_stack as usize + 64 * 1024,
        0,
        1,
    );
    if bs_child <= 0 {
        exit(396);
    }
    let mut bs_spins = 0u32;
    while FUTEX_BS_STARTED.load(Ordering::Acquire) == 0 {
        let _ = sleep(1);
        bs_spins += 1;
        if bs_spins > 2000 {
            exit(397);
        }
    }
    let _ = sleep(20);
    let bs_addr = FUTEX_BS_WORD.as_ptr() as usize;
    if futex_wake_bitset(bs_addr, 1, 0x1) != 0 {
        exit(398);
    }
    if FUTEX_BS_DONE.load(Ordering::Acquire) != 0 {
        exit(399);
    }
    let mut woken = 0;
    bs_spins = 0;
    while woken == 0 {
        woken = futex_wake_bitset(bs_addr, 1, 0x2);
        if woken < 0 {
            exit(400);
        }
        if woken == 0 {
            let _ = sleep(1);
            bs_spins += 1;
            if bs_spins > 2000 {
                exit(401);
            }
        }
    }
    bs_spins = 0;
    while FUTEX_BS_DONE.load(Ordering::Acquire) == 0 {
        let _ = sleep(1);
        bs_spins += 1;
        if bs_spins > 2000 {
            exit(402);
        }
    }
    if FUTEX_BS_RESULT.load(Ordering::Acquire) != 0 {
        exit(403);
    }
    if futex_wake_bitset(bs_addr, 1, 0) != -22 {
        exit(404);
    }
    if futex_wait_bitset(bs_addr, 0, 0) != -22 {
        exit(405);
    }
    let _ = munmap(bs_stack as usize, 64 * 1024);
    write(b"[user] ipc: futex bitset\n");

    // Shared PI futex across address spaces: a forked child owns a futex in
    // a memfd mapping; the parent's TRYLOCK must see that owner even though
    // its address space differs, and the child's exit must publish
    // OWNER_DIED through the shared physical page.
    let rq_shm = syscall3(279, b"canq-pi-shared\0".as_ptr() as usize, 0, 0);
    if rq_shm < 3 || syscall3(46, rq_shm as usize, PAGE_SIZE, 0) != 0 {
        exit(385);
    }
    let rq_map = mmap_shared(PAGE_SIZE, PROT_READ | PROT_WRITE, rq_shm);
    if rq_map <= 0 {
        exit(386);
    }
    let rq_map = rq_map as usize;
    let rq_word = unsafe { &*(rq_map as *const AtomicU32) };
    let rq_go = unsafe { &*((rq_map + 4) as *const AtomicU32) };
    let rq_release = unsafe { &*((rq_map + 8) as *const AtomicU32) };
    rq_word.store(0, Ordering::Release);
    rq_go.store(0, Ordering::Release);
    rq_release.store(0, Ordering::Release);
    let rq_pid = fork();
    if rq_pid < 0 {
        exit(387);
    }
    if rq_pid == 0 {
        if futex_pi(rq_map, 6) != 0 {
            exit(0);
        }
        rq_go.store(1, Ordering::Release);
        let mut spins = 0u32;
        while rq_release.load(Ordering::Acquire) == 0 && spins < 2000 {
            let _ = sleep(1);
            spins += 1;
        }
        // Leave the PI mutex owned; exit must publish OWNER_DIED.
        exit(0);
    }
    let mut rq_spins = 0u32;
    while rq_go.load(Ordering::Acquire) == 0 {
        let _ = sleep(1);
        rq_spins += 1;
        if rq_spins > 2000 {
            exit(388);
        }
    }
    if futex_pi(rq_map, 8) != -11 {
        exit(389);
    }
    rq_release.store(1, Ordering::Release);
    if waitpid(rq_pid, core::ptr::null_mut(), 0) != rq_pid {
        exit(390);
    }
    if rq_word.load(Ordering::Acquire) & 0x4000_0000 == 0 {
        exit(391);
    }
    if futex_pi(rq_map, 6) != -130 {
        exit(392);
    }
    if futex_pi(rq_map, 7) != 0 {
        exit(393);
    }
    if rq_word.load(Ordering::Acquire) != 0 {
        exit(394);
    }
    let _ = munmap(rq_map, PAGE_SIZE);
    let _ = close_fd(rq_shm as isize);
    write(b"[user] ipc: shared pi\n");

    // A PI owner that exits without unlocking must hand the next locker
    // EOWNERDEAD and leave FUTEX_OWNER_DIED set for the cleanup path.
    PI_DEAD_WORD.store(0, Ordering::Release);
    let dead_stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
    if dead_stack <= 0 {
        exit(363);
    }
    let dead_pid = clone(
        pi_dead_owner as usize,
        dead_stack as usize + 64 * 1024,
        0,
        1,
    );
    if dead_pid <= 0 {
        exit(364);
    }
    // The clone thread is not a wait4 child.  Wait for the kernel's exit
    // cleanup to publish OWNER_DIED, then take the futex with EOWNERDEAD.
    let mut spins = 0;
    while PI_DEAD_WORD.load(Ordering::Acquire) & 0x4000_0000 == 0 && spins < 2000 {
        let _ = sleep(1);
        spins += 1;
    }
    if PI_DEAD_WORD.load(Ordering::Acquire) & 0x4000_0000 == 0 {
        exit(365);
    }
    write(b"[user] dead owner observed\n");
    if pi_lock(pi_dead_addr()) != -130 {
        exit(366);
    }
    write(b"[user] dead owner EOWNERDEAD\n");
    if PI_DEAD_WORD.load(Ordering::Acquire) & 0x4000_0000 == 0 {
        exit(367);
    }
    if pi_unlock(pi_dead_addr()) != 0 {
        exit(368);
    }
    write(b"[user] dead owner unlocked\n");
    // Normal robust-list exit: the owner registers a one-entry list and
    // exits; the kernel must mark the futex OWNER_DIED.
    robust_word_clear();
    let robust_stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
    if robust_stack <= 0 {
        exit(373);
    }
    let robust_pid = clone(
        robust_owner as usize,
        robust_stack as usize + 64 * 1024,
        0,
        1,
    );
    if robust_pid <= 0 {
        exit(374);
    }
    let mut spins = 0;
    loop {
        if robust_word() & 0x4000_0000 != 0 {
            break;
        }
        if spins >= 2000 {
            exit(375);
        }
        let _ = sleep(1);
        spins += 1;
    }
    if robust_word() & 0x3fff_ffff != 0 {
        exit(376);
    }
    let _ = munmap(robust_stack as usize, 64 * 1024);

    let _ = munmap(dead_stack as usize, 64 * 1024);
    let _ = munmap(low_stack as usize, 64 * 1024);
    let _ = munmap(high_stack as usize, 64 * 1024);
    let _ = munmap(med_stack as usize, 64 * 1024);

    write(b"[user] ipc: ok\n");
    exit(0);
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    exit(127)
}
