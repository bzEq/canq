//! Limine framebuffer bring-up and a boot-time colour-bar test pattern.

use core::ptr;

use crate::boot_info;

static mut FB_VA: u64 = 0;
static mut FB_WIDTH: u64 = 0;
static mut FB_HEIGHT: u64 = 0;
static mut FB_PITCH: u64 = 0;
static mut FB_RED_SHIFT: u8 = 0;
static mut FB_GREEN_SHIFT: u8 = 0;
static mut FB_BLUE_SHIFT: u8 = 0;

pub fn phys() -> u64 {
    boot_info().fb_phys
}

pub fn byte_len() -> u64 {
    boot_info().fb_pitch.saturating_mul(boot_info().fb_height)
}

pub fn width() -> u64 {
    unsafe { FB_WIDTH }
}

pub fn height() -> u64 {
    unsafe { FB_HEIGHT }
}

pub fn pitch() -> u64 {
    unsafe { FB_PITCH }
}

pub fn rgb_shifts() -> (u8, u8, u8) {
    unsafe { (FB_RED_SHIFT, FB_GREEN_SHIFT, FB_BLUE_SHIFT) }
}

/// # Safety
/// Must run after the final kernel PML4 is active and VMALLOC is available.
pub unsafe fn init(source: &mut dyn crate::page_table::FrameSource) {
    let info = boot_info();
    if info.fb_phys == 0 || info.fb_width == 0 || info.fb_height == 0 {
        return;
    }
    let size = info.fb_pitch.saturating_mul(info.fb_height);
    if size == 0 {
        return;
    }
    let va = crate::vmalloc::ioremap(source, info.fb_phys, size);
    FB_VA = va;
    FB_WIDTH = info.fb_width;
    FB_HEIGHT = info.fb_height;
    FB_PITCH = info.fb_pitch;
    FB_RED_SHIFT = info.fb_red_shift;
    FB_GREEN_SHIFT = info.fb_green_shift;
    FB_BLUE_SHIFT = info.fb_blue_shift;

    crate::println!(
        "canq-x86: framebuffer mapped {va:#x} -> {:#x} size={size:#x}",
        info.fb_phys
    );
    if info.fb_bpp == 32 {
        draw_test_pattern();
        let pixels = ptr::read_volatile(va as *const u32);
        crate::println!("canq-x86: framebuffer self-test first-pixel={pixels:#x}");
    }
}

fn store(offset: u64, value: u32) {
    unsafe {
        ptr::write_volatile((FB_VA + offset) as *mut u32, value);
    }
}

fn draw_test_pattern() {
    let (rsh, gsh, bsh) = rgb_shifts();
    let colors = [
        0x00u32,             // black
        0x00ff_0000u32 >> 0, // placeholder, replaced below
    ];
    let _ = colors;
    let bars: [u32; 8] = [
        0xff0000, 0x00ff00, 0x0000ff, 0xffff00, 0x00ffff, 0xff00ff, 0xffffff, 0x404040,
    ];
    let width = width() as u32;
    let height = height() as u32;
    let pitch = pitch();
    let bar = core::cmp::max(1, width / bars.len() as u32);
    for (index, rgb) in bars.iter().enumerate() {
        let red = ((rgb >> 16) & 0xff) << rsh;
        let green = ((rgb >> 8) & 0xff) << gsh;
        let blue = (*rgb & 0xff) << bsh;
        let pixel = red | green | blue;
        let x0 = index as u32 * bar;
        let x1 = core::cmp::min(width, x0 + bar);
        for y in 0..height {
            for x in x0..x1 {
                store(y as u64 * pitch + x as u64 * 4, pixel);
            }
        }
    }
}
