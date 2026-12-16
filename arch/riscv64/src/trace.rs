//! Low-overhead in-kernel tracing.
//!
//! This is the P0 tracing layer described in `docs/trace.md`: per-CPU
//! binary rings with a 16-byte event header, a small boot-stage ring, a
//! probe descriptor table, and a text compatibility dump for
//! `scripts/trace-smoke.py`.  Binary transport, per-probe filters and
//! aggregations are follow-up work.
//!
//! The legacy protocol events (`SD_*`, `TM_*`) keep their IDs and text
//! format.  New probes are recorded only when the all-probes switch is
//! enabled, so the validated trace-smoke window is not perturbed by the
//! additional events.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::cpu::{self, MAX_CPUS};
use crate::sync::IrqSpinLock;

const EVENTS_PER_CPU: usize = 32768;
const BOOT_EVENTS: usize = 64;
const LEGACY_MAX: u16 = 12;
const PAYLOAD_LEN: u16 = 24;

// Protocol-validation events.  Do not renumber: scripts/trace-smoke.py
// depends on these IDs and their argument order.
pub const SD_PUBLISH: u16 = 1;
pub const SD_ACK: u16 = 2;
pub const SD_DONE: u16 = 3;
pub const TM_ARM: u16 = 10;
pub const TM_EXPIRE: u16 = 11;
pub const TM_CANCEL: u16 = 12;

// P0 probes.  New IDs live above the legacy range.
pub const SCHED_SWITCH: u16 = 64;
pub const SCHED_WAKEUP: u16 = 65;
pub const MM_COW: u16 = 128;
pub const SYSCALL_ENTER: u16 = 192;

// Boot-stage markers, recorded in a separate small ring before the normal
// per-CPU rings can be used.  The ids come from the shared boot contract.
use canq_common::boot::BootStage;

pub const BOOT_START: u16 = BootStage::Early as u16;
pub const BOOT_FRAMES: u16 = BootStage::Memory as u16;
pub const BOOT_PAGING: u16 = BootStage::Paging as u16;
pub const BOOT_IRQ: u16 = BootStage::Irq as u16;
pub const BOOT_DEVICES: u16 = BootStage::Devices as u16;
pub const BOOT_SMP: u16 = BootStage::Smp as u16;
pub const BOOT_SCHEDULER: u16 = BootStage::Scheduler as u16;

/// Event payload layout for the P0 probes: three u64 words.
#[repr(C)]
#[derive(Clone, Copy)]
struct Event {
    timestamp: u64,
    probe: u16,
    cpu: u16,
    flags: u16,
    len: u16,
    a: u64,
    b: u64,
    c: u64,
}

const EMPTY_EVENT: Event = Event {
    timestamp: 0,
    probe: 0,
    cpu: 0,
    flags: 0,
    len: 0,
    a: 0,
    b: 0,
    c: 0,
};

struct Ring {
    events: [Event; EVENTS_PER_CPU],
    len: usize,
    dropped: u64,
}

impl Ring {
    const fn new() -> Self {
        Self {
            events: [EMPTY_EVENT; EVENTS_PER_CPU],
            len: 0,
            dropped: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BootEvent {
    stage: u16,
    a: u64,
    b: u64,
}

const EMPTY_BOOT_EVENT: BootEvent = BootEvent {
    stage: 0,
    a: 0,
    b: 0,
};

struct BootRing {
    events: [BootEvent; BOOT_EVENTS],
    len: usize,
    dropped: u64,
}

impl BootRing {
    const fn new() -> Self {
        Self {
            events: [EMPTY_BOOT_EVENT; BOOT_EVENTS],
            len: 0,
            dropped: 0,
        }
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Record new probes as well as the legacy protocol events.  This is off by
/// default so `canq.trace` keeps the exact validated event set.
static ALL_PROBES: AtomicBool = AtomicBool::new(false);

static RINGS: [IrqSpinLock<Ring>; MAX_CPUS] =
    [const { IrqSpinLock::new(Ring::new()) }; MAX_CPUS];
static BOOT_RING: IrqSpinLock<BootRing> = IrqSpinLock::new(BootRing::new());

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Release);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

pub fn set_all_probes(enabled: bool) {
    ALL_PROBES.store(enabled, Ordering::Release);
}

#[inline]
fn probe_enabled(probe: u16) -> bool {
    probe <= LEGACY_MAX || ALL_PROBES.load(Ordering::Relaxed)
}

/// Record one event on the current CPU.
pub fn record(probe: u16, a: u64, b: u64, c: u64) {
    if !enabled() || !probe_enabled(probe) {
        return;
    }
    let cpu = cpu::this_cpu().id as usize;
    if cpu >= MAX_CPUS {
        return;
    }
    let timestamp = crate::trap::rdtime();
    let mut ring = RINGS[cpu].lock();
    if ring.len == EVENTS_PER_CPU {
        ring.dropped += 1;
        return;
    }
    let index = ring.len;
    ring.events[index] = Event {
        timestamp,
        probe,
        cpu: cpu as u16,
        flags: 0,
        len: PAYLOAD_LEN,
        a,
        b,
        c,
    };
    ring.len = index + 1;
}

/// Record a boot-stage marker.  This uses a separate ring because it is
/// called after tracing is enabled but before/while the per-CPU state is
/// being brought up.
pub fn boot(stage: u16, a: u64, b: u64) {
    if !enabled() {
        return;
    }
    let mut ring = BOOT_RING.lock();
    if ring.len == BOOT_EVENTS {
        ring.dropped += 1;
        return;
    }
    let index = ring.len;
    ring.events[index] = BootEvent { stage, a, b };
    ring.len = index + 1;
}

/// Print the compatibility text stream.  Called once at the end of the boot
/// self-test when `canq.trace` is present.
pub fn dump() {
    // Freeze the rings first; a CPU that passed the enabled check may still
    // hold a ring lock, but no new event can enter after this point.
    ENABLED.store(false, Ordering::Release);

    crate::println!("TRACE begin");

    let boot_dropped;
    {
        let mut boot = BOOT_RING.lock();
        let mut i = 0;
        while i < boot.len {
            let event = boot.events[i];
            crate::println!("TRACE boot {} {} {}", event.stage, event.a, event.b);
            i += 1;
        }
        boot_dropped = boot.dropped;
        boot.len = 0;
        boot.dropped = 0;
    }

    let mut indices = [0usize; MAX_CPUS];
    let mut dropped = boot_dropped;
    let mut cpu = 0;
    while cpu < MAX_CPUS {
        let ring = RINGS[cpu].lock();
        dropped += ring.dropped;
        cpu += 1;
    }

    loop {
        let mut best_cpu = MAX_CPUS;
        let mut best = EMPTY_EVENT;
        let mut c = 0;
        while c < MAX_CPUS {
            let ring = RINGS[c].lock();
            if indices[c] < ring.len {
                let event = ring.events[indices[c]];
                if best_cpu == MAX_CPUS
                    || (event.timestamp, event.probe, event.cpu)
                        < (best.timestamp, best.probe, best.cpu)
                {
                    best_cpu = c;
                    best = event;
                }
            }
            c += 1;
        }
        if best_cpu == MAX_CPUS {
            break;
        }
        indices[best_cpu] += 1;
        debug_assert_eq!(best.len, PAYLOAD_LEN);
        debug_assert_eq!(best.flags, 0);
        if best.probe <= LEGACY_MAX {
            crate::println!(
                "TRACE {} {} {} {}",
                best.probe,
                best.a,
                best.b,
                best.c
            );
        }
    }

    let mut c = 0;
    while c < MAX_CPUS {
        let mut ring = RINGS[c].lock();
        ring.len = 0;
        ring.dropped = 0;
        c += 1;
    }
    crate::println!("TRACE dropped {}", dropped);
    crate::println!("TRACE end");
}

/// Probe metadata for the runtime consumer.  The binary transport is not
/// implemented yet; this table is the stable source for names and argument
/// schemas.
#[allow(dead_code)]
#[derive(Clone, Copy)]
pub struct ProbeDesc {
    pub id: u16,
    pub provider: &'static str,
    pub name: &'static str,
    pub args: &'static [&'static str],
}

#[allow(dead_code)]
pub static PROBES: &[ProbeDesc] = &[
    ProbeDesc {
        id: SD_PUBLISH,
        provider: "paging",
        name: "shootdown_publish",
        args: &["slot", "generation", "mask"],
    },
    ProbeDesc {
        id: SD_ACK,
        provider: "paging",
        name: "shootdown_ack",
        args: &["slot", "cpu", "generation"],
    },
    ProbeDesc {
        id: SD_DONE,
        provider: "paging",
        name: "shootdown_done",
        args: &["slot", "generation"],
    },
    ProbeDesc {
        id: TM_ARM,
        provider: "timer",
        name: "arm",
        args: &["task", "deadline"],
    },
    ProbeDesc {
        id: TM_EXPIRE,
        provider: "timer",
        name: "expire",
        args: &["task", "deadline", "now"],
    },
    ProbeDesc {
        id: TM_CANCEL,
        provider: "timer",
        name: "cancel",
        args: &["task", "deadline"],
    },
    ProbeDesc {
        id: SCHED_SWITCH,
        provider: "sched",
        name: "switch",
        args: &["prev", "next", "cpu"],
    },
    ProbeDesc {
        id: SCHED_WAKEUP,
        provider: "sched",
        name: "wakeup",
        args: &["task", "cpu"],
    },
    ProbeDesc {
        id: MM_COW,
        provider: "mm",
        name: "cow",
        args: &["va", "old_pa", "new_pa"],
    },
    ProbeDesc {
        id: SYSCALL_ENTER,
        provider: "syscall",
        name: "enter",
        args: &["nr", "arg0"],
    },
];

#[allow(dead_code)]
pub fn probe_count() -> usize {
    PROBES.len()
}
