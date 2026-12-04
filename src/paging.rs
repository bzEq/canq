//! Kernel Sv39 paging wrapper: builds an identity-mapped kernel address
//! space with W^X permissions, enables `satp`, and self-tests it.

use core::arch::asm;
use core::ptr::addr_of;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::frames;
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

/// Install the shared kernel page table on the current hart.
pub fn enable() {
    let root = ROOT.load(Ordering::Acquire);
    assert!(root != 0, "paging::enable called before init");
    let satp = (8usize << 60) | (root >> 12); // Sv39, ASID 0
    unsafe {
        asm!("csrw satp, {}", in(reg) satp, options(nostack));
        asm!("sfence.vma", options(nostack));
    }
}

pub fn flush_tlb() {
    unsafe {
        asm!("sfence.vma", options(nostack));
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
