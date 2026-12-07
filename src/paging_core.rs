//! Sv39 page-table core, independent of the kernel's physical memory
//! access so the same source can be verified with Kani.
//!
//! The core implements 4 KiB leaf mappings only (no huge pages), PTE
//! encode/decode, the three-level walk, map/unmap/protect/translate, and
//! the W^X and canonical-address checks.

pub const PAGE_SIZE: usize = 4096;

pub const PTE_V: u64 = 1 << 0;
pub const PTE_R: u64 = 1 << 1;
pub const PTE_W: u64 = 1 << 2;
pub const PTE_X: u64 = 1 << 3;
pub const PTE_U: u64 = 1 << 4;
pub const PTE_G: u64 = 1 << 5;
pub const PTE_A: u64 = 1 << 6;
pub const PTE_D: u64 = 1 << 7;
/// Software-only copy-on-write marker in the RSW field.  The MMU ignores it;
/// a writable page shared by a fork has W cleared and this bit set so the
/// first store faults and copies the page.
pub const PTE_COW: u64 = 1 << 8;

/// Software-only marker for a PROT_NONE VMA page.  It never reaches a PTE:
/// the page has no leaf entry and the kernel allocates one when the page is
/// mprotect'ed back to an accessible protection.
pub const PTE_SW_NONE: u64 = 1 << 63;

const PTE_FLAG_MASK: u64 = 0x1ff;
const PTE_PPN_SHIFT: u64 = 10;
const PTE_PPN_BITS: u64 = 44;
const PTE_PPN_MASK: u64 = (1u64 << PTE_PPN_BITS) - 1;
const PHYS_MAX: usize = 1usize << 56;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PteFlags(pub u64);

#[allow(dead_code)] // some accessors are only used by tests/Kani
impl PteFlags {
    pub const fn new(bits: u64) -> Self {
        Self(bits)
    }

    pub const fn bits(&self) -> u64 {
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

    pub const fn cow(&self) -> bool {
        self.0 & PTE_COW != 0
    }

    /// Kernel mappings are global: they are shared by every address space
    /// and survive an ASID-scoped `sfence.vma`.
    pub const fn kernel_rw() -> Self {
        Self(PTE_V | PTE_R | PTE_W | PTE_G | PTE_A | PTE_D)
    }

    pub const fn kernel_rx() -> Self {
        Self(PTE_V | PTE_R | PTE_X | PTE_G | PTE_A | PTE_D)
    }

    pub const fn kernel_ro() -> Self {
        Self(PTE_V | PTE_R | PTE_G | PTE_A | PTE_D)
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

    /// Writable and executable user mapping for an anonymous JIT region.
    pub const fn user_rwx() -> Self {
        Self(PTE_V | PTE_R | PTE_W | PTE_X | PTE_U | PTE_A | PTE_D)
    }

    /// Reserve a user range without installing a leaf PTE.
    pub const fn user_none() -> Self {
        Self(PTE_U | PTE_SW_NONE)
    }

    pub const fn is_none(&self) -> bool {
        self.0 & PTE_SW_NONE != 0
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
    fn read_pte(&self, table: usize, index: usize) -> u64;
    fn write_pte(&mut self, table: usize, index: usize, pte: u64);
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

    pub const fn from_root(root: usize) -> Self {
        debug_assert!(root % PAGE_SIZE == 0);
        Self { root }
    }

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
        self.map_inner(mem, va, pa, flags, false)
    }

    /// Map one page for an anonymous JIT region.  SLJIT and similar
    /// compilers ask mmap for one writable and executable address; file
    /// mappings and mprotect still enforce W^X.
    pub fn map_jit<M: PageTableMemory>(
        &self,
        mem: &mut M,
        va: usize,
        pa: usize,
        flags: PteFlags,
    ) -> Result<(), PagingError> {
        self.map_inner(mem, va, pa, flags, true)
    }

    fn map_inner<M: PageTableMemory>(
        &self,
        mem: &mut M,
        va: usize,
        pa: usize,
        flags: PteFlags,
        allow_wx: bool,
    ) -> Result<(), PagingError> {
        if !is_canonical(va) || va % PAGE_SIZE != 0 {
            return Err(PagingError::InvalidAddress);
        }
        if pa >= PHYS_MAX || pa % PAGE_SIZE != 0 {
            return Err(PagingError::InvalidAddress);
        }
        if !valid_flags(flags, allow_wx) {
            return Err(PagingError::InvalidFlags);
        }

        let mut table = self.root;
        let mut level = 2;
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

    /// Copy one source leaf mapping to this table at `va`, preserving the
    /// source flags but using `new_pa` as the destination frame.
    pub fn copy_leaf<M: PageTableMemory>(
        &self,
        mem: &mut M,
        va: usize,
        src_pte: u64,
        new_pa: usize,
    ) -> Result<(), PagingError> {
        if !pte_is_leaf(src_pte) {
            return Err(PagingError::NotMapped);
        }
        // Preserve JIT mappings with W+X; ordinary PTEs have already
        // passed the W^X check in map/protect.
        self.map_inner(mem, va, new_pa, pte_flags(src_pte), true)
    }

    /// Remove a leaf mapping, returning the old PTE.
    pub fn unmap<M: PageTableMemory>(
        &self,
        mem: &mut M,
        va: usize,
    ) -> Result<u64, PagingError> {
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
        if !valid_flags(flags, false) {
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

    pub fn walk_leaf<M: PageTableMemory>(
        &self,
        mem: &M,
        va: usize,
    ) -> Result<(usize, usize, u64), PagingError> {
        let mut table = self.root;
        let mut level = 2;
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
pub fn is_canonical(va: usize) -> bool {
    let sign = (va >> 38) & 1;
    let upper = va >> 39;
    if sign == 1 {
        upper == (1usize << 25) - 1
    } else {
        upper == 0
    }
}

pub fn vpn(va: usize, level: usize) -> usize {
    (va >> (12 + 9 * level)) & 0x1ff
}

pub fn pte_from_pa(pa: usize, flags: PteFlags) -> u64 {
    (((pa >> 12) as u64) & PTE_PPN_MASK) << PTE_PPN_SHIFT | flags.0
}

pub fn pte_pa(pte: u64) -> usize {
    (((pte >> PTE_PPN_SHIFT) & PTE_PPN_MASK) as usize) << 12
}

pub fn pte_flags(pte: u64) -> PteFlags {
    PteFlags(pte & PTE_FLAG_MASK)
}

pub fn pte_is_leaf(pte: u64) -> bool {
    (pte & PTE_V != 0) && (pte & (PTE_R | PTE_W | PTE_X) != 0)
}

fn valid_flags(flags: PteFlags, allow_wx: bool) -> bool {
    let f = flags.0;
    if f & !(PTE_V | PTE_R | PTE_W | PTE_X | PTE_U | PTE_G | PTE_A | PTE_D | PTE_COW) != 0
    {
        return false;
    }
    if f & PTE_V == 0 {
        return false;
    }
    // R=0,W=1 is reserved.
    if f & PTE_W != 0 && f & PTE_R == 0 {
        return false;
    }
    // W^X, except for anonymous JIT mappings.
    if !allow_wx && f & PTE_W != 0 && f & PTE_X != 0 {
        return false;
    }
    // A COW page must be read-only; otherwise the MMU would never fault.
    if f & PTE_COW != 0 && f & PTE_W != 0 {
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
        frames: [[u64; 512]; N],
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

        fn read_pte(&self, table: usize, index: usize) -> u64 {
            self.frames[self.idx(table)][index]
        }

        fn write_pte(&mut self, table: usize, index: usize, pte: u64) {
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
        assert!(is_canonical(0));
        assert!(is_canonical(0x0000_003f_ffff_ffff));
        assert!(!is_canonical(0x0000_0040_0000_0000));
        assert!(is_canonical(0xffff_ffc0_0000_0000));
        assert!(is_canonical(usize::MAX));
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
