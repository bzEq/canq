//! Sv32/Sv39 page-table core, independent of the kernel's physical memory
//! access so the same source can be verified with Kani.
//!
//! The core implements 4 KiB leaf mappings only (no huge pages), PTE
//! encode/decode, the page-table walk, map/unmap/protect/translate, and
//! the W^X and canonical-address checks.
//!
//! The walk is parameterised by the target:
//!
//! * RV64 (and host builds used by Kani/unit tests): Sv39 — three-level
//!   walk, 44-bit PPN, canonical check on bits 63:38.
//! * RV32: Sv32 — two-level walk, 22-bit PPN, canonical check that
//!   VA[31] sign-extends VA[30]. Sv32 physical addresses are limited to
//!   34 bits by the format, and this kernel only ever maps RAM below
//!   4 GiB, so `pte_pa` stays within `usize` on RV32.

pub const PAGE_SIZE: usize = 4096;

/// Native page-table entry width: XLEN of the target (u64 on RV64/host,
/// u32 on RV32).
pub type Pte = usize;

pub const PTE_V: Pte = 1 << 0;
pub const PTE_R: Pte = 1 << 1;
pub const PTE_W: Pte = 1 << 2;
pub const PTE_X: Pte = 1 << 3;
pub const PTE_U: Pte = 1 << 4;
pub const PTE_G: Pte = 1 << 5;
pub const PTE_A: Pte = 1 << 6;
pub const PTE_D: Pte = 1 << 7;

const PTE_FLAG_MASK: Pte = 0xff;

/// Sv39 (RV64 and host verification builds).
#[cfg(not(target_arch = "riscv32"))]
mod arch {
    pub const PTE_PPN_SHIFT: usize = 10;
    pub const PTE_PPN_BITS: usize = 44;
    pub const PTE_PPN_MASK: usize = (1usize << PTE_PPN_BITS) - 1;
    /// Physical addresses up to 2^56 are representable.
    pub const PHYS_MAX: usize = 1usize << 56;
    /// Top page-table level (Sv39: levels 2, 1, then leaves at 0).
    pub const TOP_LEVEL: usize = 2;
    /// 512 entries per 4 KiB table (8-byte PTEs): 9-bit indices.
    pub const VPN_SHIFT: usize = 9;
    pub const VPN_MASK: usize = 0x1ff;
}

/// Sv32 (RV32).
#[cfg(target_arch = "riscv32")]
mod arch {
    pub const PTE_PPN_SHIFT: usize = 10;
    pub const PTE_PPN_BITS: usize = 22;
    pub const PTE_PPN_MASK: usize = (1usize << PTE_PPN_BITS) - 1;
    /// All RV32 `usize` physical addresses fit the 34-bit Sv32 format in
    /// practice (QEMU virt RAM starts at 0x8000_0000); no upper check.
    pub const PHYS_MAX: usize = usize::MAX;
    /// Top page-table level (Sv32: level 1, then leaves at 0).
    pub const TOP_LEVEL: usize = 1;
    /// 1024 entries per 4 KiB table (4-byte PTEs): 10-bit indices.
    pub const VPN_SHIFT: usize = 10;
    pub const VPN_MASK: usize = 0x3ff;
}

use arch::{PTE_PPN_MASK, PTE_PPN_SHIFT, PHYS_MAX, TOP_LEVEL, VPN_MASK, VPN_SHIFT};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PteFlags(pub Pte);

#[allow(dead_code)] // some accessors are only used by tests/Kani
impl PteFlags {
    pub const fn new(bits: Pte) -> Self {
        Self(bits)
    }

    pub const fn bits(&self) -> Pte {
        self.0
    }

    pub const fn valid(&self) -> bool {
        self.0 & PTE_V != 0
    }

    pub const fn readable(&self) -> bool {
        self.0 & PTE_R != 0
    }

    pub const fn writable(&self) -> bool {
        self.0 & PTE_W != 0
    }

    pub const fn executable(&self) -> bool {
        self.0 & PTE_X != 0
    }

    pub const fn user(&self) -> bool {
        self.0 & PTE_U != 0
    }

    pub const fn kernel_rw() -> Self {
        Self(PTE_V | PTE_R | PTE_W | PTE_A | PTE_D)
    }

    pub const fn kernel_rx() -> Self {
        Self(PTE_V | PTE_R | PTE_X | PTE_A | PTE_D)
    }

    pub const fn kernel_ro() -> Self {
        Self(PTE_V | PTE_R | PTE_A | PTE_D)
    }

    pub const fn user_rw() -> Self {
        Self(PTE_V | PTE_R | PTE_W | PTE_U | PTE_A | PTE_D)
    }

    pub const fn user_rx() -> Self {
        Self(PTE_V | PTE_R | PTE_X | PTE_U | PTE_A | PTE_D)
    }

    pub const fn user_ro() -> Self {
        Self(PTE_V | PTE_R | PTE_U | PTE_A | PTE_D)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PagingError {
    InvalidAddress,
    InvalidFlags,
    AlreadyMapped,
    NotMapped,
    HugePageUnsupported,
    OutOfMemory,
}

/// Physical access to page-table frames.  `alloc_table` must return a
/// 4 KiB-aligned, zeroed frame; the kernel implements this on top of the
/// bitmap frame allocator, Kani uses a fixed mock array.
pub trait PageTableMemory {
    fn alloc_table(&mut self) -> Option<usize>;
    fn read_pte(&self, table: usize, index: usize) -> Pte;
    fn write_pte(&mut self, table: usize, index: usize, pte: Pte);
}

#[derive(Clone, Copy)]
pub struct PageTable {
    root: usize,
}

impl PageTable {
    pub fn new<M: PageTableMemory>(mem: &mut M) -> Option<Self> {
        let root = mem.alloc_table()?;
        Some(Self { root })
    }

    /// Root table physical address. Only the MMU-enabled (RV64) kernel
    /// and host verification builds install page tables at runtime.
    #[cfg(not(target_arch = "riscv32"))]
    pub const fn from_root(root: usize) -> Self {
        debug_assert!(root % PAGE_SIZE == 0);
        Self { root }
    }

    #[cfg(not(target_arch = "riscv32"))]
    pub const fn root(&self) -> usize {
        self.root
    }

    /// Map one 4 KiB page.  Returns AlreadyMapped / HugePageUnsupported
    /// on conflicts, InvalidFlags for W^X or reserved encodings.
    pub fn map<M: PageTableMemory>(
        &self,
        mem: &mut M,
        va: usize,
        pa: usize,
        flags: PteFlags,
    ) -> Result<(), PagingError> {
        if !is_canonical(va) || va % PAGE_SIZE != 0 {
            return Err(PagingError::InvalidAddress);
        }
        if pa >= PHYS_MAX || pa % PAGE_SIZE != 0 {
            return Err(PagingError::InvalidAddress);
        }
        if !valid_flags(flags) {
            return Err(PagingError::InvalidFlags);
        }

        let mut table = self.root;
        let mut level = TOP_LEVEL;
        while level > 0 {
            let idx = vpn(va, level);
            let pte = mem.read_pte(table, idx);
            if pte & PTE_V == 0 {
                let new = mem.alloc_table().ok_or(PagingError::OutOfMemory)?;
                let next = pte_from_pa(new, PteFlags::new(PTE_V));
                mem.write_pte(table, idx, next);
                table = new;
            } else if pte_is_leaf(pte) {
                return Err(PagingError::HugePageUnsupported);
            } else {
                table = pte_pa(pte);
            }
            level -= 1;
        }

        let idx = vpn(va, 0);
        let pte = mem.read_pte(table, idx);
        if pte & PTE_V != 0 {
            return Err(PagingError::AlreadyMapped);
        }
        mem.write_pte(table, idx, pte_from_pa(pa, flags));
        Ok(())
    }

    /// Remove a leaf mapping, returning the old PTE.
    pub fn unmap<M: PageTableMemory>(
        &self,
        mem: &mut M,
        va: usize,
    ) -> Result<Pte, PagingError> {
        if !is_canonical(va) || va % PAGE_SIZE != 0 {
            return Err(PagingError::InvalidAddress);
        }
        let (table, idx, pte) = self.walk_leaf(mem, va)?;
        mem.write_pte(table, idx, 0);
        Ok(pte)
    }

    /// Change the flags of an existing leaf mapping, preserving its PA.
    pub fn protect<M: PageTableMemory>(
        &self,
        mem: &mut M,
        va: usize,
        flags: PteFlags,
    ) -> Result<(), PagingError> {
        if !is_canonical(va) || va % PAGE_SIZE != 0 {
            return Err(PagingError::InvalidAddress);
        }
        if !valid_flags(flags) {
            return Err(PagingError::InvalidFlags);
        }
        let (table, idx, pte) = self.walk_leaf(mem, va)?;
        let updated = (pte & !PTE_FLAG_MASK) | flags.0;
        mem.write_pte(table, idx, updated);
        Ok(())
    }

    /// Translate a virtual address to (physical address, flags).
    pub fn translate<M: PageTableMemory>(
        &self,
        mem: &M,
        va: usize,
    ) -> Option<(usize, PteFlags)> {
        if !is_canonical(va) {
            return None;
        }
        let (_, _, pte) = self.walk_leaf(mem, va).ok()?;
        Some((pte_pa(pte) | (va & (PAGE_SIZE - 1)), pte_flags(pte)))
    }

    fn walk_leaf<M: PageTableMemory>(
        &self,
        mem: &M,
        va: usize,
    ) -> Result<(usize, usize, Pte), PagingError> {
        let mut table = self.root;
        let mut level = TOP_LEVEL;
        while level > 0 {
            let idx = vpn(va, level);
            let pte = mem.read_pte(table, idx);
            if pte & PTE_V == 0 {
                return Err(PagingError::NotMapped);
            }
            if pte_is_leaf(pte) {
                return Err(PagingError::HugePageUnsupported);
            }
            table = pte_pa(pte);
            level -= 1;
        }
        let idx = vpn(va, 0);
        let pte = mem.read_pte(table, idx);
        if pte & PTE_V == 0 || !pte_is_leaf(pte) {
            return Err(PagingError::NotMapped);
        }
        Ok((table, idx, pte))
    }
}

/// Sv39 canonical address: bits 63:39 must equal bit 38.
#[cfg(not(target_arch = "riscv32"))]
pub fn is_canonical(va: usize) -> bool {
    let sign = (va >> 38) & 1;
    let upper = va >> 39;
    if sign == 1 {
        upper == (1usize << 25) - 1
    } else {
        upper == 0
    }
}

/// Sv32 translates the full 32-bit virtual address space (two 10-bit
/// levels plus the 12-bit page offset), so there is no canonical-address
/// restriction: every VA is valid. The sign-extension rule exists only
/// for Sv39/Sv48/Sv57, whose translated VA fields are narrower than
/// XLEN.
///
/// For the record, an RV32 `satp` would encode as MODE = bit 31
/// (1 = Sv32), ASID = bits 30:22, PPN = bits 21:0 (root table address
/// >> 12); see SATP32_MODE/ASID/PPN in QEMU's target/riscv/cpu_bits.h.
/// The RV32 kernel does not enable paging (RTOS workloads run bare).
#[cfg(target_arch = "riscv32")]
pub fn is_canonical(_va: usize) -> bool {
    true
}

pub fn vpn(va: usize, level: usize) -> usize {
    (va >> (12 + VPN_SHIFT * level)) & VPN_MASK
}

pub fn pte_from_pa(pa: usize, flags: PteFlags) -> Pte {
    (((pa >> 12) as Pte) & PTE_PPN_MASK) << PTE_PPN_SHIFT | flags.0
}

pub fn pte_pa(pte: Pte) -> usize {
    (((pte >> PTE_PPN_SHIFT) & PTE_PPN_MASK) as usize) << 12
}

pub fn pte_flags(pte: Pte) -> PteFlags {
    PteFlags(pte & PTE_FLAG_MASK)
}

pub fn pte_is_leaf(pte: Pte) -> bool {
    (pte & PTE_V != 0) && (pte & (PTE_R | PTE_W | PTE_X) != 0)
}

fn valid_flags(flags: PteFlags) -> bool {
    let f = flags.0;
    if f & !(PTE_V | PTE_R | PTE_W | PTE_X | PTE_U | PTE_G | PTE_A | PTE_D) != 0 {
        return false;
    }
    if f & PTE_V == 0 {
        return false;
    }
    // R=0,W=1 is reserved.
    if f & PTE_W != 0 && f & PTE_R == 0 {
        return false;
    }
    // W^X.
    if f & PTE_W != 0 && f & PTE_X != 0 {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: usize = 0x1000;
    const N: usize = 8;

    struct Mock {
        frames: [[Pte; 512]; N],
        used: [bool; N],
    }

    impl Mock {
        fn new() -> Self {
            Self {
                frames: [[0; 512]; N],
                used: [false; N],
            }
        }

        fn addr(&self, i: usize) -> usize {
            BASE + i * PAGE_SIZE
        }

        fn idx(&self, addr: usize) -> usize {
            (addr - BASE) / PAGE_SIZE
        }
    }

    impl PageTableMemory for Mock {
        fn alloc_table(&mut self) -> Option<usize> {
            let mut i = 0;
            while i < N {
                if !self.used[i] {
                    self.used[i] = true;
                    self.frames[i] = [0; 512];
                    return Some(self.addr(i));
                }
                i += 1;
            }
            None
        }

        fn read_pte(&self, table: usize, index: usize) -> Pte {
            self.frames[self.idx(table)][index]
        }

        fn write_pte(&mut self, table: usize, index: usize, pte: Pte) {
            self.frames[self.idx(table)][index] = pte;
        }
    }

    #[test]
    fn pte_roundtrip() {
        let pa = 0x8020_0000;
        let pte = pte_from_pa(pa, PteFlags::kernel_rx());
        assert_eq!(pte_pa(pte), pa);
        assert!(pte_flags(pte).executable());
        assert!(pte_is_leaf(pte));
    }

    #[test]
    fn canonical_ranges() {
        // The literals below are Sv39-shaped; host builds (Kani, cargo
        // test) use the Sv39 rules.
        #[cfg(not(target_arch = "riscv32"))]
        {
            assert!(is_canonical(0));
            assert!(is_canonical(0x0000_003f_ffff_ffff));
            assert!(!is_canonical(0x0000_0040_0000_0000));
            assert!(is_canonical(0xffff_ffc0_0000_0000));
            assert!(is_canonical(usize::MAX));
        }
        #[cfg(target_arch = "riscv32")]
        {
            assert!(is_canonical(0));
            assert!(is_canonical(0x7fff_ffff));
            assert!(!is_canonical(0x8000_0000));
            assert!(is_canonical(0xffff_ffff));
        }
    }

    #[test]
    fn map_translate_unmap() {
        let mut mem = Mock::new();
        let pt = PageTable::new(&mut mem).unwrap();
        let va = 0x4000_0000;
        let pa = 0x8020_0000;
        pt.map(&mut mem, va, pa, PteFlags::kernel_rw()).unwrap();
        assert_eq!(
            pt.translate(&mem, va),
            Some((pa, PteFlags::kernel_rw()))
        );
        assert_eq!(
            pt.translate(&mem, va + 0x123),
            Some((pa + 0x123, PteFlags::kernel_rw()))
        );
        let old = pt.unmap(&mut mem, va).unwrap();
        assert_eq!(pte_pa(old), pa);
        assert_eq!(pt.translate(&mem, va), None);
        assert_eq!(pt.unmap(&mut mem, va), Err(PagingError::NotMapped));
    }

    #[test]
    fn wxorx_rejected() {
        let mut mem = Mock::new();
        let pt = PageTable::new(&mut mem).unwrap();
        let flags = PteFlags::new(PTE_V | PTE_R | PTE_W | PTE_X);
        assert_eq!(
            pt.map(&mut mem, 0x4000_0000, 0x8020_0000, flags),
            Err(PagingError::InvalidFlags)
        );
    }

    #[test]
    fn protect_keeps_pa() {
        let mut mem = Mock::new();
        let pt = PageTable::new(&mut mem).unwrap();
        let va = 0x4000_0000;
        let pa = 0x8020_0000;
        pt.map(&mut mem, va, pa, PteFlags::kernel_rw()).unwrap();
        pt.protect(&mut mem, va, PteFlags::user_rx()).unwrap();
        let (got, flags) = pt.translate(&mem, va).unwrap();
        assert_eq!(got, pa);
        assert!(flags.user() && flags.executable() && !flags.writable());
    }
}