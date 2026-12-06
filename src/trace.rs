//! Small in-kernel trace ring for protocol validation.
//!
//! Tracing is disabled unless the boot command line contains `canq.trace`.
//! The ring is bounded and lock-protected; events are emitted as
//! `TRACE <kind> <a> <b> <c>` lines so a host validator can replay the
//! ordering against the TLA+ invariants.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::IrqSpinLock;

const TRACE_MAX: usize = 32768;

pub const SD_PUBLISH: u8 = 1;
pub const SD_ACK: u8 = 2;
pub const SD_DONE: u8 = 3;
pub const TM_ARM: u8 = 10;
pub const TM_EXPIRE: u8 = 11;
pub const TM_CANCEL: u8 = 12;

#[derive(Clone, Copy)]
struct Event {
    kind: u8,
    a: u64,
    b: u64,
    c: u64,
}

const EMPTY: Event = Event {
    kind: 0,
    a: 0,
    b: 0,
    c: 0,
};

struct Ring {
    events: [Event; TRACE_MAX],
    len: usize,
    dropped: usize,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static RING: IrqSpinLock<Ring> = IrqSpinLock::new(Ring {
    events: [EMPTY; TRACE_MAX],
    len: 0,
    dropped: 0,
});

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Release);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

pub fn record(kind: u8, a: u64, b: u64, c: u64) {
    if !enabled() {
        return;
    }
    let mut ring = RING.lock();
    if ring.len == TRACE_MAX {
        ring.dropped += 1;
        return;
    }
    let index = ring.len;
    ring.events[index] = Event { kind, a, b, c };
    ring.len = index + 1;
}

/// Print the recorded events.  Called once after the self-test.
pub fn dump() {
    let mut ring = RING.lock();
    crate::println!("TRACE begin");
    let mut i = 0;
    while i < ring.len {
        let event = ring.events[i];
        crate::println!(
            "TRACE {} {} {} {}",
            event.kind,
            event.a,
            event.b,
            event.c
        );
        i += 1;
    }
    crate::println!("TRACE dropped {}", ring.dropped);
    crate::println!("TRACE end");
    ring.len = 0;
    ring.dropped = 0;
}
