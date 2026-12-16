//! QEMU ramfb via fw_cfg DMA.
//!
//! The framebuffer is a static, page-aligned BSS range.  ramfb is configured
//! by writing a big-endian RAMFBCfg structure to the `etc/ramfb` fw_cfg file;
//! QEMU then scans that guest memory when the display refreshes.

use core::sync::atomic::{fence, AtomicBool, Ordering};

const FW_CFG_BASE: usize = 0x1010_0000;
const FW_CFG_DMA: usize = 0x10;
const FW_CFG_FILE_DIR: u16 = 0x19;
const FW_CFG_DMA_CTL_ERROR: u32 = 1;
const FW_CFG_DMA_CTL_READ: u32 = 2;
const FW_CFG_DMA_CTL_SELECT: u32 = 8;
const FW_CFG_DMA_CTL_WRITE: u32 = 16;

const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258; // 'XR24'

pub const WIDTH: usize = 1024;
pub const HEIGHT: usize = 768;
pub const BPP: usize = 4;
pub const STRIDE: usize = WIDTH * BPP;
pub const SIZE: usize = STRIDE * HEIGHT;

#[repr(align(16))]
struct Aligned16([u8; 16]);
#[repr(align(64))]
struct AlignedDir([u8; 4096]);
#[repr(align(16))]
struct AlignedCfg([u8; 32]);
#[repr(align(4096))]
struct FrameBuffer([u8; SIZE]);

static mut DMA: Aligned16 = Aligned16([0; 16]);
static mut DIR: AlignedDir = AlignedDir([0; 4096]);
static mut CFG: AlignedCfg = AlignedCfg([0; 32]);
static mut FB: FrameBuffer = FrameBuffer([0; SIZE]);
static PRESENT: AtomicBool = AtomicBool::new(false);

fn set_be32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_be_bytes());
}

fn set_be64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_be_bytes());
}

fn read_be32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(buf[off..off + 4].try_into().unwrap())
}

fn read_be16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes(buf[off..off + 2].try_into().unwrap())
}

fn mmio_write_be32(addr: usize, value: u32) {
    unsafe { (addr as *mut u32).write_volatile(value.to_be()) };
}

fn dma_transfer(selector: u16, buf: &mut [u8], control: u32) -> bool {
    let dma = unsafe { core::ptr::addr_of_mut!(DMA.0) as *mut u8 };
    unsafe {
        set_be32(core::slice::from_raw_parts_mut(dma, 16), 0, (selector as u32) << 16 | control);
        set_be32(core::slice::from_raw_parts_mut(dma, 16), 4, buf.len() as u32);
        set_be64(core::slice::from_raw_parts_mut(dma, 16), 8, buf.as_mut_ptr() as u64);
    }
    fence(Ordering::SeqCst);
    let dma_addr = dma as usize;
    mmio_write_be32(FW_CFG_BASE + FW_CFG_DMA, (dma_addr >> 32) as u32);
    mmio_write_be32(FW_CFG_BASE + FW_CFG_DMA + 4, dma_addr as u32);

    let deadline = crate::trap::rdtime().saturating_add(50_000_000); // ~5 s
    loop {
        fence(Ordering::SeqCst);
        let raw = unsafe { (dma as *const u32).read_volatile() };
        let control = u32::from_be(raw);
        if control == 0 {
            return true;
        }
        if control & FW_CFG_DMA_CTL_ERROR != 0 {
            return false;
        }
        if crate::trap::rdtime() >= deadline {
            return false;
        }
    }
}

fn find_file(name: &[u8]) -> Option<u16> {
    let dir = unsafe { core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(DIR.0) as *mut u8, 4096) };
    if !dma_transfer(FW_CFG_FILE_DIR, dir, FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ) {
        return None;
    }
    let count = read_be32(dir, 0) as usize;
    let mut i = 0;
    while i < count && 4 + (i + 1) * 64 <= dir.len() {
        let off = 4 + i * 64;
        let value = &dir[off + 8..off + 64];
        let end = value.iter().position(|&b| b == 0).unwrap_or(value.len());
        if &value[..end] == name {
            return Some(read_be16(dir, off + 4));
        }
        i += 1;
    }
    None
}

/// Configure QEMU's ramfb device.  Returns false when fw_cfg or the device
/// is absent.
pub fn init() -> bool {
    if PRESENT.load(Ordering::Acquire) {
        return true;
    }
    let Some(selector) = find_file(b"etc/ramfb") else {
        return false;
    };
    let cfg = unsafe { core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(CFG.0) as *mut u8, 32) };
    let base = unsafe { core::ptr::addr_of_mut!(FB.0) as usize };
    cfg.fill(0);
    set_be64(cfg, 0, base as u64);
    set_be32(cfg, 8, DRM_FORMAT_XRGB8888);
    set_be32(cfg, 12, 0); // flags
    set_be32(cfg, 16, WIDTH as u32);
    set_be32(cfg, 20, HEIGHT as u32);
    set_be32(cfg, 24, STRIDE as u32);
    if !dma_transfer(selector, &mut cfg[..28], FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE) {
        return false;
    }
    PRESENT.store(true, Ordering::Release);
    true
}

pub fn present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

pub fn phys_base() -> usize {
    unsafe { core::ptr::addr_of_mut!(FB.0) as usize }
}

pub fn is_fb_phys(pa: usize) -> bool {
    let base = phys_base();
    pa >= base && pa < base + SIZE
}

/// Fill the framebuffer with one 32-bit XRGB color.
pub fn fill(color: u32) {
    if !present() {
        return;
    }
    let fb = unsafe { core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(FB.0) as *mut u32, WIDTH * HEIGHT) };
    for pixel in fb.iter_mut() {
        *pixel = color;
    }
    fence(Ordering::SeqCst);
}
