//! User mode: ELF loading, syscalls, and the user-mode self-tests.
//!
//! The user program is built by `build.rs` into a separate ELF and embedded
//! in the kernel image.  A process consists of an `AddressSpace`, a kernel
//! stack, and a trap frame that `enter_user` restores before `sret`.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::console;
use crate::cpu::MAX_CPUS;
use crate::frames;
use crate::mm::{self, AddressSpace, MmapError};
use crate::paging_core::{pte_pa, PagingError, PteFlags, PAGE_SIZE};
use crate::sched::{self, current_task, task_exit, Task, PRIO_MED};
use crate::trap::{TrapFrame, SSTATUS_SPIE, SSTATUS_SUM};

static USER_ELF: &[u8] = include_bytes!(env!("USER_ELF"));

const MODE_NORMAL: usize = 0;
const MODE_FAULT: usize = 1;
const MODE_TLB: usize = 2;
const MODE_MMAP: usize = 3;

const SCRATCH_MAGIC: u64 = 0x4341_4e51_544c_4231; // "CANQTLB1"

const SYS_WRITE: usize = 1;
const SYS_EXIT: usize = 2;
const SYS_YIELD: usize = 3;
const SYS_GETPID: usize = 4;
const SYS_TOUCHED: usize = 5;
const SYS_MMAP: usize = 6;
const SYS_MUNMAP: usize = 7;

const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ENOMEM: isize = -12;
const ENOSYS: isize = -38;

const MAX_USER_WRITE: usize = 256;

static USER_DONE: AtomicUsize = AtomicUsize::new(0);
static USER_ECALLS: AtomicUsize = AtomicUsize::new(0);
static USER_FAULTS: AtomicUsize = AtomicUsize::new(0);
static USER_EXIT_CODE: AtomicUsize = AtomicUsize::new(usize::MAX);
static LAST_FAULT_STVAL: AtomicUsize = AtomicUsize::new(0);
static LAST_MMAP_VA: AtomicUsize = AtomicUsize::new(0);
static TLB_TOUCHED: AtomicBool = AtomicBool::new(false);

// ---- ELF loader -----------------------------------------------------------

const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;

fn section<'a>(elf: &'a [u8], off: usize, len: usize) -> Result<&'a [u8], &'static str> {
    let end = off.checked_add(len).ok_or("ELF offset overflow")?;
    elf.get(off..end).ok_or("truncated ELF")
}

fn rd16(elf: &[u8], off: usize) -> Result<u16, &'static str> {
    let s = section(elf, off, 2)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn rd32(elf: &[u8], off: usize) -> Result<u32, &'static str> {
    let s = section(elf, off, 4)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn rd64(elf: &[u8], off: usize) -> Result<u64, &'static str> {
    let s = section(elf, off, 8)?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn segment_flags(pflags: u32) -> Result<PteFlags, &'static str> {
    if pflags & PF_X != 0 && pflags & PF_W != 0 {
        return Err("W+X segment");
    }
    if pflags & PF_X != 0 {
        Ok(PteFlags::user_rx())
    } else if pflags & PF_W != 0 {
        Ok(PteFlags::user_rw())
    } else {
        Ok(PteFlags::user_ro())
    }
}

unsafe fn load_segments(
    as_: *mut AddressSpace,
    elf: &[u8],
    phoff: usize,
    phentsize: usize,
    phnum: usize,
    entry: usize,
) -> Result<(), &'static str> {
    let mut i = 0;
    while i < phnum {
        let off = phoff + i * phentsize;
        let p_type = rd32(elf, off)?;
        if p_type != PT_LOAD {
            i += 1;
            continue;
        }

        let p_flags = rd32(elf, off + 4)?;
        let p_offset = rd64(elf, off + 8)? as usize;
        let p_vaddr = rd64(elf, off + 16)? as usize;
        let p_filesz = rd64(elf, off + 32)? as usize;
        let p_memsz = rd64(elf, off + 40)? as usize;

        if p_filesz > p_memsz {
            return Err("segment filesz > memsz");
        }
        let vend = p_vaddr.checked_add(p_memsz).ok_or("segment overflow")?;
        if p_vaddr < mm::USER_BASE || vend > mm::USER_LIMIT {
            return Err("segment outside user window");
        }
        let fend = p_offset.checked_add(p_filesz).ok_or("segment offset overflow")?;
        if fend > elf.len() {
            return Err("segment outside ELF");
        }
        let flags = segment_flags(p_flags)?;

        let mut va = p_vaddr & !(PAGE_SIZE - 1);
        let end = (vend + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        while va < end {
            let frame = frames::alloc_frame().ok_or("out of frames")?;
            let pa = frame.address();
            core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);

            let copy_start = va.max(p_vaddr);
            let copy_end = (va + PAGE_SIZE).min(p_vaddr + p_filesz);
            if copy_start < copy_end {
                let src = p_offset + (copy_start - p_vaddr);
                let n = copy_end - copy_start;
                core::ptr::copy_nonoverlapping(
                    elf.as_ptr().add(src),
                    (pa + (copy_start - va)) as *mut u8,
                    n,
                );
            }

            if let Err(e) = (*as_).map(va, pa, flags) {
                let _ = frames::free_frame(frame);
                return Err(match e {
                    PagingError::AlreadyMapped => "overlapping ELF segments",
                    _ => "failed to map ELF segment",
                });
            }
            va += PAGE_SIZE;
        }
        i += 1;
    }

    let entry_ok = (*as_)
        .translate(entry)
        .map_or(false, |(_, f)| f.user() && f.executable());
    if !entry_ok {
        return Err("entry is not executable");
    }
    Ok(())
}

unsafe fn map_stack(as_: *mut AddressSpace) -> Result<(), &'static str> {
    let top = mm::USER_STACK_TOP;
    let guard = top - (mm::USER_STACK_PAGES + 1) * PAGE_SIZE;
    if (*as_).translate(guard).is_some() {
        return Err("stack guard overlaps image");
    }

    let mut va = top - mm::USER_STACK_PAGES * PAGE_SIZE;
    while va < top {
        if (*as_).translate(va).is_some() {
            return Err("stack overlaps image");
        }
        let frame = frames::alloc_frame().ok_or("out of frames")?;
        let pa = frame.address();
        core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);
        if (*as_).map(va, pa, PteFlags::user_rw()).is_err() {
            let _ = frames::free_frame(frame);
            return Err("failed to map user stack");
        }
        va += PAGE_SIZE;
    }
    Ok(())
}

pub fn load_image(elf: &[u8]) -> Result<*mut AddressSpace, &'static str> {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" {
        return Err("not an ELF");
    }
    if elf[4] != 2 || elf[5] != 1 {
        return Err("expected ELF64 little-endian");
    }
    if rd16(elf, 16)? != 2 {
        return Err("expected ET_EXEC");
    }
    if rd16(elf, 18)? != 243 {
        return Err("expected RISC-V ELF");
    }

    let entry = rd64(elf, 24)? as usize;
    let phoff = rd64(elf, 32)? as usize;
    let phentsize = rd16(elf, 54)? as usize;
    let phnum = rd16(elf, 56)? as usize;
    if phentsize != 56 || phnum == 0 || phnum > 16 {
        return Err("bad program header table");
    }
    let ph_end = phentsize
        .checked_mul(phnum)
        .and_then(|n| phoff.checked_add(n))
        .ok_or("program header overflow")?;
    if ph_end > elf.len() {
        return Err("program headers truncated");
    }

    let as_ = AddressSpace::new().ok_or("out of frames for address space")?;
    let result = unsafe {
        load_segments(as_, elf, phoff, phentsize, phnum, entry)
            .and_then(|_| map_stack(as_))
    };
    if let Err(e) = result {
        unsafe { AddressSpace::destroy(as_) };
        return Err(e);
    }

    unsafe {
        (*as_).entry = entry;
        (*as_).stack_top = mm::USER_STACK_TOP;
    }
    Ok(as_)
}

// ---- syscalls and traps ---------------------------------------------------

pub fn spawn_user_on(
    cpu: usize,
    name: &'static str,
    as_: *mut AddressSpace,
    mode: usize,
    prio: u8,
) -> *mut Task {
    sched::spawn_with_mm(cpu, name, user_entry, mode, prio, as_)
}

extern "C" fn user_entry(mode: usize) {
    let t = current_task();
    let as_ = unsafe { (*t).mm };
    assert!(!as_.is_null(), "user task without address space");
    let as_ = unsafe { &*as_ };

    let mut frame = TrapFrame {
        regs: [0; 32],
        sepc: as_.entry,
        // SPP = 0 (return to U), SPIE = 1 (enable interrupts in U).
        sstatus: SSTATUS_SPIE,
        scause: 0,
        stval: 0,
    };
    frame.regs[2] = as_.stack_top;
    frame.regs[10] = mode;
    unsafe { crate::trap::enter_user(&mut frame) }
}

fn copy_from_user(ptr: usize, dst: &mut [u8]) -> Result<(), isize> {
    let len = dst.len();
    let end = ptr.checked_add(len).ok_or(EFAULT)?;
    if ptr < mm::USER_BASE || end > mm::USER_LIMIT {
        return Err(EFAULT);
    }
    if len == 0 {
        return Ok(());
    }

    let t = current_task();
    let as_ = unsafe { (*t).mm };
    if as_.is_null() {
        return Err(EFAULT);
    }

    let mut page = ptr & !(PAGE_SIZE - 1);
    while page < end {
        let mapped = unsafe { (*as_).translate(page) };
        match mapped {
            Some((_, flags)) if flags.user() && flags.readable() => {}
            _ => return Err(EFAULT),
        }
        page += PAGE_SIZE;
    }

    unsafe {
        asm!("csrs sstatus, {}", in(reg) SSTATUS_SUM, options(nostack));
        let mut i = 0;
        while i < len {
            dst[i] = core::ptr::read_volatile((ptr + i) as *const u8);
            i += 1;
        }
        asm!("csrc sstatus, {}", in(reg) SSTATUS_SUM, options(nostack));
    }
    Ok(())
}

fn sys_write(ptr: usize, len: usize) -> isize {
    if len == 0 {
        return 0;
    }
    if len > MAX_USER_WRITE {
        return EINVAL;
    }
    let mut buf = [0u8; MAX_USER_WRITE];
    match copy_from_user(ptr, &mut buf[..len]) {
        Ok(()) => {
            console::write_bytes(&buf[..len]);
            len as isize
        }
        Err(e) => e,
    }
}

fn mmap_errno(error: MmapError) -> isize {
    match error {
        MmapError::NoSpace => ENOMEM,
        MmapError::Invalid | MmapError::AddressInUse | MmapError::NotMapped => EINVAL,
    }
}

fn sys_mmap(len: usize, prot: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    match unsafe { (*as_).mmap(len, prot) } {
        Ok(va) => {
            LAST_MMAP_VA.store(va, Ordering::Release);
            va as isize
        }
        Err(e) => mmap_errno(e),
    }
}

fn sys_munmap(addr: usize, len: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    // Trap entry clears SIE.  munmap frees pages and therefore needs the
    // per-mm shootdown, which requires IRQs enabled.  The task may be
    // preempted inside this section like any other syscall.
    crate::cpu::enable_irqs();
    let result = unsafe { (*as_).munmap(addr, len) };
    crate::cpu::disable_irqs();
    match result {
        Ok(()) => 0,
        Err(e) => mmap_errno(e),
    }
}

pub fn handle_ecall(frame: &mut TrapFrame) {
    debug_assert_eq!(frame.scause, 8);
    USER_ECALLS.fetch_add(1, Ordering::Relaxed);

    let nr = frame.regs[17];
    let a0 = frame.regs[10];
    let a1 = frame.regs[11];

    let ret = match nr {
        SYS_WRITE => sys_write(a0, a1),
        SYS_EXIT => {
            USER_EXIT_CODE.store(a0, Ordering::Release);
            USER_DONE.fetch_add(1, Ordering::Release);
            crate::println!("[user] exit code={a0}");
            task_exit();
        }
        SYS_YIELD => {
            sched::yield_now();
            0
        }
        SYS_GETPID => unsafe { (*current_task()).id as isize },
        SYS_TOUCHED => {
            TLB_TOUCHED.store(true, Ordering::Release);
            0
        }
        SYS_MMAP => sys_mmap(a0, a1),
        SYS_MUNMAP => sys_munmap(a0, a1),
        _ => ENOSYS,
    };

    frame.regs[10] = ret as usize;
    frame.sepc += 4; // ecall is always a 4-byte instruction
}

pub fn handle_user_fault(frame: &TrapFrame) -> ! {
    USER_FAULTS.fetch_add(1, Ordering::Relaxed);
    LAST_FAULT_STVAL.store(frame.stval, Ordering::Release);
    USER_DONE.fetch_add(1, Ordering::Release);
    crate::println!(
        "[user] fatal trap: scause={:#x} sepc={:#x} stval={:#x} (task killed)",
        frame.scause,
        frame.sepc,
        frame.stval
    );
    task_exit()
}

// ---- self-tests -----------------------------------------------------------

fn wait_for_user(n: usize) {
    while USER_DONE.load(Ordering::Acquire) < n {
        sched::yield_now();
    }
    // Wait until the next task has reaped the dead task's address space and
    // kernel stack, so frame accounting is stable.
    while mm::reaped_count() < n {
        sched::yield_now();
    }
}

pub fn run_tests() {
    assert!(MAX_CPUS >= 3, "user tests need at least three harts");
    let baseline = frames::stats();
    crate::println!(
        "[user] embedded user ELF: {} bytes; testing U-mode on CPUs 1 and 2",
        USER_ELF.len()
    );

    // ---- normal user program ----
    let as1 = load_image(USER_ELF).expect("user: load normal image");
    spawn_user_on(1, "user-normal", as1, MODE_NORMAL, PRIO_MED);
    wait_for_user(1);
    let exit = USER_EXIT_CODE.load(Ordering::Acquire);
    assert_eq!(exit, 0, "user: normal program exit code {exit}");
    assert_eq!(USER_FAULTS.load(Ordering::Acquire), 0, "user: normal fault");
    let ecalls = USER_ECALLS.load(Ordering::Acquire);
    assert!(ecalls >= 6, "user: expected several syscalls, got {ecalls}");
    crate::println!("[user] normal program exited 0 after {ecalls} syscalls");

    // ---- user page fault ----
    let as2 = load_image(USER_ELF).expect("user: load fault image");
    spawn_user_on(2, "user-fault", as2, MODE_FAULT, PRIO_MED);
    wait_for_user(2);
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        1,
        "user: expected exactly one fault"
    );
    assert_eq!(
        LAST_FAULT_STVAL.load(Ordering::Acquire),
        0x8000_0000,
        "user: wrong fault address"
    );
    crate::println!("[user] kernel-memory store from U-mode trapped and killed the task");

    // ---- per-mm TLB shootdown ----
    let as3 = load_image(USER_ELF).expect("user: load TLB image");
    let scratch = frames::alloc_frame().expect("user: scratch frame");
    unsafe {
        (scratch.address() as *mut u64).write_volatile(SCRATCH_MAGIC);
        (*as3)
            .map(mm::USER_SCRATCH_VA, scratch.address(), PteFlags::user_rw())
            .expect("user: map scratch");
    }
    TLB_TOUCHED.store(false, Ordering::Release);
    spawn_user_on(1, "user-tlb", as3, MODE_TLB, PRIO_MED);
    while !TLB_TOUCHED.load(Ordering::Acquire) {
        if USER_DONE.load(Ordering::Acquire) >= 3 {
            panic!("user: TLB task exited before touching the scratch page");
        }
        sched::yield_now();
    }

    let old = unsafe { (*as3).unmap(mm::USER_SCRATCH_VA) }.expect("user: unmap scratch");
    assert_eq!(pte_pa(old), scratch.address());
    frames::free_frame(scratch).expect("user: free scratch frame");
    crate::println!(
        "[paging] per-mm TLB shootdown ok (ASID {})",
        unsafe { (*as3).asid() }
    );

    wait_for_user(3);
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        2,
        "user: TLB test did not fault after unmap"
    );
    assert_eq!(
        LAST_FAULT_STVAL.load(Ordering::Acquire),
        mm::USER_SCRATCH_VA,
        "user: TLB test faulted at the wrong address"
    );
    crate::println!("[user] TLB test faulted only after the shootdown");

    // ---- runtime mmap/munmap ----
    let as4 = load_image(USER_ELF).expect("user: load mmap image");
    spawn_user_on(2, "user-mmap", as4, MODE_MMAP, PRIO_MED);
    wait_for_user(4);
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        3,
        "user: mmap test did not fault after munmap"
    );
    let mmap_va = LAST_MMAP_VA.load(Ordering::Acquire);
    assert!(
        mmap_va >= mm::USER_MMAP_BASE,
        "user: mmap returned {mmap_va:#x}, below the mmap window"
    );
    assert_eq!(
        LAST_FAULT_STVAL.load(Ordering::Acquire),
        mmap_va,
        "user: mmap test faulted at the wrong address"
    );
    crate::println!(
        "[user] mmap/munmap test: mapped 2 pages, unmapped the first, faulted at {mmap_va:#x}"
    );

    let after = frames::stats();
    assert_eq!(after, baseline, "user: frame accounting drifted");
    crate::println!(
        "[user] all user-mode tests passed; frames free={} allocated={} reserved={}",
        after.0,
        after.1,
        after.2
    );
}
