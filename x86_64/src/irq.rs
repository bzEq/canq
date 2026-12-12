//! Vector-indexed IRQ handler table.
//!
//! External interrupts routed through the IOAPIC (PIT, keyboard, mouse, and
//! later PCI devices) share the same registry and dispatch rules as the
//! RISC-V PLIC top halves.  The LAPIC timer and IPI vectors keep their
//! dedicated scheduler paths in `idt`.

use core::sync::atomic::{AtomicUsize, Ordering};

use canq_common::irq::{Handler, IrqError, Table};

pub const VECTORS: usize = 256;

/// External interrupt vector used by virtio-blk.  `idt::init` installs its
/// gate; the IOAPIC routes the device's INTx line here.
pub const VIRTIO_VECTOR: usize = 0x50;

static TABLE: Table<VECTORS> = Table::new();

pub fn register(vector: usize, handler: Handler) -> Result<(), IrqError> {
    if vector < 32 {
        return Err(IrqError::InvalidSource);
    }
    TABLE.register(vector, handler)
}

pub fn unregister(vector: usize) -> Result<(), IrqError> {
    if vector < 32 {
        return Err(IrqError::InvalidSource);
    }
    TABLE.unregister(vector)
}

pub fn dispatch(vector: usize) -> bool {
    TABLE.dispatch(vector)
}

pub fn hits(vector: usize) -> u64 {
    TABLE.hits(vector)
}

fn keyboard_top(_vector: usize) {
    crate::ps2::keyboard_irq();
}

fn mouse_top(_vector: usize) {
    crate::ps2::mouse_irq();
}

/// Register the handlers for the IOAPIC lines routed in `main`.
pub fn init() {
    let _ = register(34, keyboard_top);
    let _ = register(35, mouse_top);
}

/// Exercise registration, dispatch, counters and unregistration without
/// touching a routed vector.
pub fn self_test() {
    const TEST_VECTOR: usize = 0x40;
    static HIT: AtomicUsize = AtomicUsize::new(0);

    fn dummy(vector: usize) {
        HIT.store(vector, Ordering::Relaxed);
    }

    assert!(register(TEST_VECTOR, dummy).is_ok());
    assert!(dispatch(TEST_VECTOR));
    assert_eq!(hits(TEST_VECTOR), 1);
    assert_eq!(HIT.load(Ordering::Relaxed), TEST_VECTOR);
    assert!(unregister(TEST_VECTOR).is_ok());
    assert!(!dispatch(TEST_VECTOR));
    crate::println!("canq-x86: irq table ok");
}
