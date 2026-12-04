//! Kernel Sv39 paging wrapper: builds an identity-mapped kernel address
//! space with W^X permissions, enables `satp`, and self-tests it.

use core::arch::asm;
use core::ptr::addr_of;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::cpu::{irq_restore, irq_save, irqs_enabled, this_cpu, CPUS, MAX_CPUS};
use crate::frames;
use crate::sbi;
use crate::paging_core::{
    is_canonical, pte_pa, PageTable, PageTableMemory, PagingError, PteFlags, PAGE_SIZE, PTE_R,
    PTE_V, PTE_W, PTE_X,
};

const UART_BASE: usize = 0x1000_0000;
/// SiFive test finisher used by exit_qemu().
const TEST_BASE: usize = 0x0010_0000;

extern "C" {
    static _stext: u8;
    static _etext: u8;
    static _srodata: u8;
    static _erodata: u8;
    static _sdata: u8;
}

static ROOT: AtomicUsize = AtomicUsize::new(0);

// TLB shootdown state.  One request at a time (SD_BUSY); the request is
// published with a seqlock (SD_SEQ odd while being written) so an IPI
// handler never observes a torn {gen, mask, va} snapshot.
static SD_BUSY: AtomicBool = AtomicBool::new(false);
static SD_SEQ: AtomicU64 = AtomicU64::new(0);
static SD_GEN: AtomicU64 = AtomicU64::new(0);
static SD_VA: AtomicUsize = AtomicUsize::new(0);
static SD_ASID: AtomicUsize = AtomicUsize::new(0);
static SD_MASK: AtomicUsize = AtomicUsize::new(0);
static SD_PENDING: AtomicUsize = AtomicUsize::new(0);
static SD_ACKED: [AtomicU64; MAX_CPUS] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

pub(crate) struct KernelMem;

impl PageTableMemory for KernelMem {
    fn alloc_table(&mut self) -> Option<usize> {
        let frame = frames::alloc_frame()?;
        let addr = frame.address();
        // Freshly allocated frames may contain old data; the walker requires
        // a zeroed table.
        unsafe {
            core::ptr::write_bytes(addr as *mut u8, 0, PAGE_SIZE);
        }
        Some(addr)
    }

    fn read_pte(&self, table: usize, index: usize) -> u64 {
        unsafe { core::ptr::read_volatile((table as *const u64).add(index)) }
    }

    fn write_pte(&mut self, table: usize, index: usize, pte: u64) {
        unsafe {
            core::ptr::write_volatile((table as *mut u64).add(index), pte);
        }
    }
}

fn map_range(
    pt: &PageTable,
    mem: &mut KernelMem,
    start: usize,
    end: usize,
    flags: PteFlags,
) -> Result<(), PagingError> {
    let mut va = start & !(PAGE_SIZE - 1);
    let end = (end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    while va < end {
        pt.map(mem, va, va, flags)?;
        va += PAGE_SIZE;
    }
    Ok(())
}

fn protect_range(
    pt: &PageTable,
    mem: &mut KernelMem,
    start: usize,
    end: usize,
    flags: PteFlags,
) -> Result<(), PagingError> {
    let mut va = start & !(PAGE_SIZE - 1);
    let end = (end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    while va < end {
        pt.protect(mem, va, flags)?;
        va += PAGE_SIZE;
    }
    Ok(())
}

/// Build the kernel page table.  Called on the boot hart before enabling
/// paging; page-table frames come from the physical frame allocator.
pub fn init() {
    let mut mem = KernelMem;
    let pt = PageTable::new(&mut mem).expect("paging: out of memory for the root table");

    // Identity map all of RAM, then tighten permissions to W^X.
    map_range(
        &pt,
        &mut mem,
        frames::MEMORY_START,
        frames::MEMORY_END,
        PteFlags::kernel_rw(),
    )
    .expect("paging: map RAM");

    // Device pages used by the kernel (SiFive test finisher and UART).
    map_range(
        &pt,
        &mut mem,
        TEST_BASE,
        TEST_BASE + PAGE_SIZE,
        PteFlags::kernel_rw(),
    )
    .expect("paging: map test device");
    map_range(
        &pt,
        &mut mem,
        UART_BASE,
        UART_BASE + PAGE_SIZE,
        PteFlags::kernel_rw(),
    )
    .expect("paging: map UART");

    let stext = addr_of!(_stext) as usize;
    let etext = addr_of!(_etext) as usize;
    let srodata = addr_of!(_srodata) as usize;
    let erodata = addr_of!(_erodata) as usize;
    protect_range(&pt, &mut mem, stext, etext, PteFlags::kernel_rx())
        .expect("paging: protect text");
    protect_range(&pt, &mut mem, srodata, erodata, PteFlags::kernel_ro())
        .expect("paging: protect rodata");

    ROOT.store(pt.root(), Ordering::Release);
}

pub fn kernel_root() -> usize {
    ROOT.load(Ordering::Acquire)
}

/// Load a page table into `satp` (Sv39).  ASID 0 is reserved for the kernel;
/// per-process address spaces use a non-zero ASID so a switch does not need a
/// global TLB flush.
pub fn load_as(root: usize, asid: u16) {
    assert!(root != 0 && root % PAGE_SIZE == 0, "invalid root page table");
    let satp = (8usize << 60) | ((asid as usize) << 44) | (root >> 12);
    unsafe {
        asm!("csrw satp, {}", in(reg) satp, options(nostack));
    }
}

/// Install the shared kernel page table on the current hart.
pub fn enable() {
    let root = ROOT.load(Ordering::Acquire);
    assert!(root != 0, "paging::enable called before init");
    load_as(root, 0);
    flush_tlb();
}

pub fn flush_tlb() {
    unsafe {
        asm!("sfence.vma", options(nostack));
    }
}

/// Flush every non-global entry of one ASID on the current hart.  Global
/// mappings (the shared kernel) are intentionally left alone.
pub fn flush_asid(asid: u16) {
    assert!(asid != 0, "ASID 0 is the kernel address space");
    unsafe {
        asm!("sfence.vma zero, {}", in(reg) (asid as usize), options(nostack));
    }
}

fn flush_page_asid(va: usize, asid: u16) {
    if asid == 0 {
        // The kernel address space also has global mappings; rs2 = x0 is the
        // only form that flushes those.
        unsafe {
            asm!("sfence.vma {}, zero", in(reg) va, options(nostack));
        }
    } else {
        unsafe {
            asm!("sfence.vma {}, {}", in(reg) va, in(reg) (asid as usize), options(nostack));
        }
    }
}

pub fn map_page(va: usize, pa: usize, flags: PteFlags) -> Result<(), PagingError> {
    let root = ROOT.load(Ordering::Acquire);
    let pt = PageTable::from_root(root);
    let mut mem = KernelMem;
    pt.map(&mut mem, va, pa, flags)
}

pub(crate) fn online_mask() -> usize {
    let mut mask = 0usize;
    for h in 0..MAX_CPUS {
        if CPUS[h].online.load(Ordering::Acquire) {
            mask |= 1usize << h;
        }
    }
    mask
}

/// Unmap a kernel page and synchronize TLB state across all online harts.
/// The caller must have IRQs enabled (task context) and must not free the
/// underlying frame until this returns.
pub fn unmap_page(va: usize) -> Result<u64, PagingError> {
    let root = ROOT.load(Ordering::Acquire);
    let pt = PageTable::from_root(root);
    let mut mem = KernelMem;
    let old = pt.unmap(&mut mem, va)?;
    shootdown(va, 0, online_mask());
    Ok(old)
}

/// Invalidate `va` for `asid` on every hart in `mask`, including the
/// initiator, and wait for all acknowledgements.
///
/// ASID 0 means the kernel address space and flushes all ASIDs (including
/// global mappings); a non-zero ASID only flushes that process's entries.
pub(crate) fn shootdown(va: usize, asid: u16, mask: usize) {
    assert!(va % PAGE_SIZE == 0);
    assert!(irqs_enabled(), "shootdown requires IRQs enabled");
    let me = this_cpu().id as usize;
    assert!(mask & (1usize << me) != 0, "shootdown mask must include self");

    while SD_BUSY
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }

    let pending = mask.count_ones() as usize;

    // Make the caller's PTE update visible before any hart is asked to
    // flush (the target may rewalk the table immediately afterwards).
    unsafe {
        asm!("fence rw, rw", options(nostack));
    }

    // Publish the request atomically with respect to local preemption;
    // remote handlers are still protected by the seqlock.
    let flags = irq_save();
    let seq = SD_SEQ.load(Ordering::Relaxed);
    SD_SEQ.store(seq.wrapping_add(1), Ordering::Relaxed); // odd: writing
    SD_VA.store(va, Ordering::Relaxed);
    SD_ASID.store(asid as usize, Ordering::Relaxed);
    SD_MASK.store(mask, Ordering::Relaxed);
    SD_PENDING.store(pending, Ordering::Relaxed);
    let gen = SD_GEN.load(Ordering::Relaxed).wrapping_add(1);
    SD_GEN.store(gen, Ordering::Release);
    SD_SEQ.store(seq.wrapping_add(2), Ordering::Release); // even: published
    irq_restore(flags);

    let ipi_mask = mask & !(1usize << me);
    if ipi_mask != 0 {
        sbi::send_ipi(ipi_mask);
    }

    // Local flush and self-ack (included in `pending`).
    handle_shootdown_ipi();

    while SD_PENDING.load(Ordering::Acquire) != 0 {
        core::hint::spin_loop();
    }
    SD_BUSY.store(false, Ordering::Release);
}

/// Called from the supervisor-software-interrupt (IPI) trap path.
pub fn handle_shootdown_ipi() {
    let me = this_cpu().id as usize;
    loop {
        let s1 = SD_SEQ.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            continue; // writer in progress
        }
        let gen = SD_GEN.load(Ordering::Acquire);
        if gen == 0 {
            return;
        }
        if SD_ACKED[me].load(Ordering::Relaxed) == gen {
            return;
        }
        let mask = SD_MASK.load(Ordering::Relaxed);
        if (mask >> me) & 1 == 0 {
            return; // this hart was not targeted by this request
        }
        let va = SD_VA.load(Ordering::Relaxed);
        let asid = SD_ASID.load(Ordering::Relaxed) as u16;
        if SD_SEQ.load(Ordering::Acquire) != s1 {
            continue; // snapshot torn by a new request
        }
        flush_page_asid(va, asid);
        SD_ACKED[me].store(gen, Ordering::Relaxed);
        SD_PENDING.fetch_sub(1, Ordering::Release);
        return;
    }
}

/// Boot-time checks: permissions of known ranges, then map/touch/unmap a
/// scratch page to exercise the MMU and the TLB flush path.
pub fn self_test() {
    let root = ROOT.load(Ordering::Acquire);
    let pt = PageTable::from_root(root);
    let mem = KernelMem;

    let stext = addr_of!(_stext) as usize;
    let (pa, flags) = pt.translate(&mem, stext).expect("paging: text unmapped");
    assert_eq!(pa, stext);
    assert!(flags.executable() && !flags.writable());

    let sdata = addr_of!(_sdata) as usize;
    let (pa, flags) = pt.translate(&mem, sdata).expect("paging: data unmapped");
    assert_eq!(pa, sdata);
    assert!(flags.writable() && !flags.executable());

    let (pa, flags) = pt.translate(&mem, UART_BASE).expect("paging: UART unmapped");
    assert_eq!(pa, UART_BASE);
    assert!(flags.writable() && !flags.executable());

    assert!(pt.translate(&mem, 0x4000_0000).is_none());

    let frame = frames::alloc_frame().expect("paging self-test: scratch frame");
    let va = 0x4000_0000;
    let mut mem = KernelMem;
    pt.map(&mut mem, va, frame.address(), PteFlags::kernel_rw())
        .expect("paging self-test: map scratch");
    flush_tlb();

    let p = va as *mut u64;
    unsafe {
        p.write_volatile(0xA5A5_5A5A_DEAD_BEEF);
        assert_eq!(p.read_volatile(), 0xA5A5_5A5A_DEAD_BEEF);
    }

    // User mappings are not accessible from S-mode (SUM=0); only inspect
    // the flags here.
    pt.protect(&mut mem, va, PteFlags::user_rw())
        .expect("paging self-test: protect user");
    flush_tlb();
    let (got, flags) = pt.translate(&mem, va).expect("paging: scratch unmapped");
    assert_eq!(got, frame.address());
    assert!(flags.user() && flags.writable() && !flags.executable());

    let old = pt.unmap(&mut mem, va).expect("paging self-test: unmap scratch");
    assert_eq!(pte_pa(old), frame.address());
    flush_tlb();
    assert!(pt.translate(&mem, va).is_none());

    // W^X must be rejected before any table allocation.
    let bad = PteFlags::new(PTE_V | PTE_R | PTE_W | PTE_X);
    assert_eq!(
        pt.map(&mut mem, va + PAGE_SIZE, frame.address(), bad),
        Err(PagingError::InvalidFlags)
    );

    frames::free_frame(frame).expect("paging self-test: free scratch frame");
    assert!(is_canonical(va));

    crate::println!("[paging] self-test ok: Sv39 enabled, W^X + map/unmap verified");
}
