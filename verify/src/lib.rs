//! Kani proofs for the Canq physical frame allocator.
//!
//! The allocator logic in `common/src/frame_alloc.rs` is architecture independent,
//! so the verifier includes the exact same source the kernel uses.
//!
//! Run from this directory:
//!
//! ```sh
//! cargo kani
//! ```

#[path = "../../common/src/frame_alloc.rs"]
mod frame_alloc;

#[path = "../../common/src/buddy.rs"]
mod buddy;

#[path = "../../common/src/va.rs"]
mod va;

#[path = "../../kernel-core/src/oom.rs"]
mod oom;

#[path = "../../common/src/frame_cache.rs"]
mod frame_cache;

#[path = "../../common/src/task_ref.rs"]
mod task_ref;

#[path = "../../common/src/generation.rs"]
mod generation;

#[path = "../../kernel-core/src/reap.rs"]
mod reap;

#[path = "../../kernel-core/src/process.rs"]
mod process;

#[cfg(kani)]
mod proofs {
    use super::frame_alloc::{FrameAllocator, FrameError, PhysFrame, FRAME_SIZE};

    fn invariants<const W: usize>(a: &FrameAllocator<W>) {
        // Accounting: every managed frame is either free or allocated.
        assert_eq!(a.free_frames() + a.allocated_frames(), a.n_frames());
        // Reserved frames are a subset of allocated ones.
        assert!(a.reserved_frames() <= a.allocated_frames());
    }

    /// Exhausting the allocator must never hand out a reserved frame.
    #[kani::proof]
    #[kani::unwind(10)]
    fn reserved_frames_never_allocated() {
        let mut a = FrameAllocator::<1>::new(0, 8);
        a.reserve_range(0, 2);
        while let Some(f) = a.alloc() {
            assert!(f.address() >= 2 * FRAME_SIZE);
            invariants(&a);
        }
        invariants(&a);
    }

    /// Two allocations are distinct and frame aligned.
    #[kani::proof]
    fn alloc_is_unique_and_aligned() {
        let mut a = FrameAllocator::<1>::new(0x8000_0000, 8);
        let f1 = a.alloc().unwrap();
        let f2 = a.alloc().unwrap();
        assert_ne!(f1, f2);
        assert_eq!(f1.address() % FRAME_SIZE, 0);
        assert_eq!(f2.address() % FRAME_SIZE, 0);
        invariants(&a);
    }

    /// Reserved frames and double frees are rejected.
    #[kani::proof]
    fn free_rejects_reserved_and_double_free() {
        let mut a = FrameAllocator::<1>::new(0, 8);
        a.reserve_range(0, 2);
        assert_eq!(a.free(PhysFrame::from_address(0)), Err(FrameError::Reserved));
        let f = a.alloc().unwrap();
        assert!(a.free(f).is_ok());
        assert_eq!(a.free(f), Err(FrameError::NotAllocated));
        invariants(&a);
    }

    /// Arbitrary interleavings of alloc/free preserve the invariants.
    #[kani::proof]
    #[kani::unwind(6)]
    fn random_ops_preserve_invariants() {
        let mut a = FrameAllocator::<1>::new(0, 8);
        a.reserve_range(0, 2);
        let mut i = 0;
        while i < 4 {
            let op: u8 = kani::any();
            if op & 1 == 0 {
                if let Some(f) = a.alloc() {
                    let _ = a.free(f);
                }
            } else {
                let idx: usize = kani::any();
                kani::assume(idx < 8);
                let _ = a.free(PhysFrame::from_address(idx * FRAME_SIZE));
            }
            invariants(&a);
            i += 1;
        }
    }

    /// Contiguous allocation marks exactly the requested run.
    #[kani::proof]
    #[kani::unwind(12)]
    fn contiguous_alloc_is_contiguous() {
        let mut a = FrameAllocator::<1>::new(0, 8);
        a.reserve_range(0, 1);
        let f = a.alloc_contiguous(4).unwrap();
        let start = f.address() / FRAME_SIZE;
        let mut j = 0;
        while j < 4 {
            assert!(a.is_allocated_index(start + j));
            j += 1;
        }
        assert!(a.free_contiguous(f, 4).is_ok());
        assert_eq!(a.allocated_frames(), 1); // the reserved frame
        invariants(&a);
    }
}

#[path = "../../arch/riscv64/src/asid_alloc.rs"]
mod asid_alloc;

#[path = "../../arch/riscv64/src/paging_core.rs"]
mod paging_core;

#[cfg(kani)]
mod asid_proofs {
    use super::asid_alloc::{AsidAllocator, AsidError};

    /// ASID 0 is the kernel's; allocation never returns it.
    #[kani::proof]
    #[kani::unwind(70)]
    fn zero_is_reserved() {
        let mut a = AsidAllocator::<1>::new();
        let x = a.alloc().unwrap();
        assert_ne!(x, 0);
        assert_eq!(a.free(0), Err(AsidError::Reserved));
    }

    /// Concurrent allocations get distinct, non-zero ASIDs.
    #[kani::proof]
    #[kani::unwind(70)]
    fn alloc_is_unique() {
        let mut a = AsidAllocator::<1>::new();
        let x = a.alloc().unwrap();
        let y = a.alloc().unwrap();
        let z = a.alloc().unwrap();
        assert!(x != 0 && y != 0 && z != 0);
        assert!(x != y && x != z && y != z);
        assert!(a.is_allocated(x) && a.is_allocated(y) && a.is_allocated(z));
    }

    /// Reserved, out-of-range and double frees are rejected.
    #[kani::proof]
    #[kani::unwind(70)]
    fn free_rejects_reserved_double_and_invalid() {
        let mut a = AsidAllocator::<1>::new();
        let x = a.alloc().unwrap();
        assert_eq!(a.free(x), Ok(()));
        assert_eq!(a.free(x), Err(AsidError::NotAllocated));
        assert_eq!(a.free(0), Err(AsidError::Reserved));
        assert_eq!(a.free(1000), Err(AsidError::Invalid));
    }

    /// A freed ASID is reusable immediately.
    #[kani::proof]
    #[kani::unwind(70)]
    fn free_then_alloc_reuses() {
        let mut a = AsidAllocator::<1>::new();
        let x = a.alloc().unwrap();
        assert_eq!(a.free(x), Ok(()));
        assert_eq!(a.alloc(), Some(x));
        assert!(a.is_allocated(x));
    }

    /// Arbitrary alloc/free interleavings never allocate ASID 0 and keep the
    /// bitmap within its capacity.
    #[kani::proof]
    #[kani::unwind(70)]
    fn random_ops_preserve_invariants() {
        let mut a = AsidAllocator::<1>::new();
        let mut i = 0;
        while i < 4 {
            let op: u8 = kani::any();
            if op & 1 == 0 {
                if let Some(x) = a.alloc() {
                    assert_ne!(x, 0);
                    let _ = a.free(x);
                }
            } else {
                let x: u16 = kani::any();
                let _ = a.free(x);
            }
            assert!(a.is_allocated(0));
            assert!(a.allocated_count() <= a.n_asids() - 1);
            i += 1;
        }
    }
}

#[cfg(kani)]
mod paging_proofs {
    use super::paging_core::*;

    const BASE: usize = 0x1000;
    const N: usize = 8;
    const ENTRIES: usize = 8;

    // A small page-table memory: 8 frames, each with 8 PTE slots.  The
    // harnesses keep every VPN index below ENTRIES, so this is an exact
    // model of the walk for the tested addresses (the real tables have
    // 512 entries; the logic is index-agnostic).
    struct Mock {
        frames: [[u64; ENTRIES]; N],
        used: [bool; N],
    }

    impl Mock {
        fn new() -> Self {
            Self {
                frames: [[0; ENTRIES]; N],
                used: [false; N],
            }
        }

        fn addr(i: usize) -> usize {
            BASE + i * PAGE_SIZE
        }

        fn idx(addr: usize) -> usize {
            (addr - BASE) / PAGE_SIZE
        }
    }

    impl PageTableMemory for Mock {
        fn alloc_table(&mut self) -> Option<usize> {
            let mut i = 0;
            while i < N {
                if !self.used[i] {
                    self.used[i] = true;
                    self.frames[i] = [0; ENTRIES];
                    return Some(Self::addr(i));
                }
                i += 1;
            }
            None
        }

        fn read_pte(&self, table: usize, index: usize) -> u64 {
            assert!(index < ENTRIES);
            self.frames[Self::idx(table)][index]
        }

        fn write_pte(&mut self, table: usize, index: usize, pte: u64) {
            assert!(index < ENTRIES);
            self.frames[Self::idx(table)][index] = pte;
        }
    }

    /// PTE encode/decode round-trip for any aligned 32-bit physical address.
    #[kani::proof]
    fn pte_roundtrip() {
        let raw: u32 = kani::any();
        let pa = (raw as usize) & !(PAGE_SIZE - 1);
        let flags = PteFlags::kernel_rw();
        let pte = pte_from_pa(pa, flags);
        assert_eq!(pte_pa(pte), pa);
        assert_eq!(pte_flags(pte).bits(), flags.bits());
        assert!(pte_is_leaf(pte));
    }

    /// Map -> translate -> unmap with symbolic page indices (0..7) that
    /// stay inside the small mock tables.
    #[kani::proof]
    #[kani::unwind(12)]
    fn map_translate_unmap() {
        let mut mem = Mock::new();
        let pt = PageTable::new(&mut mem).unwrap();

        let v: u8 = kani::any();
        let va = 0x4000_0000 + ((v as usize) & 0x7) * PAGE_SIZE;
        let p: u8 = kani::any();
        let pa = 0x2000_0000 + ((p as usize) & 0x7) * PAGE_SIZE;

        pt.map(&mut mem, va, pa, PteFlags::kernel_rw()).unwrap();
        assert_eq!(pt.translate(&mem, va), Some((pa, PteFlags::kernel_rw())));

        let old = pt.unmap(&mut mem, va).unwrap();
        assert_eq!(pte_pa(old), pa);
        assert!(pt.translate(&mem, va).is_none());
        assert_eq!(pt.unmap(&mut mem, va), Err(PagingError::NotMapped));
    }

    /// Two pages in different 2 MiB regions force separate L0 tables.
    #[kani::proof]
    #[kani::unwind(12)]
    fn cross_2mib_boundary() {
        let mut mem = Mock::new();
        let pt = PageTable::new(&mut mem).unwrap();
        let va1 = 0x4000_0000;
        let va2 = 0x4020_0000;
        let pa1 = 0x2000_0000;
        let pa2 = 0x2000_1000;
        pt.map(&mut mem, va1, pa1, PteFlags::kernel_rw()).unwrap();
        pt.map(&mut mem, va2, pa2, PteFlags::kernel_rw()).unwrap();
        assert_eq!(pt.translate(&mem, va1), Some((pa1, PteFlags::kernel_rw())));
        assert_eq!(pt.translate(&mem, va2), Some((pa2, PteFlags::kernel_rw())));
        assert!(pt.unmap(&mut mem, va1).is_ok());
        assert!(pt.unmap(&mut mem, va2).is_ok());
    }

    /// W^X is rejected before any tables are allocated.
    #[kani::proof]
    fn wxorx_rejected() {
        let mut mem = Mock::new();
        let pt = PageTable::new(&mut mem).unwrap();
        let bad = PteFlags::new(PTE_V | PTE_R | PTE_W | PTE_X);
        assert_eq!(
            pt.map(&mut mem, 0x4000_0000, 0x2000_0000, bad),
            Err(PagingError::InvalidFlags)
        );
    }

    /// Changing permissions preserves the physical address.
    #[kani::proof]
    #[kani::unwind(12)]
    fn protect_preserves_pa() {
        let mut mem = Mock::new();
        let pt = PageTable::new(&mut mem).unwrap();
        let va = 0x4000_0000;
        let pa = 0x2000_0000;
        pt.map(&mut mem, va, pa, PteFlags::kernel_rw()).unwrap();
        pt.protect(&mut mem, va, PteFlags::user_rx()).unwrap();
        let (got, flags) = pt.translate(&mem, va).unwrap();
        assert_eq!(got, pa);
        assert!(flags.user() && flags.executable() && !flags.writable());
    }

    /// User mappings are U=1, not global, and obey W^X.
    #[kani::proof]
    fn user_flags_are_unprivileged() {
        let rw = PteFlags::user_rw();
        let rx = PteFlags::user_rx();
        let ro = PteFlags::user_ro();
        assert!(rw.user() && rw.readable() && rw.writable() && !rw.executable());
        assert!(rx.user() && rx.readable() && rx.executable() && !rx.writable());
        assert!(ro.user() && ro.readable() && !ro.writable() && !ro.executable());
        assert!(rw.valid() && rx.valid() && ro.valid());
        assert_eq!(rw.bits() & PTE_G, 0);
        assert_eq!(rx.bits() & PTE_G, 0);
        assert_eq!(ro.bits() & PTE_G, 0);
    }

    /// Kernel mappings are global (shared by every AS) and supervisor-only.
    #[kani::proof]
    fn kernel_flags_are_global_and_supervisor() {
        let rw = PteFlags::kernel_rw();
        let rx = PteFlags::kernel_rx();
        let ro = PteFlags::kernel_ro();
        assert!(rw.bits() & PTE_G != 0 && rw.bits() & PTE_U == 0);
        assert!(rx.bits() & PTE_G != 0 && rx.bits() & PTE_U == 0);
        assert!(ro.bits() & PTE_G != 0 && ro.bits() & PTE_U == 0);
        assert!(rw.writable() && !rw.executable());
        assert!(rx.executable() && !rx.writable());
    }

    /// A user mapping translates with the expected privileges, and W|X is
    /// rejected for user PTEs just as it is for kernel PTEs.
    #[kani::proof]
    #[kani::unwind(12)]
    fn user_mapping_translates() {
        let mut mem = Mock::new();
        let pt = PageTable::new(&mut mem).unwrap();
        let va = 0x1_0000_0000; // root entry 4, VPN2=4 (< 8)
        let pa = 0x2000_0000;
        pt.map(&mut mem, va, pa, PteFlags::user_rx()).unwrap();
        let (got, flags) = pt.translate(&mem, va).unwrap();
        assert_eq!(got, pa);
        assert!(flags.user() && flags.readable() && flags.executable());
        assert!(!flags.writable());

        let bad = PteFlags::new(PTE_V | PTE_R | PTE_W | PTE_X | PTE_U);
        assert_eq!(
            pt.map(&mut mem, va + PAGE_SIZE, pa + PAGE_SIZE, bad),
            Err(PagingError::InvalidFlags)
        );
    }

    /// The user window (4 GiB .. 5 GiB) and the stack/scratch addresses are
    /// canonical Sv39 addresses.
    #[kani::proof]
    fn user_window_is_canonical() {
        let base = 0x1_0000_0000usize;
        let top = 0x1_4000_0000usize;
        assert!(is_canonical(base));
        assert!(is_canonical(top - 1));
        assert!(is_canonical(base + 0x0100_0000 - 1)); // user stack top
        assert!(is_canonical(base + 0x00a0_0000)); // shootdown scratch
    }

    /// `fork`'s leaf-copy primitive preserves the source flags, maps the
    /// destination to the new frame, and leaves the source mapping intact.
    #[kani::proof]
    #[kani::unwind(12)]
    fn copy_leaf_preserves_mapping() {
        let mut mem = Mock::new();
        let src = PageTable::new(&mut mem).unwrap();
        let dst = PageTable::new(&mut mem).unwrap();

        let v: u8 = kani::any();
        let va = 0x4000_0000 + ((v as usize) & 0x7) * PAGE_SIZE;
        let p: u8 = kani::any();
        let src_pa = 0x2000_0000 + ((p as usize) & 0x7) * PAGE_SIZE;
        let n: u8 = kani::any();
        let new_pa = 0x3000_0000 + ((n as usize) & 0x7) * PAGE_SIZE;
        kani::assume(new_pa != src_pa);

        let flags = PteFlags::user_rx();
        src.map(&mut mem, va, src_pa, flags).unwrap();
        let live_pte = pte_from_pa(src_pa, flags);
        dst.copy_leaf(&mut mem, va, live_pte, new_pa).unwrap();

        assert_eq!(dst.translate(&mem, va), Some((new_pa, flags)));
        assert_eq!(src.translate(&mem, va), Some((src_pa, flags)));
    }

    /// A non-leaf source PTE is rejected before any destination table is
    /// touched.
    #[kani::proof]
    fn copy_leaf_rejects_non_leaf() {
        let mut mem = Mock::new();
        let dst = PageTable::new(&mut mem).unwrap();
        assert_eq!(
            dst.copy_leaf(&mut mem, 0x4000_0000, 0, 0x2000_0000),
            Err(PagingError::NotMapped)
        );
    }
}

#[path = "../../arch/riscv64/src/refcount.rs"]
mod refcount;

#[cfg(kani)]
mod refcount_proofs {
    use super::refcount::RefCount;

    /// The last release returns true exactly once, after which the count is
    /// zero; retain increments a live count.
    #[kani::proof]
    #[kani::unwind(5)]
    fn last_release_is_unique() {
        let n: usize = kani::any();
        kani::assume(n >= 1 && n <= 4);
        let r = RefCount::new(n);
        let mut i = 1;
        while i < n {
            assert!(!r.release());
            i += 1;
        }
        assert!(r.release());
        assert_eq!(r.get(), 0);
    }

    /// Arbitrary retain/release sequences agree with a plain integer model.
    #[kani::proof]
    #[kani::unwind(6)]
    fn random_ops_match_model() {
        let r = RefCount::new(1);
        let mut model: usize = 1;
        let mut i = 0;
        while i < 4 {
            let op: bool = kani::any();
            if op {
                r.retain();
                model += 1;
            } else if model > 1 {
                assert!(!r.release());
                model -= 1;
            } else {
                assert!(r.release());
                model = 0;
                break;
            }
            assert_eq!(r.get(), model);
            i += 1;
        }
        assert_eq!(r.get(), model);
    }
}

#[path = "../../common/src/child_table.rs"]
mod child_table;

#[cfg(kani)]
mod child_table_proofs {
    use super::child_table::{first_free_slot, MAX_CHILDREN};

    /// The child-slot allocator only returns a free in-range index, and
    /// reports full exactly when every slot is occupied.
    #[kani::proof]
    fn first_free_slot_is_sound() {
        let occupied: u64 = kani::any();
        match first_free_slot(occupied) {
            Some(slot) => {
                assert!(slot < MAX_CHILDREN);
                assert_eq!(occupied & (1u64 << slot), 0);
            }
            None => assert_eq!(occupied, u64::MAX),
        }
        assert_eq!(first_free_slot(occupied).is_some(), occupied != u64::MAX);
    }
}

#[cfg(kani)]
mod oom_proofs {
    use super::oom::{choose_victim, Candidate};

    #[kani::proof]
    fn victim_is_unprotected_and_largest() {
        let a = Candidate {
            pid: kani::any(),
            rss_bytes: kani::any(),
            protected: kani::any(),
        };
        let b = Candidate {
            pid: kani::any(),
            rss_bytes: kani::any(),
            protected: kani::any(),
        };
        kani::assume(a.pid != b.pid);
        let candidates = [a, b];
        if let Some(pid) = choose_victim(&candidates) {
            let chosen = if a.pid == pid { a } else { b };
            assert!(!chosen.protected);
            if !a.protected {
                assert!(chosen.rss_bytes >= a.rss_bytes);
            }
            if !b.protected {
                assert!(chosen.rss_bytes >= b.rss_bytes);
            }
        }
    }
}

#[cfg(kani)]
mod task_ref_proofs {
    use super::task_ref::TaskRef;

    #[kani::proof]
    fn generation_tags_slots() {
        let slot: u16 = kani::any();
        let generation: u32 = kani::any();
        let other: u32 = kani::any();
        let task = TaskRef::new(slot, generation);
        assert_eq!(task.slot(), slot);
        assert_eq!(task.generation(), generation);
        assert_eq!(task.matches(generation), true);
        assert_eq!(task.matches(other), generation == other);
    }
}

#[cfg(kani)]
mod task_ref_bits_proofs {
    use super::task_ref::TaskRef;

    #[kani::proof]
    fn bits_round_trip_for_real_slots() {
        let slot: u16 = kani::any();
        let generation: u32 = kani::any();
        kani::assume(slot != u16::MAX);
        let task = TaskRef::new(slot, generation);
        let decoded = TaskRef::from_bits(task.to_bits());
        assert_eq!(decoded.slot(), slot);
        assert_eq!(decoded.generation(), generation);
        assert!(!decoded.is_none());
    }

    #[kani::proof]
    fn zero_low_half_is_the_none_encoding() {
        let bits: u64 = kani::any();
        assert_eq!(TaskRef::from_bits(bits).is_none(), bits as u16 == 0);
    }
}

#[cfg(kani)]
mod generation_proofs {
    use super::generation::GenerationTable;
    use super::task_ref::TaskRef;

    #[kani::proof]
    fn handles_validate_against_current_generation() {
        let slot: usize = kani::any();
        kani::assume(slot < 4);
        let table = GenerationTable::<4>::new();
        let handle = table.handle(slot).unwrap();
        assert!(table.validate(handle));
        let other: u32 = kani::any();
        kani::assume(other != handle.generation());
        assert!(!table.validate(TaskRef::new(handle.slot(), other)));
    }

    #[kani::proof]
    fn out_of_range_slots_are_rejected() {
        let slot: usize = kani::any();
        kani::assume(slot >= 4);
        let table = GenerationTable::<4>::new();
        assert_eq!(table.handle(slot), None);
        assert_eq!(table.get(slot), 0);
    }
}

#[cfg(kani)]
mod reap_proofs {
    use super::reap::{deferred_free_ready, may_reap, ReapFacts};

    #[kani::proof]
    fn reap_requires_exit_and_local_switch() {
        let facts = ReapFacts {
            exited: kani::any(),
            on_cpu: kani::any(),
            last_cpu: kani::any(),
            this_cpu: kani::any(),
            generation_valid: kani::any(),
        };
        if may_reap(facts) {
            assert!(facts.exited);
            assert!(!facts.on_cpu);
            assert_eq!(facts.last_cpu, facts.this_cpu);
            assert!(facts.generation_valid);
        }
    }

    #[kani::proof]
    fn deferred_free_needs_zero_refs_and_elapsed_epoch() {
        let refs: u32 = kani::any();
        let free_epoch: u64 = kani::any();
        let min_epoch: u64 = kani::any();
        if deferred_free_ready(refs, free_epoch, min_epoch) {
            assert_eq!(refs, 0);
            assert!(free_epoch != 0);
            assert!(free_epoch <= min_epoch);
        }
    }
}

#[cfg(kani)]
mod process_proofs {
    use super::process::{wait_action, wait_status, State, WaitAction, WaitOptions};

    #[kani::proof]
    fn zombies_always_report_reapable() {
        let options = WaitOptions {
            nohang: kani::any(),
            untraced: kani::any(),
            continued: kani::any(),
        };
        let action = wait_action(
            State::Zombie,
            true,
            true,
            options,
            kani::any(),
            kani::any(),
        );
        assert_eq!(action, WaitAction::Reap);
    }

    #[kani::proof]
    fn non_child_is_never_reported() {
        let options = WaitOptions {
            nohang: kani::any(),
            untraced: kani::any(),
            continued: kani::any(),
        };
        let action = wait_action(
            State::Live,
            false,
            true,
            options,
            kani::any(),
            kani::any(),
        );
        assert_eq!(action, WaitAction::NoChild);
    }

    #[kani::proof]
    fn signal_death_replaces_status_encoding() {
        let status: i64 = kani::any();
        let signal: u64 = kani::any();
        kani::assume(signal != 0);
        assert_eq!(wait_status(status, signal), signal as u32);
    }
}

#[cfg(kani)]
mod frame_cache_proofs {
    use super::frame_cache::FrameCache;

    #[kani::proof]
    fn bounded_lifo_cache() {
        let a: usize = kani::any();
        let b: usize = kani::any();
        let mut cache = FrameCache::<2>::new();
        assert!(cache.push(a));
        assert!(cache.push(b));
        assert!(!cache.push(a));
        assert_eq!(cache.pop(), Some(b));
        assert_eq!(cache.pop(), Some(a));
        assert_eq!(cache.pop(), None);
    }
}

#[cfg(kani)]
mod va_proofs {
    use super::va::VaSpace;

    const BASE: usize = 0x1000_0000;
    const END: usize = BASE + 64 * 4096;
    type Small = VaSpace<BASE, END, 8>;

    #[kani::proof]
    #[kani::unwind(8)]
    fn allocation_stays_in_window() {
        let mut space = Small::new();
        let pages: usize = kani::any();
        let align: usize = kani::any();
        kani::assume(pages >= 1 && pages <= 16);
        kani::assume(matches!(align, 4096 | 8192 | 16384 | 65536));
        if let Some(start) = space.alloc(pages, align) {
            assert!(start >= BASE);
            assert!(start % align == 0);
            assert!(start + pages * 4096 <= END);
            assert!(space.free(start, pages));
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prefix_keeps_data_aligned() {
        let mut space = Small::new();
        let pages: usize = kani::any();
        kani::assume(pages >= 1 && pages <= 8);
        if let Some(header) = space.alloc_prefix(pages, 65536) {
            let data = header + 4096;
            assert_eq!(data % 65536, 0);
            assert!(header >= BASE);
            assert!(space.free(header, pages + 1));
        }
    }
}

#[cfg(kani)]
mod buddy_proofs {
    use super::buddy::BuddyAllocator;
    use super::frame_alloc::{FrameError, PhysFrame, FRAME_SIZE};

    const BASE: usize = 0x8000_0000;
    type Small = BuddyAllocator<1, 2, 3>;

    #[repr(align(4096))]
    struct Arena([u8; 4 * FRAME_SIZE]);

    fn allocator(arena: &mut Arena, reserve: usize) -> Small {
        let mut b = Small::new(BASE, arena.0.as_mut_ptr() as usize, 4);
        b.reserve_range(0, reserve);
        b
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn reserved_frames_are_never_allocated() {
        let mut arena = Arena([0; 4 * FRAME_SIZE]);
        let mut b = allocator(&mut arena, 2);
        let first = b.alloc().unwrap();
        let second = b.alloc().unwrap();
        assert!(first.address() >= BASE + 2 * FRAME_SIZE);
        assert!(second.address() >= BASE + 2 * FRAME_SIZE);
        assert_ne!(first, second);
        assert!(b.alloc().is_none());
        assert_eq!(b.free_frames(), 0);
        assert_eq!(b.reserved_frames(), 2);
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn split_and_merge_round_trip() {
        let mut arena = Arena([0; 4 * FRAME_SIZE]);
        let mut b = allocator(&mut arena, 2);
        let before = (b.free_frames(), b.allocated_frames(), b.reserved_frames());
        let frame = b.alloc_order(1).unwrap();
        assert_eq!(frame.address(), BASE + 2 * FRAME_SIZE);
        assert_eq!(b.free_frames(), before.0 - 2);
        assert!(b.free_order(frame, 1).is_ok());
        assert_eq!(
            (b.free_frames(), b.allocated_frames(), b.reserved_frames()),
            before
        );
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn double_free_is_rejected() {
        let mut arena = Arena([0; 4 * FRAME_SIZE]);
        let mut b = allocator(&mut arena, 2);
        let frame = b.alloc().unwrap();
        assert!(b.free(frame).is_ok());
        assert_eq!(b.free(frame), Err(FrameError::NotAllocated));
        assert_eq!(b.free(PhysFrame::from_address(BASE)), Err(FrameError::Reserved));
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn release_builds_an_aligned_run() {
        let mut arena = Arena([0; 4 * FRAME_SIZE]);
        let mut b = Small::new(BASE, arena.0.as_mut_ptr() as usize, 4);
        b.reserve_range(0, 4);
        b.release_range(0, 4);
        let run = b.alloc_contiguous(4).unwrap();
        assert_eq!(run.address(), BASE);
        assert!(b.free_contiguous(run, 4).is_ok());
    }
}

#[path = "../../common/src/slab.rs"]
mod slab;

#[cfg(kani)]
mod slab_proofs {
    use super::slab::{Backend, Chunk, ChunkHeader, Slab, MAX_BLOCK};

    #[repr(align(64))]
    struct Aligned([u8; 1024]);

    struct Arena {
        base: *mut u8,
        len: usize,
        next: usize,
        header: ChunkHeader,
    }

    impl Arena {
        fn new(base: *mut u8, len: usize) -> Self {
            Self {
                base,
                len,
                next: 0,
                header: ChunkHeader {
                    next: core::ptr::null_mut(),
                    data: core::ptr::null_mut(),
                    size: 0,
                    in_use: 0,
                    kind: super::slab::CHUNK_SEGMENT,
                },
            }
        }
    }

    impl Backend for Arena {
        fn alloc_chunk(&mut self, size: usize, align: usize) -> Option<Chunk> {
            let aligned = (self.next + align - 1) & !(align - 1);
            if aligned.checked_add(size).is_none() || aligned + size > self.len {
                return None;
            }
            self.next = aligned + size;
            let data = unsafe { self.base.add(aligned) };
            Some(Chunk {
                data,
                header: &mut self.header,
            })
        }

        fn free_chunk(&mut self, _header: *mut ChunkHeader) {}
    }

    /// Every accepted request is rounded up to a class that satisfies its
    /// size and alignment without exceeding the largest class.
    #[kani::proof]
    fn class_rounds_up_request() {
        let size: usize = kani::any();
        let align: usize = kani::any();
        kani::assume(size >= 1 && size <= MAX_BLOCK);
        kani::assume(matches!(align, 1 | 2 | 4 | 8 | 16 | 32 | 64));
        let index = Slab::<Arena>::class_for(size, align).expect("request should fit a class");
        let block = Slab::<Arena>::block_size(index);
        assert!(block >= size);
        assert!(block >= align);
        assert!(block <= MAX_BLOCK);
    }

    /// The free list is LIFO: a freed block is returned by the next
    /// allocation, and live allocations are distinct.
    #[kani::proof]
    #[kani::unwind(4)]
    fn free_list_reuses_last_block() {
        let mut storage = Aligned([0u8; 1024]);
        let mut slab = Slab::new(Arena::new(storage.0.as_mut_ptr(), storage.0.len()), 256);
        let index = Slab::<Arena>::class_for(64, 8).unwrap();

        let a = slab.alloc(64, 8);
        let b = slab.alloc(64, 8);
        assert!(!a.is_null());
        assert!(!b.is_null());
        assert_ne!(a, b);

        slab.free(a, 64, 8);
        let c = slab.alloc(64, 8);
        assert_eq!(a, c);
        assert_eq!(slab.in_use(index), 2);

        slab.free(b, 64, 8);
        slab.free(c, 64, 8);
        assert_eq!(slab.in_use(index), 0);
    }
}
