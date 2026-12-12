//! Bounded interrupt-handler registry shared by both kernels.
//!
//! Architectures own their controllers (PLIC, IOAPIC/LAPIC) but agree on the
//! bookkeeping around a source: one top-half handler per source, an enabled
//! flag, and a hit counter.  Handlers run with interrupts disabled and must
//! only acknowledge their device; heavier work belongs in a bottom half.
//!
//! Registration happens during boot before the source is unmasked, so the
//! table uses atomics instead of a lock: dispatch performs a single atomic
//! load, and concurrent register/unregister calls are still race-free.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// A top half receives the source number that fired.
pub type Handler = fn(usize);

const _: () = assert!(core::mem::size_of::<Handler>() == core::mem::size_of::<usize>());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqError {
    InvalidSource,
    AlreadyRegistered,
    NotRegistered,
}

/// Per-source state.  The handler is a plain atomic function pointer rather
/// than a lock-protected `Option` because dispatch reads it on every
/// interrupt.
pub struct Slot {
    handler: AtomicUsize,
    enabled: AtomicBool,
    hits: AtomicU64,
}

impl Slot {
    pub const fn new() -> Self {
        Self {
            handler: AtomicUsize::new(0),
            enabled: AtomicBool::new(false),
            hits: AtomicU64::new(0),
        }
    }

    pub fn handler(&self) -> Option<Handler> {
        let raw = self.handler.load(Ordering::Acquire);
        if raw == 0 {
            None
        } else {
            // Registration only accepts the `Handler` type, so the stored
            // word is always a valid function pointer.
            Some(unsafe { core::mem::transmute::<usize, Handler>(raw) })
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
}

impl Default for Slot {
    fn default() -> Self {
        Self::new()
    }
}

/// Fixed-capacity table indexed by controller-specific source number.
pub struct Table<const N: usize> {
    slots: [Slot; N],
}

impl<const N: usize> Table<N> {
    pub const fn new() -> Self {
        Self {
            slots: [const { Slot::new() }; N],
        }
    }

    pub fn slot(&self, source: usize) -> Option<&Slot> {
        self.slots.get(source)
    }

    /// Install `handler` for `source`; the source stays disabled until the
    /// architecture programs its controller.
    pub fn register(&self, source: usize, handler: Handler) -> Result<(), IrqError> {
        let slot = self.slots.get(source).ok_or(IrqError::InvalidSource)?;
        slot.handler
            .compare_exchange(0, handler as usize, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| IrqError::AlreadyRegistered)
    }

    pub fn unregister(&self, source: usize) -> Result<(), IrqError> {
        let slot = self.slots.get(source).ok_or(IrqError::InvalidSource)?;
        if slot.handler.swap(0, Ordering::AcqRel) == 0 {
            return Err(IrqError::NotRegistered);
        }
        slot.enabled.store(false, Ordering::Release);
        Ok(())
    }

    pub fn set_enabled(&self, source: usize, enabled: bool) -> Result<(), IrqError> {
        let slot = self.slots.get(source).ok_or(IrqError::InvalidSource)?;
        slot.enabled.store(enabled, Ordering::Release);
        Ok(())
    }

    pub fn enabled(&self, source: usize) -> bool {
        self.slot(source).is_some_and(Slot::enabled)
    }

    pub fn hits(&self, source: usize) -> u64 {
        self.slot(source).map_or(0, Slot::hits)
    }

    /// Run the handler for `source`.  Returns false when the source has no
    /// handler; the caller then decides whether to mask or disable it.
    pub fn dispatch(&self, source: usize) -> bool {
        let Some(slot) = self.slots.get(source) else {
            return false;
        };
        let raw = slot.handler.load(Ordering::Acquire);
        if raw == 0 {
            return false;
        }
        slot.hits.fetch_add(1, Ordering::Relaxed);
        let handler: Handler = unsafe { core::mem::transmute::<usize, Handler>(raw) };
        handler(source);
        true
    }
}

impl<const N: usize> Default for Table<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static LAST: AtomicUsize = AtomicUsize::new(0);

    fn record(source: usize) {
        CALLS.fetch_add(1, Ordering::Relaxed);
        LAST.store(source, Ordering::Relaxed);
    }

    #[test]
    fn register_dispatch_and_unregister() {
        let table: Table<8> = Table::new();
        assert_eq!(table.register(3, record), Ok(()));
        assert!(table.slot(3).is_some());
        assert_eq!(table.slot(3).unwrap().handler(), Some(record as Handler));
        assert!(!table.enabled(3));

        assert_eq!(table.set_enabled(3, true), Ok(()));
        assert!(table.enabled(3));

        let before = CALLS.load(Ordering::Relaxed);
        assert!(table.dispatch(3));
        assert_eq!(CALLS.load(Ordering::Relaxed), before + 1);
        assert_eq!(LAST.load(Ordering::Relaxed), 3);
        assert_eq!(table.hits(3), 1);

        assert_eq!(table.unregister(3), Ok(()));
        assert_eq!(table.slot(3).unwrap().handler(), None);
        assert!(!table.enabled(3));
        assert!(!table.dispatch(3));
        assert_eq!(table.hits(3), 1);
    }

    #[test]
    fn duplicate_and_missing_handlers_are_rejected() {
        let table: Table<4> = Table::new();
        assert_eq!(table.register(1, record), Ok(()));
        assert_eq!(table.register(1, record), Err(IrqError::AlreadyRegistered));
        assert_eq!(table.unregister(2), Err(IrqError::NotRegistered));
        assert_eq!(table.unregister(1), Ok(()));
        assert_eq!(table.register(1, record), Ok(()));
    }

    #[test]
    fn out_of_range_sources_fail_closed() {
        let table: Table<4> = Table::new();
        assert_eq!(table.register(4, record), Err(IrqError::InvalidSource));
        assert_eq!(table.unregister(4), Err(IrqError::InvalidSource));
        assert_eq!(table.set_enabled(4, true), Err(IrqError::InvalidSource));
        assert!(!table.dispatch(4));
        assert_eq!(table.hits(4), 0);
    }
}
