//! Legacy virtio-blk over PCI for the x86_64 q35 machine.
//!
//! QEMU exposes a transitional `virtio-blk-pci` device (1af4:1001) with the
//! legacy I/O BAR.  One request is kept in flight.  After boot the completion
//! arrives on the device's INTx line, routed through the IOAPIC and the
//! shared IRQ table; the waiter blocks on the scheduler epoch.  Before the
//! scheduler starts the driver polls the used ring.

use core::sync::atomic::{fence, AtomicBool, AtomicU32, Ordering};

use canq_common::virtio;

use crate::sync::{IrqSpinLock, SyncUnsafeCell};

const PCI_CONFIG_ADDRESS: u16 = 0x0cf8;
const PCI_CONFIG_DATA: u16 = 0x0cfc;

const VIRTIO_VENDOR: u16 = 0x1af4;
const VIRTIO_BLK_LEGACY: u16 = 0x1001;

const REG_HOST_FEATURES: u16 = 0x00;
const REG_GUEST_FEATURES: u16 = 0x04;
const REG_QUEUE_PFN: u16 = 0x08;
const REG_QUEUE_SIZE: u16 = 0x0c;
const REG_QUEUE_SELECT: u16 = 0x0e;
const REG_QUEUE_NOTIFY: u16 = 0x10;
const REG_STATUS: u16 = 0x12;
const REG_ISR: u16 = 0x13;
const REG_CONFIG: u16 = 0x14;

const STATUS_ACK: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;

const PAGE_SIZE: usize = 4096;
const SECTOR_SIZE: usize = 512;
const QUEUE_PAGES: usize = 8;
const MAX_QUEUE: usize = 1024;
const MAX_XFER: usize = 4096;
const BOOT_COUNTER_MAGIC: &[u8; 8] = b"CANQBLK1";

#[repr(C, align(4096))]
struct Aligned<const N: usize>([u8; N]);

static QUEUE: SyncUnsafeCell<Aligned<{ PAGE_SIZE * QUEUE_PAGES }>> =
    SyncUnsafeCell::new(Aligned([0; PAGE_SIZE * QUEUE_PAGES]));
static REQUEST: SyncUnsafeCell<Aligned<PAGE_SIZE>> = SyncUnsafeCell::new(Aligned([0; PAGE_SIZE]));
static DATA: SyncUnsafeCell<Aligned<PAGE_SIZE>> = SyncUnsafeCell::new(Aligned([0; PAGE_SIZE]));

#[derive(Clone, Copy)]
struct Device {
    location: (u8, u8, u8),
    io: u16,
    capacity: u64,
    queue_size: u16,
    irq_line: u8,
}

static DEVICE: IrqSpinLock<Option<Device>> = IrqSpinLock::new(None);
static REQUEST_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
static IRQ_IO: AtomicU32 = AtomicU32::new(0);
static IRQ_ENABLED: AtomicBool = AtomicBool::new(false);
static IRQ_SEEN: AtomicBool = AtomicBool::new(false);
static IRQ_REPORTED: AtomicBool = AtomicBool::new(false);

fn pci_read32(bus: u8, device: u8, function: u8, offset: u8) -> u32 {
    let address = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((device as u32) << 11)
        | ((function as u32) << 8)
        | (offset as u32 & 0xfc);
    unsafe {
        crate::cpu::outl(PCI_CONFIG_ADDRESS, address);
        crate::cpu::inl(PCI_CONFIG_DATA)
    }
}

fn pci_write32(bus: u8, device: u8, function: u8, offset: u8, value: u32) {
    let address = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((device as u32) << 11)
        | ((function as u32) << 8)
        | (offset as u32 & 0xfc);
    unsafe {
        crate::cpu::outl(PCI_CONFIG_ADDRESS, address);
        crate::cpu::outl(PCI_CONFIG_DATA, value);
    }
}

fn find_device() -> Option<(u8, u8, u8)> {
    for bus in 0..=255u8 {
        for device in 0..32u8 {
            for function in 0..8u8 {
                let id = pci_read32(bus, device, function, 0);
                if id as u16 == VIRTIO_VENDOR && (id >> 16) as u16 == VIRTIO_BLK_LEGACY {
                    return Some((bus, device, function));
                }
            }
        }
    }
    None
}

fn phys(va: *const u8) -> Option<u64> {
    crate::virt_to_phys(va as u64)
}

fn configure(location: (u8, u8, u8)) -> Option<Device> {
    let (bus, device, function) = location;
    let command = pci_read32(bus, device, function, 0x04);
    pci_write32(bus, device, function, 0x04, command | 0x7);

    let bar0 = pci_read32(bus, device, function, 0x10);
    if bar0 & 1 == 0 {
        return None;
    }
    let io = (bar0 & !0x3) as u16;
    if io == 0 {
        return None;
    }

    unsafe {
        crate::cpu::outb(io + REG_STATUS, 0);
        crate::cpu::outb(io + REG_STATUS, STATUS_ACK | STATUS_DRIVER);
    }
    let _features = unsafe { crate::cpu::inl(io + REG_HOST_FEATURES) };
    unsafe {
        crate::cpu::outl(io + REG_GUEST_FEATURES, 0);
        crate::cpu::outw(io + REG_QUEUE_SELECT, 0);
    }
    let queue_size = unsafe { crate::cpu::inw(io + REG_QUEUE_SIZE) };
    if queue_size < 3 || queue_size as usize > MAX_QUEUE {
        return None;
    }

    let queue = QUEUE.get().cast::<u8>();
    unsafe {
        core::ptr::write_bytes(queue, 0, PAGE_SIZE * QUEUE_PAGES);
    }
    let queue_phys = phys(queue)?;
    if queue_phys & (PAGE_SIZE as u64 - 1) != 0 {
        return None;
    }
    unsafe {
        crate::cpu::outl(io + REG_QUEUE_PFN, (queue_phys >> 12) as u32);
        crate::cpu::outb(io + REG_STATUS, STATUS_ACK | STATUS_DRIVER | STATUS_DRIVER_OK);
    }

    let capacity = unsafe {
        crate::cpu::inl(io + REG_CONFIG) as u64
            | ((crate::cpu::inl(io + REG_CONFIG + 4) as u64) << 32)
    };
    let irq_line = (pci_read32(bus, device, function, 0x3c) & 0xff) as u8;
    Some(Device {
        location,
        io,
        capacity,
        queue_size,
        irq_line,
    })
}

fn desc_ptr() -> *mut u8 {
    QUEUE.get().cast::<u8>()
}

/// Disable INTx on every other function sharing `line`.  q35 puts the
/// onboard e1000 on the same PIRQ as the virtio device; leaving its INTx
/// enabled would keep the level-triggered line asserted after our EOI.
fn quiesce_sharers(line: u8, own: (u8, u8, u8)) -> usize {
    let mut count = 0usize;
    for device in 0..32u8 {
        for function in 0..8u8 {
            let location = (0, device, function);
            if location == own {
                continue;
            }
            let id = pci_read32(0, device, function, 0);
            if id == 0xffff_ffff {
                continue;
            }
            if (pci_read32(0, device, function, 0x3c) & 0xff) as u8 != line {
                continue;
            }
            let command = pci_read32(0, device, function, 0x04);
            pci_write32(0, device, function, 0x04, command | (1 << 10));
            count += 1;
        }
    }
    count
}

fn submit(device: &Device, write: bool, sector: u64, len: usize, data: &mut [u8]) -> bool {
    if len == 0 || len > MAX_XFER || len > data.len() {
        return false;
    }
    let request = REQUEST.get().cast::<u8>();
    let data_page = DATA.get().cast::<u8>();
    let queue = desc_ptr();
    let (Some(request_phys), Some(data_phys)) = (phys(request), phys(data_page)) else {
        return false;
    };

    let queue_size = device.queue_size as usize;

    unsafe {
        core::ptr::write_bytes(request, 0, 64);
        virtio::write_blk_request(request, write, sector);
        if write {
            core::ptr::copy_nonoverlapping(data.as_ptr(), data_page, len);
        }

        virtio::write_desc(queue, 0, request_phys, 16, virtio::DESC_F_NEXT, 1);
        virtio::write_desc(
            queue,
            1,
            data_phys,
            len as u32,
            virtio::DESC_F_NEXT | if write { 0 } else { virtio::DESC_F_WRITE },
            2,
        );
        virtio::write_desc(queue, 2, request_phys + 16, 1, virtio::DESC_F_WRITE, 0);
        virtio::push_available(queue, queue_size, 0);
        crate::cpu::outw(device.io + REG_QUEUE_NOTIFY, 0);

        let before = virtio::used_index(queue, queue_size, PAGE_SIZE);
        if IRQ_ENABLED.load(Ordering::Acquire) && crate::task::current_pid() != 0 {
            let deadline = crate::apic::pit_ticks().saturating_add(200);
            loop {
                fence(Ordering::SeqCst);
                if virtio::used_index(queue, queue_size, PAGE_SIZE) != before {
                    break;
                }
                if crate::apic::pit_ticks() >= deadline {
                    crate::println!("canq-x86: virtio-blk request timed out");
                    return false;
                }
                let epoch = crate::task::wait_epoch();
                if virtio::used_index(queue, queue_size, PAGE_SIZE) != before {
                    break;
                }
                crate::task::block_current_wait(epoch, deadline);
            }
        } else {
            let mut spins = 0u64;
            while virtio::used_index(queue, queue_size, PAGE_SIZE) == before {
                core::hint::spin_loop();
                spins += 1;
                if spins > 200_000_000 {
                    crate::println!("canq-x86: virtio-blk request timed out");
                    return false;
                }
            }
        }
        let _isr = crate::cpu::inb(device.io + REG_ISR);
        if IRQ_SEEN.load(Ordering::Acquire) && !IRQ_REPORTED.swap(true, Ordering::AcqRel) {
            crate::println!("canq-x86: virtio-blk irq ok");
        }
        let status = virtio::blk_status(request);
        if status != 0 {
            crate::println!("canq-x86: virtio-blk request status={status}");
            return false;
        }
        if !write {
            core::ptr::copy_nonoverlapping(data_page, data.as_mut_ptr(), len);
        }
    }
    true
}

fn blk_top_half(_vector: usize) {
    let io = IRQ_IO.load(Ordering::Acquire);
    if io != 0 {
        let _ = unsafe { crate::cpu::inb(io as u16 + REG_ISR) };
    }
    IRQ_SEEN.store(true, Ordering::Release);
    crate::task::notify();
}

/// Route the device's INTx line through the IOAPIC and register the top
/// half.  Returns false when the firmware left no interrupt line; the driver
/// then keeps polling.
pub fn enable_irq(ioapic_base: u64, lapic_id: u32) -> bool {
    if IRQ_ENABLED.load(Ordering::Acquire) {
        return true;
    }
    let Some(device) = *DEVICE.lock() else {
        return false;
    };
    if device.irq_line == 0 || device.irq_line == 0xff {
        return false;
    }
    if crate::irq::register(crate::irq::VIRTIO_VECTOR, blk_top_half).is_err() {
        return false;
    }
    let sharers = quiesce_sharers(device.irq_line, device.location);
    IRQ_IO.store(device.io as u32, Ordering::Release);
    let _ = unsafe { crate::cpu::inb(device.io + REG_ISR) };
    unsafe {
        crate::ioapic::route_irq_level(
            ioapic_base,
            device.irq_line,
            crate::irq::VIRTIO_VECTOR as u8,
            lapic_id,
        );
    }
    IRQ_ENABLED.store(true, Ordering::Release);
    crate::println!(
        "canq-x86: virtio-blk irq vector={} line={} sharers={}",
        crate::irq::VIRTIO_VECTOR,
        device.irq_line,
        sharers
    );
    true
}

/// Probe and initialize the first transitional virtio-blk PCI device.
pub fn init() -> bool {
    if DEVICE.lock().is_some() {
        return true;
    }
    let Some(location) = find_device() else {
        crate::println!("canq-x86: virtio-blk PCI device not found");
        return false;
    };
    let Some(device) = configure(location) else {
        crate::println!("canq-x86: virtio-blk configure failed at {:?}", location);
        return false;
    };
    *DEVICE.lock() = Some(device);
    true
}

pub fn present() -> bool {
    DEVICE.lock().is_some()
}

pub fn capacity_sectors() -> u64 {
    DEVICE.lock().map_or(0, |device| device.capacity)
}

pub fn read_sector(sector: u64, buf: &mut [u8]) -> Result<(), isize> {
    if buf.len() != SECTOR_SIZE {
        return Err(-22);
    }
    let _guard = REQUEST_LOCK.lock();
    let device = match *DEVICE.lock() {
        Some(device) => device,
        None => return Err(-5),
    };
    if sector >= device.capacity || !submit(&device, false, sector, SECTOR_SIZE, buf) {
        return Err(-5);
    }
    Ok(())
}

pub fn write_sector(sector: u64, buf: &[u8]) -> Result<(), isize> {
    if buf.len() != SECTOR_SIZE {
        return Err(-22);
    }
    let mut scratch = [0u8; SECTOR_SIZE];
    scratch.copy_from_slice(buf);
    let _guard = REQUEST_LOCK.lock();
    let device = match *DEVICE.lock() {
        Some(device) => device,
        None => return Err(-5),
    };
    if sector >= device.capacity || !submit(&device, true, sector, SECTOR_SIZE, &mut scratch) {
        return Err(-5);
    }
    Ok(())
}

/// Bump the boot counter kept in sector 0; `/persist` starts at sector 1.
pub fn bump_boot_counter() -> Option<u64> {
    let mut sector = [0u8; SECTOR_SIZE];
    if read_sector(0, &mut sector).is_err() {
        return None;
    }
    let count = if &sector[..8] == BOOT_COUNTER_MAGIC {
        u64::from_le_bytes(sector[8..16].try_into().ok()?)
    } else {
        0
    };
    let next = count.saturating_add(1);
    sector[..8].copy_from_slice(BOOT_COUNTER_MAGIC);
    sector[8..16].copy_from_slice(&next.to_le_bytes());
    if write_sector(0, &sector).is_err() {
        return None;
    }
    Some(next)
}
