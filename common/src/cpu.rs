//! Architecture-independent CPU primitives.
//!
//! Policy code in `common` needs a few local-CPU operations that differ only
//! in encoding between the ports: saving/restoring the interrupt-enable
//! state, identifying the running CPU, halting, TLB invalidation and
//! reschedule IPIs.  Each architecture implements [`CpuOps`] on a zero-sized
//! selector type; the shared code stays generic and never names the
//! RISC-V or x86 register set.

use core::marker::PhantomData;

/// Local CPU operations used by architecture-independent kernel code.
///
/// Implementations must describe *this* CPU.  `IrqState` is an opaque token
/// produced by [`CpuOps::irq_save`] and consumed by [`CpuOps::irq_restore`];
/// it must not be inspected by generic code.
pub trait CpuOps {
    /// Saved interrupt-enable state.
    type IrqState: Copy;

    /// Index of the CPU executing this call.
    fn current_cpu() -> usize;

    /// Disable local interrupts and return the previous state.
    fn irq_save() -> Self::IrqState;

    /// Restore a state returned by [`CpuOps::irq_save`].
    fn irq_restore(state: Self::IrqState);

    fn irqs_enabled() -> bool;

    /// Wait for the next interrupt without permanently changing the
    /// interrupt-enable state.
    fn wait_for_interrupt();

    /// Stop this CPU forever.  Used for unrecoverable boot or panic paths.
    fn halt() -> !;

    /// Invalidate every non-global TLB entry on this CPU.
    fn flush_tlb_all();

    /// Invalidate one virtual page on this CPU.
    fn flush_tlb_page(address: u64);

    /// Ask another CPU to re-enter the scheduler.  Returns false when the
    /// target cannot currently receive an IPI.
    fn send_reschedule_ipi(cpu: usize) -> bool;
}

/// RAII guard that restores the interrupt state saved at construction.
pub struct IrqGuard<C: CpuOps> {
    state: C::IrqState,
    _cpu: PhantomData<C>,
}

impl<C: CpuOps> IrqGuard<C> {
    pub fn new() -> Self {
        Self {
            state: C::irq_save(),
            _cpu: PhantomData,
        }
    }

    /// Restore the saved state early instead of waiting for `Drop`.
    pub fn release(self) {
        drop(self);
    }
}

impl<C: CpuOps> Default for IrqGuard<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C: CpuOps> Drop for IrqGuard<C> {
    fn drop(&mut self) {
        C::irq_restore(self.state);
    }
}

/// Run `f` with local interrupts disabled, restoring the previous state.
pub fn without_interrupts<C: CpuOps, R>(f: impl FnOnce() -> R) -> R {
    let _guard = IrqGuard::<C>::new();
    f()
}

/// Check that an implementation saves and restores the interrupt state.
///
/// This runs during boot on both ports, before any task can race with it.
pub fn self_test<C: CpuOps>() {
    let was_enabled = C::irqs_enabled();
    let state = C::irq_save();
    assert!(
        !C::irqs_enabled(),
        "CpuOps::irq_save left interrupts enabled"
    );
    C::irq_restore(state);
    assert_eq!(
        C::irqs_enabled(),
        was_enabled,
        "CpuOps::irq_restore did not restore the saved state"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    static ENABLED: AtomicBool = AtomicBool::new(true);
    static CPU: AtomicUsize = AtomicUsize::new(3);
    static FLUSHES: AtomicUsize = AtomicUsize::new(0);

    struct MockCpu;

    impl CpuOps for MockCpu {
        type IrqState = bool;

        fn current_cpu() -> usize {
            CPU.load(Ordering::Relaxed)
        }

        fn irq_save() -> Self::IrqState {
            ENABLED.swap(false, Ordering::AcqRel)
        }

        fn irq_restore(state: Self::IrqState) {
            ENABLED.store(state, Ordering::Release);
        }

        fn irqs_enabled() -> bool {
            ENABLED.load(Ordering::Acquire)
        }

        fn wait_for_interrupt() {}

        fn halt() -> ! {
            panic!("mock halt")
        }

        fn flush_tlb_all() {
            FLUSHES.fetch_add(1, Ordering::Relaxed);
        }

        fn flush_tlb_page(_address: u64) {
            FLUSHES.fetch_add(1, Ordering::Relaxed);
        }

        fn send_reschedule_ipi(_cpu: usize) -> bool {
            true
        }
    }

    #[test]
    fn guard_restores_the_saved_state() {
        ENABLED.store(true, Ordering::Release);
        {
            let _guard = IrqGuard::<MockCpu>::new();
            assert!(!MockCpu::irqs_enabled());
        }
        assert!(MockCpu::irqs_enabled());
    }

    #[test]
    fn guard_keeps_disabled_state_disabled() {
        ENABLED.store(false, Ordering::Release);
        {
            let _guard = IrqGuard::<MockCpu>::new();
            assert!(!MockCpu::irqs_enabled());
        }
        assert!(!MockCpu::irqs_enabled());
    }

    #[test]
    fn without_interrupts_runs_the_closure() {
        ENABLED.store(true, Ordering::Release);
        let seen = Cell::new(false);
        let value = without_interrupts::<MockCpu, _>(|| {
            seen.set(!MockCpu::irqs_enabled());
            7
        });
        assert_eq!(value, 7);
        assert!(seen.get());
        assert!(MockCpu::irqs_enabled());
    }

    #[test]
    fn self_test_checks_the_contract() {
        ENABLED.store(true, Ordering::Release);
        self_test::<MockCpu>();
        ENABLED.store(false, Ordering::Release);
        self_test::<MockCpu>();
    }

    #[test]
    fn current_cpu_and_flush_dispatch() {
        assert_eq!(MockCpu::current_cpu(), 3);
        let before = FLUSHES.load(Ordering::Relaxed);
        MockCpu::flush_tlb_all();
        MockCpu::flush_tlb_page(0x1000);
        assert_eq!(FLUSHES.load(Ordering::Relaxed), before + 2);
        assert!(MockCpu::send_reschedule_ipi(1));
    }
}
