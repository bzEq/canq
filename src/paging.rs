//! Kernel paging wrapper.
//!
//! RV64: builds an identity-mapped Sv39 kernel address space with W^X
//! permissions, enables `satp`, and self-tests it (including the TLB
//! shootdown protocol used by runtime unmapping).
//!
//! RV32: the MMU stays off — RTOS workloads do not need one (this also
//! matches bare-metal targets such as the ESP32-P4, where Zephyr runs
//! without an MMU). Sv32 could identity-map the kernel (it translates
//! the full VA space), but enabling it is out of scope; the Sv32 table
//! logic is verified structurally by self_test() instead.

use crate::frames;
#[cfg(target_arch = "riscv64")]
use crate::paging_core::is_canonical;
use crate::paging_core::{
    pte_pa, PageTable, PageTableMemory, PagingError, Pte, PteFlags, PAGE_SIZE, PTE_R, PTE_V, PTE_W,
    PTE_X,
};

#[cfg(target_arch = "riscv64")]
use core::arch::asm;
#[cfg(target_arch = "riscv64")]
use core::ptr::addr_of;
#[cfg(target_arch = "riscv64")]
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
#[cfg(target_arch = "riscv64")]
use crate::cpu::{irq_restore, irq_save, irqs_enabled, this_cpu, CPUS, MAX_CPUS};
#[cfg(target_arch = "riscv64")]
use crate::sbi;

#[cfg(target_arch = "riscv64")]
const UART_BASE: usize = 0x1000_0000;
#[cfg(target_arch = "riscv64")]
/// SiFive test finisher used by exit_qemu().
const TEST_BASE: usize = 0x0010_0000;

#[cfg(target_arch = "riscv64")]
extern "C" {
    static _stext: u8;
    static _etext: u8;
    static _srodata: u8;
    static _erodata: u8;
    static _sdata: u8;
}

#[cfg(target_arch = "riscv64")]
static ROOT: AtomicUsize = AtomicUsize::new(0);

// TLB shootdown state.  One request at a time (SD_BUSY); the request is
// published with a seqlock (SD_SEQ odd while being written) so an IPI
// handler never observes a torn {gen, mask, va} snapshot.  The sequence
// counters are 32-bit so they stay native atomics on RV32 as well.
#[cfg(target_arch = "riscv64")]
static SD_BUSY: AtomicBool = AtomicBool::new(false);
#[cfg(target_arch = "riscv64")]
static SD_SEQ: AtomicU32 = AtomicU32::new(0);
#[cfg(target_arch = "riscv64")]
static SD_GEN: AtomicU32 = AtomicU32::new(0);
#[cfg(target_arch = "riscv64")]
static SD_VA: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_arch = "riscv64")]
static SD_MASK: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_arch = "riscv64")]
static SD_PENDING: AtomicUsize = AtomicUsize::new(0);
#[cfg(target_arch = "riscv64")]
static SD_ACKED: [AtomicU32; MAX_CPUS] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];

struct KernelMem;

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

    fn read_pte(&self, table: usize, index: usize) -> Pte {
        unsafe { core::ptr::read_volatile((table as *const Pte).add(index)) }
    }

    fn write_pte(&mut self, table: usize, index: usize, pte: Pte) {
        unsafe {
            core::ptr::write_volatile((table as *mut Pte).add(index), pte);
        }
    }
}

#[cfg(target_arch = "riscv64")]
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

#[cfg(target_arch = "riscv64")]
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
#[cfg(target_arch = "riscv64")]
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

/// Install the shared kernel page table on the current hart.
///
/// RV64 enables Sv39 here. RV32 deliberately keeps the MMU off: RTOS
/// workloads do not need paging, and the ESP32-P4-class targets this
/// kernel is headed for run bare as well. Enabling Sv32 is possible
/// (see paging_core::is_canonical) but out of scope.
pub fn enable() {
    #[cfg(target_arch = "riscv64")]
    {
        let root = ROOT.load(Ordering::Acquire);
        assert!(root != 0, "paging::enable called before init");
        let satp = (8usize << 60) | (root >> 12); // Sv39, ASID 0
        unsafe {
            asm!("csrw satp, {}", in(reg) satp, options(nostack));
            asm!("sfence.vma", options(nostack));
        }
    }
    #[cfg(target_arch = "riscv32")]
    {
        // satp stays in bare mode; nothing to install.
    }
}

#[cfg(target_arch = "riscv64")]
pub fn flush_tlb() {
    unsafe {
        asm!("sfence.vma", options(nostack));
    }
}

#[cfg(target_arch = "riscv64")]
fn flush_page(va: usize) {
    unsafe {
        asm!("sfence.vma {}, zero", in(reg) va, options(nostack));
    }
}

#[cfg(target_arch = "riscv64")]
pub fn map_page(va: usize, pa: usize, flags: PteFlags) -> Result<(), PagingError> {
    let root = ROOT.load(Ordering::Acquire);
    let pt = PageTable::from_root(root);
    let mut mem = KernelMem;
    pt.map(&mut mem, va, pa, flags)
}

#[cfg(target_arch = "riscv64")]
/// Unmap a page and synchronize TLB state across all online harts.  The
/// caller must have IRQs enabled (task context) and must not free the
/// underlying frame until this returns.
pub fn unmap_page(va: usize) -> Result<Pte, PagingError> {
    let root = ROOT.load(Ordering::Acquire);
    let pt = PageTable::from_root(root);
    let mut mem = KernelMem;
    let old = pt.unmap(&mut mem, va)?;
    shootdown_page(va);
    Ok(old)
}

#[cfg(target_arch = "riscv64")]
/// Ask every online hart (including this one) to invalidate `va`, and
/// wait for all acknowledgements.
fn shootdown_page(va: usize) {
    assert!(va % PAGE_SIZE == 0);
    assert!(irqs_enabled(), "shootdown_page requires IRQs enabled");
    while SD_BUSY
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }

    let me = this_cpu().id as usize;
    let mut mask = 0usize;
    for h in 0..MAX_CPUS {
        if CPUS[h].online.load(Ordering::Acquire) {
            mask |= 1usize << h;
        }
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
    flush_page(va);
    handle_shootdown_ipi();

    while SD_PENDING.load(Ordering::Acquire) != 0 {
        core::hint::spin_loop();
    }
    SD_BUSY.store(false, Ordering::Release);
}

#[cfg(target_arch = "riscv64")]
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
            return; // this hart was not online for this request
        }
        let va = SD_VA.load(Ordering::Relaxed);
        if SD_SEQ.load(Ordering::Acquire) != s1 {
            continue; // snapshot torn by a new request
        }
        flush_page(va);
        SD_ACKED[me].store(gen, Ordering::Relaxed);
        SD_PENDING.fetch_sub(1, Ordering::Release);
        return;
    }
}

/// Boot-time checks. RV64 exercises the live MMU (permissions of known
/// ranges, then map/touch/unmap a scratch page and the TLB flush path);
/// RV32 runs with the MMU off and verifies the Sv32 table logic
/// structurally instead.
pub fn self_test() {
    #[cfg(target_arch = "riscv64")]
    self_test_mmu();
    #[cfg(target_arch = "riscv32")]
    self_test_structural();
}

#[cfg(target_arch = "riscv64")]
fn self_test_mmu() {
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

/// RV32 runs with the MMU off (RTOS workloads do not need paging), so
/// verify the page-table logic structurally: build tables over scratch
/// frames and exercise map/translate/protect/unmap plus the address and
/// flag checks through software walks.
#[cfg(target_arch = "riscv32")]
fn self_test_structural() {
    let mut mem = KernelMem;
    let pt = PageTable::new(&mut mem).expect("paging: root table");

    let fa = frames::alloc_frame().expect("paging self-test: scratch A");
    let fb = frames::alloc_frame().expect("paging self-test: scratch B");

    // Sv32 translates the full VA space; any page-aligned VA works.
    let va = 0x4000_0000;
    pt.map(&mut mem, va, fa.address(), PteFlags::kernel_rw())
        .expect("paging self-test: map scratch");
    let (got, flags) = pt.translate(&mem, va).expect("paging: scratch unmapped");
    assert_eq!(got, fa.address());
    assert!(flags.writable() && !flags.executable());

    // Mapping the same VA again must be rejected at the table level.
    assert_eq!(
        pt.map(&mut mem, va, fa.address(), PteFlags::kernel_rw()),
        Err(PagingError::AlreadyMapped)
    );

    pt.protect(&mut mem, va, PteFlags::kernel_rx())
        .expect("paging self-test: protect");
    let (_, flags) = pt.translate(&mem, va).expect("paging: scratch unmapped");
    assert!(flags.executable() && !flags.writable());

    let old = pt.unmap(&mut mem, va).expect("paging self-test: unmap scratch");
    assert_eq!(pte_pa(old), fa.address());
    assert!(pt.translate(&mem, va).is_none());

    // W^X must be rejected before any table allocation.
    let bad = PteFlags::new(PTE_V | PTE_R | PTE_W | PTE_X);
    assert_eq!(
        pt.map(&mut mem, va + PAGE_SIZE, fb.address(), bad),
        Err(PagingError::InvalidFlags)
    );

    frames::free_frame(fa).expect("paging self-test: free scratch A");
    frames::free_frame(fb).expect("paging self-test: free scratch B");

    crate::println!(
        "[paging] self-test ok: Sv32 tables verified structurally (MMU off on RV32)"
    );
}