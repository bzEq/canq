//! Interrupt-driven legacy virtio-mmio input devices.
//!
//! QEMU exposes keyboards and tablets as virtio-input devices (device id 18)
//! on separate virtio-mmio transports.  Each device uses one event queue with
//! eight small buffers.  The PLIC top half acknowledges the device and wakes
//! a high-priority input thread; the thread drains the used ring, copies
//! events into a software ring and re-arms the buffers immediately.

use core::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};

use crate::irq;
use crate::sched::PRIO_HIGH;
use crate::sem::Semaphore;
use crate::sync::IrqSpinLock;

const MAGIC: u32 = 0x7472_6976;
const VERSION_LEGACY: u32 = 1;
const DEVICE_INPUT: u32 = 18;
const MMIO_BASE: usize = 0x1000_1000;
const MMIO_STRIDE: usize = 0x1000;
const MMIO_SLOTS: usize = 8;

const REG_MAGIC: usize = 0x000;
const REG_VERSION: usize = 0x004;
const REG_DEVICE_ID: usize = 0x008;
const REG_DEVICE_FEATURES: usize = 0x010;
const REG_DEVICE_FEATURES_SEL: usize = 0x014;
const REG_DRIVER_FEATURES: usize = 0x020;
const REG_DRIVER_FEATURES_SEL: usize = 0x024;
const REG_GUEST_PAGE_SIZE: usize = 0x028;
const REG_QUEUE_SEL: usize = 0x030;
const REG_QUEUE_NUM_MAX: usize = 0x034;
const REG_QUEUE_NUM: usize = 0x038;
const REG_QUEUE_ALIGN: usize = 0x03c;
const REG_QUEUE_PFN: usize = 0x040;
const REG_QUEUE_NOTIFY: usize = 0x050;
const REG_INTERRUPT_STATUS: usize = 0x060;
const REG_INTERRUPT_ACK: usize = 0x064;
const REG_STATUS: usize = 0x070;
const REG_CONFIG: usize = 0x100;

const STATUS_ACK: u32 = 1;
const STATUS_DRIVER: u32 = 2;
const STATUS_DRIVER_OK: u32 = 4;

const QUEUE_SIZE: usize = 8;
const PAGE_SIZE: usize = 4096;
const EVENT_SIZE: usize = 8;
// The software ring absorbs bursts while Xorg is descheduled.  64 entries
// were exhausted by continuous pointer motion under emulation.
const RING_SIZE: usize = 256;
const MAX_DEVICES: usize = 2;
const DESC_F_WRITE: u16 = 2;

/// PLIC source per legacy virtio-mmio slot: slot 0 is IRQ 1.
const fn slot_source(slot: usize) -> usize {
    slot + 1
}

#[repr(align(4096))]
struct Aligned<const N: usize>([u8; N]);

static mut QUEUES: Aligned<{ MAX_DEVICES * 2 * PAGE_SIZE }> =
    Aligned([0; MAX_DEVICES * 2 * PAGE_SIZE]);
static mut EVENTS: Aligned<{ MAX_DEVICES * QUEUE_SIZE * EVENT_SIZE }> =
    Aligned([0; MAX_DEVICES * QUEUE_SIZE * EVENT_SIZE]);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Keyboard,
    Tablet,
    Other,
}

#[derive(Clone, Copy)]
struct Event {
    data: [u8; EVENT_SIZE],
}

const EMPTY_EVENT: Event = Event { data: [0; EVENT_SIZE] };

struct EventRing {
    events: [Event; RING_SIZE],
    head: usize,
    tail: usize,
    len: usize,
}

const EMPTY_RING: EventRing = EventRing {
    events: [EMPTY_EVENT; RING_SIZE],
    head: 0,
    tail: 0,
    len: 0,
};

struct DeviceState {
    base: usize,
    kind: Kind,
    avail_idx: u16,
    last_used: u16,
    ring: EventRing,
}

struct Input {
    devices: [Option<DeviceState>; MAX_DEVICES],
    /// Logical order: event0 prefers a keyboard, event1 the remaining device.
    order: [usize; MAX_DEVICES],
    count: usize,
}

static INPUT: IrqSpinLock<Input> = IrqSpinLock::new(Input {
    devices: [None, None],
    order: [usize::MAX; MAX_DEVICES],
    count: 0,
});

static INPUT_WAKE: Semaphore = Semaphore::new(0);
static INPUT_THREAD_STARTED: AtomicBool = AtomicBool::new(false);
static INPUT_DROPS: AtomicUsize = AtomicUsize::new(0);
static IRQ_BASES: [AtomicUsize; MAX_DEVICES] = [const { AtomicUsize::new(0) }; MAX_DEVICES];
static IRQ_SOURCES: [AtomicUsize; MAX_DEVICES] = [const { AtomicUsize::new(0) }; MAX_DEVICES];

fn reg_read32(base: usize, reg: usize) -> u32 {
    unsafe { ((base + reg) as *const u32).read_volatile() }
}

fn reg_write32(base: usize, reg: usize, value: u32) {
    unsafe { ((base + reg) as *mut u32).write_volatile(value) };
}

fn set_status(base: usize, value: u32) {
    reg_write32(base, REG_STATUS, value);
}

fn queue_base(index: usize) -> *mut u8 {
    unsafe {
        (core::ptr::addr_of_mut!(QUEUES.0) as *mut u8)
            .add(index * 2 * PAGE_SIZE)
    }
}

fn event_base(index: usize) -> *mut u8 {
    unsafe {
        (core::ptr::addr_of_mut!(EVENTS.0) as *mut u8)
            .add(index * QUEUE_SIZE * EVENT_SIZE)
    }
}

fn write_desc(queue: *mut u8, index: usize, addr: usize, len: usize, flags: u16) {
    let desc = unsafe { queue.add(index * 16) };
    unsafe {
        (desc as *mut u64).write_volatile(addr as u64);
        (desc.add(8) as *mut u32).write_volatile(len as u32);
        (desc.add(12) as *mut u16).write_volatile(flags);
        (desc.add(14) as *mut u16).write_volatile(0);
    }
}

fn config_name(base: usize) -> ([u8; 32], usize) {
    unsafe {
        ((base + REG_CONFIG as usize) as *mut u8).write_volatile(1); // ID_NAME
        ((base + REG_CONFIG as usize + 1) as *mut u8).write_volatile(0);
    }
    let size = unsafe { ((base + REG_CONFIG as usize + 2) as *const u8).read_volatile() } as usize;
    let n = core::cmp::min(size, 32);
    let mut name = [0u8; 32];
    let mut i = 0;
    while i < n {
        name[i] = unsafe {
            ((base + REG_CONFIG as usize + 8 + i) as *const u8).read_volatile()
        };
        i += 1;
    }
    (name, n)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

fn classify(name: &[u8], ordinal: usize) -> Kind {
    if contains(name, b"Tablet") {
        Kind::Tablet
    } else if contains(name, b"Keyboard") {
        Kind::Keyboard
    } else if ordinal == 0 {
        Kind::Keyboard
    } else {
        Kind::Tablet
    }
}

fn push_event(ring: &mut EventRing, event: Event) {
    if ring.len == RING_SIZE {
        let drops = INPUT_DROPS.fetch_add(1, Ordering::Relaxed) + 1;
        if drops.is_power_of_two() {
            crate::println!("[virtio-input] event ring full: dropped {drops}");
        }
        return;
    }
    let tail = ring.tail;
    ring.events[tail] = event;
    ring.tail = (tail + 1) % RING_SIZE;
    ring.len += 1;
}

fn poll_one(index: usize, device: &mut DeviceState) {
    let base = device.base;
    let queue = queue_base(index);
    let used = unsafe { queue.add(PAGE_SIZE) };
    let mut used_idx = unsafe { (used.add(2) as *const u16).read_volatile() };
    let events = event_base(index);
    let avail = unsafe { queue.add(QUEUE_SIZE * 16) };
    let mut need_notify = false;
    while device.last_used != used_idx {
        let slot = (device.last_used as usize) % QUEUE_SIZE;
        let elem = unsafe { used.add(4 + slot * 8) };
        let id = unsafe { (elem as *const u32).read_volatile() } as usize;
        let len = unsafe { (elem.add(4) as *const u32).read_volatile() } as usize;
        if id < QUEUE_SIZE {
            let mut data = [0u8; EVENT_SIZE];
            let n = core::cmp::min(len, EVENT_SIZE);
            unsafe {
                core::ptr::copy_nonoverlapping(events.add(id * EVENT_SIZE), data.as_mut_ptr(), n);
            }
            push_event(&mut device.ring, Event { data });
            let avail_idx = device.avail_idx;
            unsafe {
                (avail.add(4 + (avail_idx as usize % QUEUE_SIZE) * 2) as *mut u16)
                    .write_volatile(id as u16);
                fence(Ordering::SeqCst);
                (avail.add(2) as *mut u16).write_volatile(avail_idx.wrapping_add(1));
            }
            device.avail_idx = avail_idx.wrapping_add(1);
            need_notify = true;
        }
        device.last_used = device.last_used.wrapping_add(1);
        used_idx = unsafe { (used.add(2) as *const u16).read_volatile() };
    }
    if need_notify {
        fence(Ordering::SeqCst);
        reg_write32(base, REG_QUEUE_NOTIFY, 0);
    }
}

fn poll_locked(input: &mut Input) {
    let mut i = 0;
    while i < input.count {
        if let Some(device) = input.devices[i].as_mut() {
            poll_one(i, device);
        }
        i += 1;
    }
}

/// PLIC top half: acknowledge the device and wake the input thread.
///
/// The used ring is not touched here.  Acknowledging here (and never in the
/// thread) is important: if a completion arrives between the thread's last
/// used-ring read and its ISR acknowledgement, the next interrupt must still
/// post a wake.
fn input_top_half(source: usize) {
    let mut index = 0;
    while index < MAX_DEVICES {
        if IRQ_SOURCES[index].load(Ordering::Acquire) == source {
            let base = IRQ_BASES[index].load(Ordering::Acquire);
            let isr = reg_read32(base, REG_INTERRUPT_STATUS);
            if isr != 0 {
                reg_write32(base, REG_INTERRUPT_ACK, isr);
                INPUT_WAKE.post();
            }
            return;
        }
        index += 1;
    }
}

extern "C" fn input_thread(_arg: usize) {
    loop {
        INPUT_WAKE.wait();
        let mut input = INPUT.lock();
        poll_locked(&mut input);
    }
}

/// Probe and initialize up to two virtio input devices.
pub fn init() -> usize {
    let mut input = INPUT.lock();
    if input.count != 0 {
        return input.count;
    }
    let mut slot = 0;
    let mut found = 0usize;
    while slot < MMIO_SLOTS && found < MAX_DEVICES {
        let base = MMIO_BASE + slot * MMIO_STRIDE;
        let source = slot_source(slot);
        slot += 1;
        if reg_read32(base, REG_MAGIC) != MAGIC
            || reg_read32(base, REG_VERSION) != VERSION_LEGACY
            || reg_read32(base, REG_DEVICE_ID) != DEVICE_INPUT
        {
            continue;
        }
        let (name, name_len) = config_name(base);
        let kind = classify(&name[..name_len], found);

        set_status(base, 0);
        let mut spins = 0u32;
        while reg_read32(base, REG_STATUS) != 0 && spins < 1_000_000 {
            core::hint::spin_loop();
            spins += 1;
        }
        set_status(base, STATUS_ACK);
        set_status(base, STATUS_ACK | STATUS_DRIVER);
        reg_write32(base, REG_DEVICE_FEATURES_SEL, 0);
        let _ = reg_read32(base, REG_DEVICE_FEATURES);
        reg_write32(base, REG_DRIVER_FEATURES_SEL, 0);
        reg_write32(base, REG_DRIVER_FEATURES, 0);
        reg_write32(base, REG_DRIVER_FEATURES_SEL, 1);
        reg_write32(base, REG_DRIVER_FEATURES, 0);

        reg_write32(base, REG_QUEUE_SEL, 0);
        if reg_read32(base, REG_QUEUE_NUM_MAX) < QUEUE_SIZE as u32 {
            set_status(base, 0);
            continue;
        }
        reg_write32(base, REG_QUEUE_NUM, QUEUE_SIZE as u32);
        reg_write32(base, REG_GUEST_PAGE_SIZE, PAGE_SIZE as u32);
        reg_write32(base, REG_QUEUE_ALIGN, PAGE_SIZE as u32);
        let queue = queue_base(found);
        let events = event_base(found);
        unsafe {
            core::ptr::write_bytes(queue, 0, 2 * PAGE_SIZE);
            core::ptr::write_bytes(events, 0, QUEUE_SIZE * EVENT_SIZE);
        }
        reg_write32(base, REG_QUEUE_PFN, (queue as usize >> 12) as u32);
        let mut i = 0;
        while i < QUEUE_SIZE {
            write_desc(
                queue,
                i,
                unsafe { events.add(i * EVENT_SIZE) } as usize,
                EVENT_SIZE,
                DESC_F_WRITE,
            );
            i += 1;
        }
        let avail = unsafe { queue.add(QUEUE_SIZE * 16) };
        unsafe {
            (avail.add(2) as *mut u16).write_volatile(QUEUE_SIZE as u16);
        }
        let mut i = 0;
        while i < QUEUE_SIZE {
            unsafe {
                (avail.add(4 + i * 2) as *mut u16).write_volatile(i as u16);
            }
            i += 1;
        }
        fence(Ordering::SeqCst);
        set_status(base, STATUS_ACK | STATUS_DRIVER | STATUS_DRIVER_OK);
        reg_write32(base, REG_QUEUE_NOTIFY, 0);

        IRQ_BASES[found].store(base, Ordering::Release);
        IRQ_SOURCES[found].store(source, Ordering::Release);
        // Publish the source mapping before the PLIC can deliver the first
        // interrupt on another hart.
        fence(Ordering::SeqCst);
        if irq::register(source, input_top_half).is_err() {
            IRQ_SOURCES[found].store(0, Ordering::Release);
            crate::println!("[virtio-input] slot {}: PLIC source {} busy", slot - 1, source);
            set_status(base, 0);
            continue;
        }
        input.devices[found] = Some(DeviceState {
            base,
            kind,
            avail_idx: QUEUE_SIZE as u16,
            last_used: 0,
            ring: EMPTY_RING,
        });
        irq::enable(source);
        crate::println!(
            "[virtio-input] {}: {} (PLIC source {})",
            found,
            match kind {
                Kind::Keyboard => "keyboard",
                Kind::Tablet => "tablet",
                Kind::Other => "other",
            },
            source
        );
        found += 1;
    }
    input.count = found;
    let mut keyboard = None;
    let mut other = None;
    let mut i = 0;
    while i < found {
        let kind = input.devices[i].as_ref().map_or(Kind::Other, |device| device.kind);
        if kind == Kind::Keyboard && keyboard.is_none() {
            keyboard = Some(i);
        } else if other.is_none() {
            other = Some(i);
        }
        i += 1;
    }
    if let Some(index) = keyboard {
        input.order[0] = index;
        input.order[1] = other.unwrap_or(usize::MAX);
    } else if found != 0 {
        input.order[0] = 0;
        input.order[1] = if found > 1 { 1 } else { usize::MAX };
    }
    if found != 0 && !INPUT_THREAD_STARTED.swap(true, Ordering::AcqRel) {
        crate::sched::spawn_on(0, "input-rx", input_thread, 0, PRIO_HIGH);
    }
    found
}

fn physical(input: &Input, index: usize) -> Option<usize> {
    let physical = *input.order.get(index)?;
    if physical >= input.count {
        return None;
    }
    Some(physical)
}

pub fn kind(index: usize) -> Kind {
    let input = INPUT.lock();
    let Some(physical) = physical(&input, index) else {
        return Kind::Other;
    };
    input.devices[physical]
        .as_ref()
        .map_or(Kind::Other, |device| device.kind)
}

pub fn name(index: usize) -> &'static [u8] {
    match kind(index) {
        Kind::Keyboard => b"QEMU Virtio Keyboard",
        Kind::Tablet => b"QEMU Virtio Tablet",
        Kind::Other => b"QEMU Virtio Input",
    }
}

/// True when at least one event is queued for `index`.
pub fn has_event(index: usize) -> bool {
    let input = INPUT.lock();
    let Some(physical) = physical(&input, index) else {
        return false;
    };
    input.devices[physical]
        .as_ref()
        .is_some_and(|device| device.ring.len != 0)
}

/// Pop one raw 8-byte virtio input event.
pub fn read_raw(index: usize, out: &mut [u8; EVENT_SIZE]) -> Option<()> {
    let mut input = INPUT.lock();
    let physical = physical(&input, index)?;
    let device = input.devices.get_mut(physical)?.as_mut()?;
    if device.ring.len == 0 {
        return None;
    }
    *out = device.ring.events[device.ring.head].data;
    device.ring.head = (device.ring.head + 1) % RING_SIZE;
    device.ring.len -= 1;
    Some(())
}
