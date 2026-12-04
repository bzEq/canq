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
use core::sync::atomic::{AtomicU64, Ordering};

const SYS_WRITE: usize = 1;
const SYS_EXIT: usize = 2;
const SYS_YIELD: usize = 3;
const SYS_GETPID: usize = 4;
const SYS_TOUCHED: usize = 5;
const SYS_MMAP: usize = 6;
const SYS_MUNMAP: usize = 7;

const PROT_READ: usize = 1;
const PROT_WRITE: usize = 2;
const PAGE_SIZE: usize = 4096;

/// Must match `mm::USER_SCRATCH_VA` in the kernel.
const SCRATCH_VA: usize = 0x1_00a0_0000;
const SCRATCH_MAGIC: u64 = 0x4341_4e51_544c_4231; // "CANQTLB1"

static mut BSS: [u64; 16] = [0; 16];
static DATA: AtomicU64 = AtomicU64::new(0xC0FF_EE00_1234_5678);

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

fn munmap(addr: usize, len: usize) -> isize {
    syscall3(SYS_MUNMAP, addr, len, 0)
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
    if mmap(PAGE_SIZE, 0) >= 0 {
        exit(18);
    }
    if munmap(0, PAGE_SIZE) >= 0 {
        exit(17);
    }

    for _ in 0..3 {
        yield_now();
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
    write(b"[user] mmap test: mapping two pages\n");
    let base = mmap(2 * PAGE_SIZE, PROT_READ | PROT_WRITE);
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

    // Unmap the first page; the second page (zero-filled by mmap) must
    // remain accessible.
    if munmap(base, PAGE_SIZE) != 0 {
        exit(22);
    }
    let second = unsafe { ((base + PAGE_SIZE) as *const u64).read_volatile() };
    if second != 0 {
        exit(23);
    }

    // This access must now fault; the kernel records stval == base.
    unsafe {
        core::ptr::read_volatile(base as *const u64);
    }
    // If the unmap did not take effect, report failure instead of looping.
    exit(24);
}

#[no_mangle]
pub extern "C" fn _start(mode: usize) -> ! {
    match mode {
        0 => normal(),
        1 => fault_test(),
        2 => tlb_test(),
        3 => mmap_test(),
        _ => exit(10),
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    exit(127)
}
