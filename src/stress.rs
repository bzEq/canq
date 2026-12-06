//! Seeded workqueue stress mode selected from the QEMU boot command line.
//!
//! QEMU puts `-append` into `/chosen/bootargs`; `rust_main` receives the DTB
//! pointer, so this module walks just enough FDT to find that property. The
//! stress stream itself lives in `workqueue.rs`.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use portable_atomic::AtomicU64;

static REQUESTED: AtomicBool = AtomicBool::new(false);
static SEED: AtomicU64 = AtomicU64::new(0);
static ITERS: AtomicUsize = AtomicUsize::new(0);

const DEFAULT_ITERS: usize = 10_000;
const MAX_ITERS: usize = 200_000;

fn be32(base: usize, off: usize) -> Option<u32> {
    let mut bytes = [0u8; 4];
    for (i, byte) in bytes.iter_mut().enumerate() {
        let addr = base.checked_add(off)?.checked_add(i)?;
        *byte = unsafe { *(addr as *const u8) };
    }
    Some(u32::from_be_bytes(bytes))
}

fn cstr(base: usize, off: usize) -> Option<&'static [u8]> {
    let mut len = 0;
    loop {
        let addr = base.checked_add(off)?.checked_add(len)?;
        let byte = unsafe { *(addr as *const u8) };
        if byte == 0 {
            break;
        }
        len += 1;
        if len > 256 {
            return None;
        }
    }
    let addr = base.checked_add(off)?;
    Some(unsafe { core::slice::from_raw_parts(addr as *const u8, len) })
}

fn parse_bootargs(bytes: &[u8]) {
    fn separator(byte: u8) -> bool {
        matches!(byte, 0 | b' ' | b'\t' | b'\n' | b'\r')
    }

    fn decimal(bytes: &[u8]) -> Option<u64> {
        if bytes.is_empty() {
            return None;
        }
        let mut value = 0u64;
        for &byte in bytes {
            if !byte.is_ascii_digit() {
                return None;
            }
            value = value.checked_mul(10)?.checked_add((byte - b'0') as u64)?;
        }
        Some(value)
    }

    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && separator(bytes[i]) {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && !separator(bytes[i]) {
            i += 1;
        }
        let token = &bytes[start..i];
        if let Some(value) = token.strip_prefix(b"canq.stress=") {
            if let Some(seed) = decimal(value) {
                SEED.store(seed, Ordering::Release);
                REQUESTED.store(true, Ordering::Release);
            }
        } else if let Some(value) = token.strip_prefix(b"canq.stress_iters=") {
            if let Some(iters) = decimal(value) {
                let iters = core::cmp::min(iters, MAX_ITERS as u64) as usize;
                if iters != 0 {
                    ITERS.store(iters, Ordering::Release);
                }
            }
        }
    }
}

/// Parse QEMU's `/chosen/bootargs` from the DTB. Missing or malformed
/// properties leave the stress mode disabled.
pub fn init(dtb: usize) {
    if dtb == 0 {
        return;
    }
    let Some(magic) = be32(dtb, 0) else {
        return;
    };
    if magic != 0xd00d_feed {
        return;
    }
    let Some(totalsize) = be32(dtb, 4) else {
        return;
    };
    if totalsize as usize > (1 << 20) {
        return;
    }
    let Some(off_struct) = be32(dtb, 8) else {
        return;
    };
    let Some(off_strings) = be32(dtb, 12) else {
        return;
    };
    let Some(size_struct) = be32(dtb, 36) else {
        return;
    };
    let Some(strings) = dtb.checked_add(off_strings as usize) else {
        return;
    };
    let Some(mut p) = dtb.checked_add(off_struct as usize) else {
        return;
    };
    let Some(end) = p.checked_add(size_struct as usize) else {
        return;
    };
    let Some(dtb_end) = dtb.checked_add(totalsize as usize) else {
        return;
    };
    if end > dtb_end {
        return;
    }

    while p.checked_add(4).map_or(false, |next| next <= end) {
        let Some(token) = be32(p, 0) else {
            return;
        };
        p += 4;
        match token {
            1 => {
                // Skip the NUL-terminated node name and align.
                while p < end && unsafe { *(p as *const u8) } != 0 {
                    p += 1;
                }
                p = match p.checked_add(1) {
                    Some(next) => (next + 3) & !3,
                    None => return,
                };
            }
            2 | 4 => {}
            3 => {
                let Some(len) = be32(p, 0) else {
                    return;
                };
                let Some(nameoff) = be32(p, 4) else {
                    return;
                };
                p += 8;
                let Some(name) = cstr(strings, nameoff as usize) else {
                    return;
                };
                if name == b"bootargs" && len != 0 {
                    let value =
                        unsafe { core::slice::from_raw_parts(p as *const u8, len as usize) };
                    parse_bootargs(value);
                }
                p = match p.checked_add((len as usize + 3) & !3) {
                    Some(next) => next,
                    None => return,
                };
            }
            9 => break,
            _ => return,
        }
    }
}

pub fn requested() -> bool {
    REQUESTED.load(Ordering::Acquire)
}

pub fn seed() -> u64 {
    SEED.load(Ordering::Acquire)
}

pub fn iters() -> usize {
    match ITERS.load(Ordering::Acquire) {
        0 => DEFAULT_ITERS,
        iters => iters,
    }
}

/// Boot task used by the host stress campaign. It replaces the normal
/// self-test so a campaign pays only for the stress run.
#[cfg(not(rp2350))]
pub extern "C" fn boot(_arg: usize) {
    let seed = seed();
    let iters = iters();
    crate::println!("[stress] boot seed={seed} iters={iters}");
    if crate::workqueue::stress(seed, iters) {
        crate::println!("WORKQUEUE STRESS PASSED seed={seed} iters={iters}");
        crate::exit_qemu(0);
    } else {
        crate::println!("WORKQUEUE STRESS FAILED seed={seed} iters={iters}");
        crate::exit_qemu(1);
    }
}
