//! Interrupt-source registry for top-half handlers.
//!
//! Drivers register a short handler for a hardware interrupt source; the
//! trap handler calls [`dispatch`] with the source number. The handler runs
//! in interrupt context (IRQs disabled) and should only clear the device,
//! latch state, and wake the corresponding async bottom half.
//!
//! [`raise`] is a software trigger used by tests and by platforms without an
//! external interrupt controller. It runs the handler with IRQs disabled, so
//! the handler sees the same context as a real top half.

use crate::cpu::{irq_restore, irq_save};
use crate::sync::IrqSpinLock;

pub type Handler = fn();

const MAX_HANDLERS: usize = 16;

#[derive(Clone, Copy)]
struct Entry {
    source: usize,
    handler: Handler,
}

const EMPTY: Option<Entry> = None;

struct Registry {
    entries: [Option<Entry>; MAX_HANDLERS],
}

static REGISTRY: IrqSpinLock<Registry> = IrqSpinLock::new(Registry {
    entries: [EMPTY; MAX_HANDLERS],
});

#[derive(Debug, PartialEq, Eq)]
pub enum RegisterError {
    TableFull,
    AlreadyRegistered,
}

/// Register `handler` for `source`. Intended for boot-time driver setup.
pub fn register(source: usize, handler: Handler) -> Result<(), RegisterError> {
    let mut reg = REGISTRY.lock();
    if reg.entries.iter().flatten().any(|e| e.source == source) {
        return Err(RegisterError::AlreadyRegistered);
    }
    for slot in &mut reg.entries {
        if slot.is_none() {
            *slot = Some(Entry { source, handler });
            return Ok(());
        }
    }
    Err(RegisterError::TableFull)
}

/// Run the handler registered for `source`. Returns false when no handler
/// exists. Must be called with IRQs disabled (trap or [`raise`] context).
pub fn dispatch(source: usize) -> bool {
    let handler = {
        let reg = REGISTRY.lock();
        reg.entries
            .iter()
            .flatten()
            .find(|e| e.source == source)
            .map(|e| e.handler)
    };
    if let Some(h) = handler {
        h();
        true
    } else {
        false
    }
}

/// Software-trigger `source` in interrupt-like context.
pub fn raise(source: usize) {
    let flags = irq_save();
    let _ = dispatch(source);
    irq_restore(flags);
}

/// Enable a real hardware source on this core, where the platform supports
/// it. The driver decides when its device is ready for interrupts.
pub fn enable(source: usize) {
    #[cfg(rp2350)]
    crate::board::irq_enable(source);
    #[cfg(not(rp2350))]
    let _ = source;
}
