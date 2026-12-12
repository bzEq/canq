//! Legacy virtio split-ring layout and virtio-blk request encoding.
//!
//! Both drivers use one descriptor chain per request with the same header,
//! data and status descriptors.  The transports differ (MMIO on RISC-V, PCI
//! I/O BAR on x86) but the ring arithmetic and field layout do not, so they
//! live here and are covered by host tests.

use core::sync::atomic::{fence, Ordering};

pub const DESC_SIZE: usize = 16;
pub const AVAIL_HEADER: usize = 4;
pub const USED_HEADER: usize = 4;

pub const DESC_F_NEXT: u16 = 1;
pub const DESC_F_WRITE: u16 = 2;

pub const BLK_T_IN: u32 = 0;
pub const BLK_T_OUT: u32 = 1;

/// `struct virtio_blk_req` header: type, reserved, sector.
pub const BLK_HEADER: usize = 16;
/// The status byte follows the header in the request page.
pub const BLK_STATUS: usize = 16;

pub const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

pub const fn desc_offset(index: usize) -> usize {
    index * DESC_SIZE
}

pub const fn avail_offset(queue_size: usize) -> usize {
    queue_size * DESC_SIZE
}

pub const fn avail_end(queue_size: usize) -> usize {
    avail_offset(queue_size) + AVAIL_HEADER + queue_size * 2
}

/// Offset of the used ring.  The spec requires it to be aligned to the queue
/// alignment (the page size for both of our transports).
pub const fn used_offset(queue_size: usize, align: usize) -> usize {
    align_up(avail_end(queue_size), align)
}

/// # Safety
/// `queue` must point at a queue of at least `desc_offset(index + 1)` bytes.
pub unsafe fn write_desc(
    queue: *mut u8,
    index: usize,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) {
    let desc = queue.add(desc_offset(index));
    core::ptr::write_unaligned(desc as *mut u64, addr);
    core::ptr::write_unaligned(desc.add(8) as *mut u32, len);
    core::ptr::write_unaligned(desc.add(12) as *mut u16, flags);
    core::ptr::write_unaligned(desc.add(14) as *mut u16, next);
}

/// Append `desc_index` to the available ring and publish the new index.
/// The caller notifies the device afterwards.
///
/// # Safety
/// `queue` must be a valid split queue of `queue_size` descriptors.
pub unsafe fn push_available(queue: *mut u8, queue_size: usize, desc_index: u16) {
    let avail = queue.add(avail_offset(queue_size));
    let index = core::ptr::read_unaligned(avail.add(2) as *const u16);
    let slot = index as usize % queue_size;
    core::ptr::write_unaligned(avail.add(AVAIL_HEADER + slot * 2) as *mut u16, desc_index);
    fence(Ordering::SeqCst);
    core::ptr::write_unaligned(avail.add(2) as *mut u16, index.wrapping_add(1));
    fence(Ordering::SeqCst);
}

/// # Safety
/// `queue` must be a valid split queue of `queue_size` descriptors.
pub unsafe fn used_index(queue: *mut u8, queue_size: usize, align: usize) -> u16 {
    let used = queue.add(used_offset(queue_size, align));
    core::ptr::read_volatile(used.add(2) as *const u16)
}

/// Used-ring element `(id, len)` at `slot`.
///
/// # Safety
/// `queue` must be a valid split queue and `slot < queue_size`.
pub unsafe fn used_element(
    queue: *mut u8,
    queue_size: usize,
    align: usize,
    slot: usize,
) -> (u32, u32) {
    let used = queue.add(used_offset(queue_size, align));
    let element = used.add(USED_HEADER + slot * 8);
    (
        core::ptr::read_volatile(element as *const u32),
        core::ptr::read_volatile(element.add(4) as *const u32),
    )
}

/// Encode a read/write request header and poison the status byte.
///
/// # Safety
/// `header` must point at a writable `BLK_STATUS + 1` byte region.
pub unsafe fn write_blk_request(header: *mut u8, write: bool, sector: u64) {
    core::ptr::write_unaligned(
        header as *mut u32,
        if write { BLK_T_OUT } else { BLK_T_IN },
    );
    core::ptr::write_unaligned(header.add(4) as *mut u32, 0);
    core::ptr::write_unaligned(header.add(8) as *mut u64, sector);
    core::ptr::write_volatile(header.add(BLK_STATUS), 0xff);
}

/// # Safety
/// `header` must point at an initialized request header.
pub unsafe fn blk_status(header: *const u8) -> u8 {
    core::ptr::read_volatile(header.add(BLK_STATUS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C, align(4096))]
    struct Queue([u8; 2 * 4096]);

    #[test]
    fn ring_layout_matches_legacy_queue_rules() {
        assert_eq!(desc_offset(8), 128);
        assert_eq!(avail_offset(8), 128);
        assert_eq!(avail_end(8), 148);
        assert_eq!(used_offset(8, 4096), 4096);
        assert_eq!(used_offset(1024, 4096), 20480);
        assert_eq!(align_up(4097, 4096), 8192);
    }

    #[test]
    fn descriptors_and_available_ring_round_trip() {
        let mut queue = Queue([0u8; 2 * 4096]);
        let base = queue.0.as_mut_ptr();
        unsafe {
            write_desc(base, 0, 0x1000, 16, DESC_F_NEXT, 1);
            write_desc(base, 1, 0x2000, 512, DESC_F_NEXT | DESC_F_WRITE, 2);
            write_desc(base, 2, 0x1010, 1, DESC_F_WRITE, 0);

            assert_eq!(core::ptr::read_unaligned(base.add(0) as *const u64), 0x1000);
            assert_eq!(core::ptr::read_unaligned(base.add(8) as *const u32), 16);
            assert_eq!(core::ptr::read_unaligned(base.add(12) as *const u16), DESC_F_NEXT);
            assert_eq!(core::ptr::read_unaligned(base.add(14) as *const u16), 1);
            assert_eq!(core::ptr::read_unaligned(base.add(28) as *const u16), 3);
            assert_eq!(core::ptr::read_unaligned(base.add(32) as *const u64), 0x1010);

            push_available(base, 8, 0);
            push_available(base, 8, 1);
            let avail = base.add(avail_offset(8));
            assert_eq!(core::ptr::read_unaligned(avail.add(2) as *const u16), 2);
            assert_eq!(core::ptr::read_unaligned(avail.add(4) as *const u16), 0);
            assert_eq!(core::ptr::read_unaligned(avail.add(6) as *const u16), 1);
        }
    }

    #[test]
    fn used_ring_is_read_volatile() {
        let mut queue = Queue([0u8; 2 * 4096]);
        let base = queue.0.as_mut_ptr();
        let used = unsafe { base.add(used_offset(8, 4096)) };
        unsafe {
            core::ptr::write_volatile(used.add(2) as *mut u16, 7);
            core::ptr::write_volatile(used.add(USED_HEADER) as *mut u32, 3);
            core::ptr::write_volatile(used.add(USED_HEADER + 4) as *mut u32, 512);
            assert_eq!(used_index(base, 8, 4096), 7);
            assert_eq!(used_element(base, 8, 4096, 0), (3, 512));
        }
    }

    #[test]
    fn blk_request_encoding_and_status() {
        let mut header = [0u8; BLK_STATUS + 1];
        unsafe {
            write_blk_request(header.as_mut_ptr(), true, 0x1234_5678);
            assert_eq!(core::ptr::read_unaligned(header.as_ptr() as *const u32), BLK_T_OUT);
            assert_eq!(core::ptr::read_unaligned(header.as_ptr().add(8) as *const u64), 0x1234_5678);
            assert_eq!(blk_status(header.as_ptr()), 0xff);
            header[BLK_STATUS] = 0;
            assert_eq!(blk_status(header.as_ptr()), 0);

            write_blk_request(header.as_mut_ptr(), false, 9);
            assert_eq!(core::ptr::read_unaligned(header.as_ptr() as *const u32), BLK_T_IN);
        }
    }
}
