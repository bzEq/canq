//! Cross-CPU TLB shootdown.
//!
//! A single outstanding request is serialized by `TLB_LOCK`.  The requester
//! increments a sequence, publishes the virtual address, IPIs every other
//! online CPU, and waits for their acknowledgements.  The IPI handler does
//! not take the lock, so it can run while the requester waits.
//!
//! The current user tests use separate address-space roots, so this is
//! exercised by a kernel self-test that remaps a shared VMALLOC page.

use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use canq_common::shootdown::{ShootdownSlot, MAX_SHOOTDOWN_PAGES};

use crate::addr::HHDM_BASE;
use crate::page_table::{
    kernel_root, remap_4k, unmap_4k, zero_frame, PageTableBuilder, PTE_NX, PTE_PRESENT, PTE_WRITE,
};
use crate::{apic, cpu, frames, percpu, task, vmalloc};

/// A TLB requester must be able to acknowledge another CPU's shootdown while
/// it waits for the single request slot.  Keeping IRQs disabled while
/// spinning can deadlock two CPUs that shoot each other down.
struct TlbLock {
    locked: AtomicBool,
}

impl TlbLock {
    const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> TlbLockGuard<'_> {
        let flags = unsafe { cpu::interrupt_save_disable() };
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            cpu::interrupts_enable();
            core::hint::spin_loop();
            cpu::interrupts_disable();
        }
        TlbLockGuard {
            lock: self,
            flags,
        }
    }
}

struct TlbLockGuard<'a> {
    lock: &'a TlbLock,
    flags: u64,
}

impl Drop for TlbLockGuard<'_> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        unsafe {
            cpu::interrupt_restore(self.flags);
        }
    }
}

static TLB_LOCK: TlbLock = TlbLock::new();
static SLOT: ShootdownSlot<{ percpu::MAX_CPUS }> = ShootdownSlot::new();

fn this_cpu() -> usize {
    let pc = unsafe { percpu::current() };
    if pc.is_null() {
        0
    } else {
        unsafe { (*pc).cpu_index as usize }
    }
}

/// Invalidate `va` on this CPU and on every other online CPU.
///
/// The caller must already have updated the page table.  Only one requester
/// may run at a time; handlers never block on `TLB_LOCK`.
pub fn invalidate(va: u64) {
    invalidate_pages(va, 1);
}

/// Invalidate a page range on this CPU and every other online CPU.
pub fn invalidate_range(va: u64, pages: usize) {
    let mut done = 0;
    while done < pages {
        let batch = core::cmp::min(pages - done, MAX_SHOOTDOWN_PAGES);
        invalidate_pages(va + done as u64 * 4096, batch);
        done += batch;
    }
}

fn invalidate_pages(va: u64, pages: usize) {
    assert!(pages > 0 && pages <= MAX_SHOOTDOWN_PAGES);
    let _guard = TLB_LOCK.lock();

    let mut i = 0;
    while i < pages {
        cpu::invlpg(va + i as u64 * 4096);
        i += 1;
    }

    let self_cpu = this_cpu();
    let mut mask = 0usize;
    for cpu in 0..percpu::MAX_CPUS {
        if cpu == self_cpu {
            continue;
        }
        let pc = percpu::get(cpu);
        if unsafe { (*pc).online } == 0 {
            continue;
        }
        mask |= 1 << cpu;
    }
    if mask == 0 {
        return;
    }

    assert!(SLOT.try_claim(), "TLB shootdown slot busy");
    let gen = SLOT.publish(mask, va as usize, pages, 0);

    for cpu in 0..percpu::MAX_CPUS {
        if mask & (1 << cpu) == 0 {
            continue;
        }
        let pc = percpu::get(cpu);
        unsafe {
            apic::send_ipi_to((*pc).lapic_id as u8, apic::RESCHEDULE_VECTOR);
        }
    }

    let start = cpu::rdtsc();
    while SLOT.pending() != 0 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!(
                "TLB shootdown timeout: va={va:#x} gen={gen} pending={}",
                SLOT.pending()
            );
        }
        core::hint::spin_loop();
    }
    // `complete` asserts the pending count reached zero, so a lost
    // acknowledgement cannot silently retire a request.
    SLOT.complete();
}

/// Handle the shootdown part of a reschedule IPI on this CPU.
pub fn on_ipi() {
    let pc = unsafe { percpu::current() };
    if pc.is_null() {
        return;
    }
    let cpu = unsafe { (*pc).cpu_index as usize };
    if cpu >= percpu::MAX_CPUS {
        return;
    }
    if let Some(request) = SLOT.try_ack(cpu) {
        debug_assert!(request.pages > 0 && request.pages <= MAX_SHOOTDOWN_PAGES);
        let mut i = 0;
        while i < request.pages {
            cpu::invlpg(request.start as u64 + i as u64 * 4096);
            i += 1;
        }
        SLOT.ack(cpu, request.gen);
    }
}

static TEST_VA: AtomicU64 = AtomicU64::new(0);
static TEST_FIRST: AtomicU64 = AtomicU64::new(0);
static TEST_SECOND: AtomicU64 = AtomicU64::new(0);
static TEST_READY: AtomicBool = AtomicBool::new(false);
static TEST_GO: AtomicBool = AtomicBool::new(false);
static TEST_DONE: AtomicBool = AtomicBool::new(false);

fn test_worker() {
    let va = TEST_VA.load(Ordering::Acquire);
    let first = unsafe { ptr::read_volatile(va as *const u8) };
    TEST_FIRST.store(first as u64, Ordering::Release);
    TEST_READY.store(true, Ordering::Release);

    // The ACK is delivered by IPI, so keep interrupts enabled while waiting.
    cpu::interrupts_enable();
    while !TEST_GO.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }

    let second = unsafe { ptr::read_volatile(va as *const u8) };
    TEST_SECOND.store(second as u64, Ordering::Release);
    TEST_DONE.store(true, Ordering::Release);
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = cpu::rdtsc();
    while !condition() {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("TLB self-test timeout: {what}");
        }
        core::hint::spin_loop();
    }
}

/// Populate an AP's TLB with a mapping, remap the page from the BSP, shoot
/// down the stale translation, and verify the AP observes the new frame.
pub fn self_test(ap_count: usize) {
    if ap_count == 0 {
        return;
    }

    let va = vmalloc::alloc_va(1);
    let frame_a = frames::alloc_frame().expect("tlb self-test: frame A");
    let frame_b = frames::alloc_frame().expect("tlb self-test: frame B");
    unsafe {
        zero_frame(HHDM_BASE, frame_a);
        zero_frame(HHDM_BASE, frame_b);
        ptr::write_volatile((HHDM_BASE + frame_a) as *mut u8, 0xaa);
        ptr::write_volatile((HHDM_BASE + frame_b) as *mut u8, 0xbb);
    }

    {
        let mut source = frames::PageSource;
        let mut pt = PageTableBuilder::from_root(HHDM_BASE, &mut source, kernel_root(), false);
        pt.map_4k(va, frame_a, PTE_PRESENT | PTE_WRITE | PTE_NX);
    }

    TEST_VA.store(va, Ordering::Release);
    TEST_FIRST.store(0, Ordering::Relaxed);
    TEST_SECOND.store(0, Ordering::Relaxed);
    TEST_READY.store(false, Ordering::Release);
    TEST_GO.store(false, Ordering::Release);
    TEST_DONE.store(false, Ordering::Release);

    let exited_before = task::exited();
    let id = unsafe { task::spawn_on(1, test_worker) };

    wait_until("worker did not read the old mapping", || {
        TEST_READY.load(Ordering::Acquire)
    });
    assert!(
        unsafe {
            remap_4k(
                kernel_root(),
                va,
                HHDM_BASE,
                frame_b,
                PTE_PRESENT | PTE_WRITE | PTE_NX,
            )
        },
        "tlb self-test: remap failed"
    );
    invalidate(va);
    TEST_GO.store(true, Ordering::Release);

    wait_until("worker did not finish", || {
        TEST_DONE.load(Ordering::Acquire)
    });
    let first = TEST_FIRST.load(Ordering::Acquire);
    let second = TEST_SECOND.load(Ordering::Acquire);
    assert_eq!(first, 0xaa, "worker did not see the old mapping");
    assert_eq!(second, 0xbb, "stale TLB entry survived the shootdown");

    wait_until("worker stack was not reaped", || {
        task::exited().wrapping_sub(exited_before) >= 1
    });

    let unmapped = unsafe { unmap_4k(kernel_root(), va, HHDM_BASE) };
    assert_eq!(unmapped, Some(frame_b), "tlb self-test: bad unmap");
    invalidate(va);
    frames::free_frame(frame_a).expect("tlb self-test: free frame A");
    frames::free_frame(frame_b).expect("tlb self-test: free frame B");

    crate::println!(
        "canq-x86: tlb shootdown self-test ok: va={va:#x} first=0xaa second=0xbb task={id}"
    );
}
