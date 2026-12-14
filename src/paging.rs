//! Kernel Sv39 paging wrapper: builds an identity-mapped kernel address
//! space with W^X permissions, enables `satp`, and self-tests it.

use core::arch::asm;
use core::ptr::addr_of;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::cpu::{irq_restore, irq_save, irqs_enabled, this_cpu, CPUS, MAX_CPUS};
use crate::frames;
use crate::sbi;
use crate::paging_core::{
    is_canonical, pte_is_leaf, pte_pa, vpn, PageTable, PageTableMemory, PagingError, PteFlags,
    PAGE_SIZE, PTE_R, PTE_V, PTE_W, PTE_X,
};

const UART_BASE: usize = 0x1000_0000;
const PLIC_BASE: usize = crate::irq::PLIC_BASE;
const PLIC_SIZE: usize = crate::irq::PLIC_SIZE;
const VIRTIO_MMIO_BASE: usize = 0x1000_1000;
const VIRTIO_MMIO_SIZE: usize = 8 * PAGE_SIZE;
const FW_CFG_BASE: usize = 0x1010_0000;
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

pub use canq_common::shootdown::MAX_SHOOTDOWN_PAGES;
use canq_common::shootdown::ShootdownSlot;

/// Number of concurrent shootdown slots.  Multiple harts may have a request
/// in flight at once; each slot is published with its own seqlock.
const SHOOTDOWN_SLOTS: usize = 8;

static SLOTS: [ShootdownSlot<MAX_CPUS>; SHOOTDOWN_SLOTS] =
    [const { ShootdownSlot::new() }; SHOOTDOWN_SLOTS];
static REQUESTS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static MAX_ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// IPI retries issued after the first send for a shootdown request.
static IPI_RETRIES: AtomicUsize = AtomicUsize::new(0);
/// Test-only injection mode, consumed by the next `send_shootdown_ipi`.
static IPI_FAULT: AtomicUsize = AtomicUsize::new(0);

const IPI_FAULT_NONE: usize = 0;
const IPI_FAULT_DROP_FIRST: usize = 1;
const IPI_FAULT_DUPLICATE_FIRST: usize = 2;
/// Spin budget before resending an unacknowledged shootdown IPI.  A normal
/// remote acknowledgement is far faster; the retry only covers a lost or
/// delayed IPI.
const IPI_RETRY_SPINS: usize = 200_000;

/// Test-only IPI delivery fault.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IpiFault {
    None,
    /// Drop the next IPI; the shootdown retry path must recover.
    DropFirst,
    /// Deliver the next IPI twice; the generation check must ignore the
    /// duplicate acknowledgement.
    DuplicateFirst,
}

pub fn set_ipi_fault(fault: IpiFault) {
    let value = match fault {
        IpiFault::None => IPI_FAULT_NONE,
        IpiFault::DropFirst => IPI_FAULT_DROP_FIRST,
        IpiFault::DuplicateFirst => IPI_FAULT_DUPLICATE_FIRST,
    };
    IPI_FAULT.store(value, Ordering::Release);
}

fn send_shootdown_ipi(mask: usize) {
    let fault = IPI_FAULT.swap(IPI_FAULT_NONE, Ordering::AcqRel);
    match fault {
        IPI_FAULT_DROP_FIRST => {}
        IPI_FAULT_DUPLICATE_FIRST => {
            sbi::send_ipi(mask);
            sbi::send_ipi(mask);
        }
        _ => sbi::send_ipi(mask),
    }
}

/// Number of retry IPIs sent because the first request was not acknowledged
/// within the spin budget (test/debug).
pub fn shootdown_retries() -> usize {
    IPI_RETRIES.load(Ordering::Acquire)
}

/// Assert that no slot is in flight and every slot's pending count is zero.
pub fn check_idle_slots() {
    for (i, slot) in SLOTS.iter().enumerate() {
        assert!(!slot.is_busy(), "shootdown slot {i} still busy");
        assert_eq!(
            slot.pending(),
            0,
            "shootdown slot {i} has pending acks"
        );
        assert_eq!(
            slot.sequence() & 1,
            0,
            "shootdown slot {i} ended mid-write"
        );
        let gen = slot.generation();
        let mut h = 0;
        while h < MAX_CPUS {
            assert!(
                slot.acked(h) <= gen,
                "shootdown slot {i} acked a future generation"
            );
            h += 1;
        }
    }
}

/// Number of shootdown requests issued (test/debug).
pub fn shootdown_requests() -> usize {
    REQUESTS.load(Ordering::Relaxed)
}

/// Highest number of requests that were in flight at the same time.
pub fn max_concurrent_shootdowns() -> usize {
    MAX_ACTIVE.load(Ordering::Acquire)
}

/// Reset the high-water mark to the current number of in-flight requests.
pub fn reset_max_concurrent_shootdowns() {
    MAX_ACTIVE.store(ACTIVE.load(Ordering::Acquire), Ordering::Release);
}

fn note_request_start() {
    let active = ACTIVE.fetch_add(1, Ordering::AcqRel) + 1;
    let mut max = MAX_ACTIVE.load(Ordering::Relaxed);
    while active > max {
        match MAX_ACTIVE.compare_exchange_weak(
            max,
            active,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(observed) => max = observed,
        }
    }
}

fn note_request_end() {
    ACTIVE.fetch_sub(1, Ordering::Release);
}

fn claim_slot() -> (usize, &'static ShootdownSlot<MAX_CPUS>) {
    loop {
        for (index, slot) in SLOTS.iter().enumerate() {
            if slot.try_claim() {
                return (index, slot);
            }
        }
        core::hint::spin_loop();
    }
}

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
    map_range(
        &pt,
        &mut mem,
        PLIC_BASE,
        PLIC_BASE + PLIC_SIZE,
        PteFlags::kernel_rw(),
    )
    .expect("paging: map PLIC");
    map_range(
        &pt,
        &mut mem,
        VIRTIO_MMIO_BASE,
        VIRTIO_MMIO_BASE + VIRTIO_MMIO_SIZE,
        PteFlags::kernel_rw(),
    )
    .expect("paging: map virtio-mmio");
    map_range(
        &pt,
        &mut mem,
        FW_CFG_BASE,
        FW_CFG_BASE + PAGE_SIZE,
        PteFlags::kernel_rw(),
    )
    .expect("paging: map fw_cfg");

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
/// global TLB flush.  The JH7110 U74 implements ASIDLEN=0, so on VF2 the ASID
/// field is forced to zero and the TLB is flushed after installing the root.
pub fn load_as(root: usize, _asid: u16) {
    assert!(root != 0 && root % PAGE_SIZE == 0, "invalid root page table");
    // The JH7110 U74 reports ASIDLEN=0: satp.ASID reads back as zero and
    // ASID-scoped fences do not invalidate the aliased entries.
    #[cfg(board_vf2)]
    let asid = 0u16;
    #[cfg(not(board_vf2))]
    let asid = _asid;
    let satp = (8usize << 60) | ((asid as usize) << 44) | (root >> 12);
    unsafe {
        asm!("csrw satp, {}", in(reg) satp, options(nostack));
    }
    #[cfg(board_vf2)]
    {
        // No ASIDs: satp alone does not invalidate translations that were
        // installed for the previous root.  Flush after the switch.
        flush_tlb();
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
    #[cfg(board_vf2)]
    {
        // ASIDLEN=0 on JH7110: every address space shares ASID 0, so an
        // ASID-scoped fence would leave the previous process's entries in
        // the TLB.  Flush everything on each address-space switch.
        let _ = asid;
        flush_tlb();
    }
    #[cfg(not(board_vf2))]
    {
        assert!(asid != 0, "ASID 0 is the kernel address space");
        unsafe {
            asm!("sfence.vma zero, {}", in(reg) (asid as usize), options(nostack));
        }
    }
}

#[cfg(not(board_vf2))]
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

/// Invalidate one kernel page on the current hart.  Callers that mapped the
/// page on every hart can use this after installing a fresh translation.
pub fn flush_page(va: usize) {
    unsafe {
        asm!("sfence.vma {}, zero", in(reg) va, options(nostack));
    }
}

/// Unmap one kernel page without a cross-hart shootdown.
///
/// # Safety
/// No other hart may access `va` after this call.  VMALLOC uses this for
/// fresh virtual addresses that are never reused, so remote stale TLB
/// entries are unreachable.
pub fn unmap_page_local(va: usize) -> Result<usize, PagingError> {
    let root = ROOT.load(Ordering::Acquire);
    let pt = PageTable::from_root(root);
    let mut mem = KernelMem;
    let old = pt.unmap(&mut mem, va)?;
    flush_page(va);
    Ok(pte_pa(old))
}

/// Flush a kernel range on every online hart.  Split into the shootdown
/// window so a large VMALLOC chunk does not exceed the IPI payload bound.
pub fn flush_kernel_range(start: usize, pages: usize) {
    assert!(irqs_enabled(), "kernel range flush requires IRQs enabled");
    let mut done = 0;
    while done < pages {
        let batch = core::cmp::min(pages - done, MAX_SHOOTDOWN_PAGES);
        shootdown_range(start + done * PAGE_SIZE, batch, 0, online_mask());
        done += batch;
    }
}

/// Free the empty level-0 table covering `va`.  The shared VMALLOC top-level
/// table is never removed; only per-2 MiB leaf tables are reclaimed.
pub fn prune_empty_page_table(va: usize) {
    let root = ROOT.load(Ordering::Acquire);
    if root == 0 {
        return;
    }
    let mut mem = KernelMem;
    let e2 = mem.read_pte(root, vpn(va, 2));
    if e2 & PTE_V == 0 || pte_is_leaf(e2) {
        return;
    }
    let l1 = pte_pa(e2);
    let e1 = mem.read_pte(l1, vpn(va, 1));
    if e1 & PTE_V == 0 || pte_is_leaf(e1) {
        return;
    }
    let l0 = pte_pa(e1);
    let mut i = 0;
    while i < 512 {
        if mem.read_pte(l0, i) != 0 {
            return;
        }
        i += 1;
    }
    mem.write_pte(l1, vpn(va, 1), 0);
    flush_page(va);
    let _ = crate::frames::free_frame(crate::frame_alloc::PhysFrame::from_address(l0));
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

/// Invalidate `pages` pages starting at `va` for `asid` on every hart in
/// `mask`, including the initiator, and wait for all acknowledgements.
///
/// ASID 0 means the kernel address space and flushes all ASIDs (including
/// global mappings); a non-zero ASID only flushes that process's entries.
pub(crate) fn shootdown_range(va: usize, pages: usize, asid: u16, mask: usize) {
    assert!(va % PAGE_SIZE == 0);
    // `pages == 0` is the full-flush request used after a COW fork.
    assert!(pages <= MAX_SHOOTDOWN_PAGES);
    assert!(irqs_enabled(), "shootdown requires IRQs enabled");
    let me = this_cpu().id as usize;
    assert!(mask & (1usize << me) != 0, "shootdown mask must include self");

    let (slot_index, slot) = claim_slot();
    note_request_start();

    // Make the caller's PTE update visible before any hart is asked to
    // flush (the target may rewalk the table immediately afterwards).
    unsafe {
        asm!("fence rw, rw", options(nostack));
    }

    // Publish under the slot's seqlock.  IRQs are disabled only while the
    // fields are written; remote readers spin on the odd sequence.
    let flags = irq_save();
    let gen = slot.publish(mask, va, pages, asid as usize);
    irq_restore(flags);
    crate::trace::record(crate::trace::SD_PUBLISH, slot_index as u64, gen, mask as u64);

    REQUESTS.fetch_add(1, Ordering::Relaxed);

    let ipi_mask = mask & !(1usize << me);
    if ipi_mask != 0 {
        send_shootdown_ipi(ipi_mask);
    }

    // Local range flush and self-ack (included in `pending`).  IRQs are
    // disabled so a nested IPI handler on this hart cannot observe the same
    // slot before `acked` is updated and acknowledge it twice.
    let flags = irq_save();
    handle_shootdown_ipi();
    irq_restore(flags);

    // A lost or delayed IPI must not wedge the system forever: resend after
    // a bounded spin budget.  Duplicate IPIs are harmless because the
    // handler compares the generation in `acked[me]` before acknowledging.
    let mut spins = 0;
    let mut attempts = if ipi_mask != 0 { 1 } else { 0 };
    while slot.pending() != 0 {
        if attempts == 0 || spins >= IPI_RETRY_SPINS {
            if ipi_mask != 0 {
                if attempts != 0 {
                    IPI_RETRIES.fetch_add(1, Ordering::Relaxed);
                }
                send_shootdown_ipi(ipi_mask);
            }
            attempts += 1;
            spins = 0;
        }
        spins += 1;
        core::hint::spin_loop();
    }

    // Every hart in the mask must have recorded this generation, and the
    // pending counter must be zero exactly when the last ack arrived.
    let mut h = 0;
    while h < MAX_CPUS {
        if (mask >> h) & 1 != 0 {
            assert_eq!(
                slot.acked(h),
                gen,
                "shootdown hart {h} did not acknowledge generation {gen}"
            );
        }
        h += 1;
    }
    crate::trace::record(crate::trace::SD_DONE, slot_index as u64, gen, 0);
    slot.complete();
    note_request_end();
}

pub(crate) fn shootdown(va: usize, asid: u16, mask: usize) {
    shootdown_range(va, 1, asid, mask);
}

/// Flush every TLB entry on every hart in `mask`.  Used after a COW fork
/// write-protects a range of parent pages; flushing one page at a time would
/// cost one IPI round-trip per page.
pub(crate) fn shootdown_all(mask: usize) {
    shootdown_range(0, 0, 0, mask);
}

fn flush_range(start: usize, pages: usize, asid: u16) {
    #[cfg(board_vf2)]
    {
        // With ASIDLEN=0 there is no ASID to scope the invalidation to.
        let _ = (start, pages, asid);
        flush_tlb();
    }
    #[cfg(not(board_vf2))]
    {
        let mut i = 0;
        while i < pages {
            flush_page_asid(start + i * PAGE_SIZE, asid);
            i += 1;
        }
    }
}

/// Called from the supervisor-software-interrupt (IPI) trap path and by the
/// initiator for its own self-ack.  Scans every slot, so one IPI can
/// acknowledge multiple concurrent requests.
pub fn handle_shootdown_ipi() {
    let me = this_cpu().id as usize;
    for (slot_index, slot) in SLOTS.iter().enumerate() {
        if let Some(request) = slot.try_ack(me) {
            debug_assert!(request.pages <= MAX_SHOOTDOWN_PAGES);
            if request.pages == 0 {
                flush_tlb();
            } else {
                flush_range(request.start, request.pages, request.asid as u16);
            }
            // Record before the pending decrement so a trace reader can
            // order every ack before the initiator's DONE event.
            crate::trace::record(
                crate::trace::SD_ACK,
                slot_index as u64,
                me as u64,
                request.gen,
            );
            slot.ack(me, request.gen);
        }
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

    // Keep the scratch VA clear of both QEMU RAM at 0x8000_0000 and VF2
    // RAM at 0x4000_0000.
    const SELF_TEST_VA: usize = 0x3000_0000;
    assert!(pt.translate(&mem, SELF_TEST_VA).is_none());

    let frame = frames::alloc_frame().expect("paging self-test: scratch frame");
    let va = SELF_TEST_VA;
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

    // Anonymous JIT clients such as SLJIT need one writable and executable
    // address; map_jit permits that without relaxing map() or mprotect().
    pt.map_jit(
        &mut mem,
        va + PAGE_SIZE,
        frame.address(),
        PteFlags::user_rwx(),
    )
    .expect("paging self-test: map jit");
    flush_tlb();
    let (got, flags) = pt
        .translate(&mem, va + PAGE_SIZE)
        .expect("paging self-test: jit mapping missing");
    assert_eq!(got, frame.address());
    assert!(flags.user() && flags.writable() && flags.executable());
    let old = pt
        .unmap(&mut mem, va + PAGE_SIZE)
        .expect("paging self-test: unmap jit");
    assert_eq!(pte_pa(old), frame.address());
    flush_tlb();

    frames::free_frame(frame).expect("paging self-test: free scratch frame");
    assert!(is_canonical(va));

    crate::println!("[paging] self-test ok: Sv39 enabled, W^X + JIT mapping verified");
}
