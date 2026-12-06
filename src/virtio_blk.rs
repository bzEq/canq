//! Interrupt-driven legacy virtio-mmio block driver.
//!
//! QEMU's `virt` machine exposes eight legacy virtio-mmio transports at
//! `0x1000_1000`.  `-device virtio-blk-device` attaches the block device to
//! the last free slot.  Only a single request is kept in flight.  The PLIC
//! top half acknowledges the device and posts a semaphore; the submitting
//! task blocks until the used ring advances, while boot-time reads poll
//! because the scheduler is not running yet.

use core::sync::atomic::{fence, AtomicUsize, Ordering};

use crate::irq;
use crate::sem::Semaphore;
use crate::sync::{IrqSpinLock, Mutex};

const MAGIC: u32 = 0x7472_6976; // "virt"
const VERSION_LEGACY: u32 = 1;
const DEVICE_BLOCK: u32 = 2;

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

const FEATURE_RO: u32 = 1 << 5;

const QUEUE_SIZE: usize = 8;
const PAGE_SIZE: usize = 4096;
const SECTOR_SIZE: usize = 512;
const MAX_XFER: usize = PAGE_SIZE;

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;

const EIO: isize = -5;

#[repr(align(4096))]
struct AlignedPage<const N: usize>([u8; N]);

// Descriptor table + available ring in the first page, used ring in the
// second page.  QueueAlign is 4096, matching this layout.
static mut QUEUE: AlignedPage<{ 2 * PAGE_SIZE }> = AlignedPage([0; 2 * PAGE_SIZE]);
static mut REQUEST: AlignedPage<PAGE_SIZE> = AlignedPage([0; PAGE_SIZE]);
static mut DATA: AlignedPage<PAGE_SIZE> = AlignedPage([0; PAGE_SIZE]);

#[derive(Clone, Copy)]
struct Device {
    base: usize,
    capacity: u64,
}

static DEVICE: IrqSpinLock<Option<Device>> = IrqSpinLock::new(None);
/// Sleeping lock: a request may block until its completion interrupt.
static REQUEST_LOCK: Mutex<()> = Mutex::new(());
static BLK_WAKE: Semaphore = Semaphore::new(0);
static IRQ_BASE: AtomicUsize = AtomicUsize::new(0);
static IRQ_SOURCE: AtomicUsize = AtomicUsize::new(0);

fn reg_read32(base: usize, reg: usize) -> u32 {
    unsafe { ((base + reg) as *const u32).read_volatile() }
}

fn reg_write32(base: usize, reg: usize, value: u32) {
    unsafe { ((base + reg) as *mut u32).write_volatile(value) }
}

fn reg_read64(base: usize, reg: usize) -> u64 {
    let lo = reg_read32(base, reg) as u64;
    let hi = reg_read32(base, reg + 4) as u64;
    lo | (hi << 32)
}

fn status(base: usize) -> u32 {
    reg_read32(base, REG_STATUS)
}

fn set_status(base: usize, value: u32) {
    reg_write32(base, REG_STATUS, value);
}

/// PLIC source per legacy virtio-mmio slot: slot 0 is IRQ 1.
const fn slot_source(slot: usize) -> usize {
    slot + 1
}

/// PLIC top half: acknowledge the device and wake the waiting request.
///
/// The used ring is not touched here.  Acknowledging only in the top half
/// avoids losing a completion that arrives between the waiter's last
/// used-ring read and its acknowledgement.
fn blk_top_half(source: usize) {
    if IRQ_SOURCE.load(Ordering::Acquire) != source {
        return;
    }
    let base = IRQ_BASE.load(Ordering::Acquire);
    let isr = reg_read32(base, REG_INTERRUPT_STATUS);
    if isr != 0 {
        reg_write32(base, REG_INTERRUPT_ACK, isr);
        BLK_WAKE.post();
    }
}

/// Probe the virtio-mmio slots and initialize the first block device.
pub fn init() -> bool {
    if DEVICE.lock().is_some() {
        return true;
    }
    let mut slot = 0;
    while slot < MMIO_SLOTS {
        let base = MMIO_BASE + slot * MMIO_STRIDE;
        let source = slot_source(slot);
        slot += 1;
        if reg_read32(base, REG_MAGIC) != MAGIC
            || reg_read32(base, REG_VERSION) != VERSION_LEGACY
            || reg_read32(base, REG_DEVICE_ID) != DEVICE_BLOCK
        {
            continue;
        }

        // Reset and start the legacy driver handshake.
        set_status(base, 0);
        let mut spins = 0u32;
        while status(base) != 0 && spins < 1_000_000 {
            core::hint::spin_loop();
            spins += 1;
        }
        set_status(base, STATUS_ACK);
        set_status(base, STATUS_ACK | STATUS_DRIVER);

        reg_write32(base, REG_DEVICE_FEATURES_SEL, 0);
        let features = reg_read32(base, REG_DEVICE_FEATURES);
        if features & FEATURE_RO != 0 {
            crate::println!("[virtio-blk] slot {} is read-only; ignoring", slot - 1);
            set_status(base, 0);
            continue;
        }
        // No optional features are required by the request path.
        reg_write32(base, REG_DRIVER_FEATURES_SEL, 0);
        reg_write32(base, REG_DRIVER_FEATURES, 0);
        reg_write32(base, REG_DRIVER_FEATURES_SEL, 1);
        reg_write32(base, REG_DRIVER_FEATURES, 0);

        reg_write32(base, REG_QUEUE_SEL, 0);
        if reg_read32(base, REG_QUEUE_NUM_MAX) < QUEUE_SIZE as u32 {
            crate::println!("[virtio-blk] slot {}: queue too small", slot - 1);
            set_status(base, 0);
            continue;
        }
        reg_write32(base, REG_QUEUE_NUM, QUEUE_SIZE as u32);
        reg_write32(base, REG_GUEST_PAGE_SIZE, PAGE_SIZE as u32);
        reg_write32(base, REG_QUEUE_ALIGN, PAGE_SIZE as u32);

        unsafe {
            core::ptr::write_bytes(core::ptr::addr_of_mut!(QUEUE.0).cast::<u8>(), 0, 2 * PAGE_SIZE);
            core::ptr::write_bytes(core::ptr::addr_of_mut!(REQUEST.0).cast::<u8>(), 0, PAGE_SIZE);
            core::ptr::write_bytes(core::ptr::addr_of_mut!(DATA.0).cast::<u8>(), 0, PAGE_SIZE);
            let queue = core::ptr::addr_of_mut!(QUEUE.0) as usize;
            reg_write32(base, REG_QUEUE_PFN, (queue >> 12) as u32);
        }
        fence(Ordering::SeqCst);
        set_status(base, STATUS_ACK | STATUS_DRIVER | STATUS_DRIVER_OK);

        let capacity = reg_read64(base, REG_CONFIG);
        if capacity == 0 {
            crate::println!("[virtio-blk] slot {}: zero capacity", slot - 1);
            set_status(base, 0);
            continue;
        }
        IRQ_BASE.store(base, Ordering::Release);
        IRQ_SOURCE.store(source, Ordering::Release);
        // Publish the source mapping before the PLIC can deliver the first
        // interrupt on another hart.
        fence(Ordering::SeqCst);
        if irq::register(source, blk_top_half).is_err() {
            IRQ_SOURCE.store(0, Ordering::Release);
            crate::println!(
                "[virtio-blk] slot {}: PLIC source {} busy",
                slot - 1,
                source
            );
            set_status(base, 0);
            continue;
        }
        *DEVICE.lock() = Some(Device { base, capacity });
        irq::enable(source);
        crate::println!(
            "[virtio-blk] slot {}: {} sectors (PLIC source {})",
            slot - 1,
            capacity,
            source
        );
        return true;
    }
    false
}

pub fn present() -> bool {
    DEVICE.lock().is_some()
}

pub fn capacity_sectors() -> u64 {
    match *DEVICE.lock() {
        Some(device) => device.capacity,
        None => 0,
    }
}

fn write_desc(queue: *mut u8, index: usize, addr: usize, len: usize, flags: u16) {
    let desc = unsafe { queue.add(index * 16) };
    unsafe {
        (desc as *mut u64).write_volatile(addr as u64);
        (desc.add(8) as *mut u32).write_volatile(len as u32);
        (desc.add(12) as *mut u16).write_volatile(flags);
        (desc.add(14) as *mut u16).write_volatile(if flags & DESC_F_NEXT != 0 {
            (index + 1) as u16
        } else {
            0
        });
    }
}

fn submit(device: Device, write: bool, sector: u64, len: usize) -> Result<(), isize> {
    if len == 0 || len > MAX_XFER || !len.is_multiple_of(SECTOR_SIZE) {
        return Err(EIO);
    }
    if sector.saturating_add((len / SECTOR_SIZE) as u64) > device.capacity {
        return Err(EIO);
    }

    let request = unsafe { core::ptr::addr_of_mut!(REQUEST.0) as *mut u8 };
    let data = unsafe { core::ptr::addr_of_mut!(DATA.0) as *mut u8 };
    let queue = unsafe { core::ptr::addr_of_mut!(QUEUE.0) as *mut u8 };

    unsafe {
        (request as *mut u32).write_volatile(if write {
            VIRTIO_BLK_T_OUT
        } else {
            VIRTIO_BLK_T_IN
        });
        (request.add(4) as *mut u32).write_volatile(0);
        (request.add(8) as *mut u64).write_volatile(sector);
        request.add(16).write_volatile(0xff);
    }
    fence(Ordering::SeqCst);

    write_desc(queue, 0, request as usize, 16, DESC_F_NEXT);
    write_desc(
        queue,
        1,
        data as usize,
        len,
        DESC_F_NEXT | if write { 0 } else { DESC_F_WRITE },
    );
    write_desc(
        queue,
        2,
        request as usize + 16,
        1,
        DESC_F_WRITE,
    );

    let avail = unsafe { queue.add(QUEUE_SIZE * 16) };
    let avail_idx = unsafe { (avail.add(2) as *const u16).read_volatile() };
    unsafe {
        (avail.add(4 + (avail_idx as usize % QUEUE_SIZE) * 2) as *mut u16)
            .write_volatile(0);
    }
    fence(Ordering::SeqCst);
    unsafe { (avail.add(2) as *mut u16).write_volatile(avail_idx.wrapping_add(1)) };
    fence(Ordering::SeqCst);

    let used = unsafe { queue.add(PAGE_SIZE) };
    let before = unsafe { (used.add(2) as *const u16).read_volatile() };
    reg_write32(device.base, REG_QUEUE_NOTIFY, 0);

    let deadline = crate::trap::rdtime().saturating_add(20_000_000); // ~2 s
    loop {
        fence(Ordering::SeqCst);
        let after = unsafe { (used.add(2) as *const u16).read_volatile() };
        if after != before {
            break;
        }
        if crate::trap::rdtime() >= deadline {
            return Err(EIO);
        }
        if crate::sched::in_task() {
            // The top half acks the device and posts this semaphore.  The
            // deadline also covers a lost interrupt.
            BLK_WAKE.wait_until(deadline);
        } else {
            // /persist is loaded before the scheduler starts; there is no
            // task to block, so poll the used ring instead.
            core::hint::spin_loop();
        }
    }
    fence(Ordering::SeqCst);

    let status = unsafe { request.add(16).read_volatile() };
    if status != 0 {
        return Err(EIO);
    }
    Ok(())
}

/// Read `buf` starting at `sector`; len must be a multiple of 512 and at
/// most one page.
pub fn read(sector: u64, buf: &mut [u8]) -> Result<(), isize> {
    let device = match *DEVICE.lock() {
        Some(device) => device,
        None => return Err(EIO),
    };
    let _guard = REQUEST_LOCK.lock();
    submit(device, false, sector, buf.len())?;
    let data = unsafe { core::ptr::addr_of_mut!(DATA.0) as *const u8 };
    unsafe { core::ptr::copy_nonoverlapping(data, buf.as_mut_ptr(), buf.len()) };
    Ok(())
}

/// Write `buf` starting at `sector`; len must be a multiple of 512 and at
/// most one page.
pub fn write(sector: u64, buf: &[u8]) -> Result<(), isize> {
    let device = match *DEVICE.lock() {
        Some(device) => device,
        None => return Err(EIO),
    };
    let _guard = REQUEST_LOCK.lock();
    let len = buf.len();
    if len > MAX_XFER {
        return Err(EIO);
    }
    let data = unsafe { core::ptr::addr_of_mut!(DATA.0) as *mut u8 };
    unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), data, len) };
    submit(device, true, sector, len)
}
