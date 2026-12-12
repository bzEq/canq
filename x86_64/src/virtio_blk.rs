//! Legacy virtio-blk over PCI for the x86_64 q35 machine.
//!
//! QEMU exposes a transitional `virtio-blk-pci` device (1af4:1001) with the
//! legacy I/O BAR.  One request is kept in flight and completion is polled,
//! so the driver works both before the scheduler starts and from user
//! syscalls.

use core::sync::atomic::{fence, Ordering};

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

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;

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
    io: u16,
    capacity: u64,
    queue_size: u16,
}

static DEVICE: IrqSpinLock<Option<Device>> = IrqSpinLock::new(None);
static REQUEST_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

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
    Some(Device {
        io,
        capacity,
        queue_size,
    })
}

fn desc_ptr() -> *mut u8 {
    QUEUE.get().cast::<u8>()
}

unsafe fn write_desc(
    queue: *mut u8,
    index: usize,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) {
    let desc = queue.add(index * 16);
    core::ptr::write_unaligned(desc as *mut u64, addr);
    core::ptr::write_unaligned(desc.add(8) as *mut u32, len);
    core::ptr::write_unaligned(desc.add(12) as *mut u16, flags);
    core::ptr::write_unaligned(desc.add(14) as *mut u16, next);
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

    unsafe {
        core::ptr::write_bytes(request, 0, 64);
        core::ptr::write_unaligned(
            request as *mut u32,
            if write {
                VIRTIO_BLK_T_OUT
            } else {
                VIRTIO_BLK_T_IN
            },
        );
        core::ptr::write_unaligned(request.add(8) as *mut u64, sector);
        core::ptr::write_unaligned(request.add(32), 0xffu8);
        if write {
            core::ptr::copy_nonoverlapping(data.as_ptr(), data_page, len);
        }
    }

    unsafe {
        write_desc(queue, 0, request_phys, 16, DESC_F_NEXT, 1);
        write_desc(
            queue,
            1,
            data_phys,
            len as u32,
            DESC_F_NEXT | if write { 0 } else { DESC_F_WRITE },
            2,
        );
        write_desc(queue, 2, request_phys + 32, 1, DESC_F_WRITE, 0);

        // Available ring follows the descriptor table; the used ring is
        // aligned up to the next page.
        let queue_size = device.queue_size as usize;
        let avail = queue.add(queue_size * 16);
        let used_offset = (queue_size * 16 + 6 + queue_size * 2 + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let index = core::ptr::read_unaligned(avail.add(2) as *const u16);
        let slot = (index as usize) % queue_size;
        core::ptr::write_unaligned(avail.add(4 + slot * 2) as *mut u16, 0);
        core::ptr::write_unaligned(avail.add(2) as *mut u16, index.wrapping_add(1));
        fence(Ordering::SeqCst);
        crate::cpu::outw(device.io + REG_QUEUE_NOTIFY, 0);

        let used = queue.add(used_offset);
        let mut spins = 0u64;
        while core::ptr::read_volatile(used.add(2) as *const u16) == index {
            core::hint::spin_loop();
            spins += 1;
            if spins > 200_000_000 {
                crate::println!("canq-x86: virtio-blk request timed out");
                return false;
            }
        }
        let _isr = crate::cpu::inb(device.io + REG_ISR);
        let status = core::ptr::read_volatile(request.add(32));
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
