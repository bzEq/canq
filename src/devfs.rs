//! Minimal device filesystem mounted at `/dev`.
//!
//! The console is special-cased by the descriptor layer: opening
//! `/dev/console` or `/dev/tty` produces a console descriptor, so read/write
//! use the same termios line discipline as fd 0..2.  The remaining nodes are
//! pure byte devices with no blocking or state.

use core::sync::atomic::{AtomicU64, Ordering};

const EACCES: isize = -13;
const EINVAL: isize = -22;
const ENOSPC: isize = -28;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dev {
    Null,
    Zero,
    Full,
    Console,
    Tty,
    Random,
    Urandom,
    Fb,
    Input(usize),
    Ptmx,
    PtyMaster(usize),
    PtySlave(usize),
}

pub const ENTRIES: [(&[u8], Dev); 11] = [
    (b"null", Dev::Null),
    (b"zero", Dev::Zero),
    (b"full", Dev::Full),
    (b"console", Dev::Console),
    (b"tty", Dev::Tty),
    (b"random", Dev::Random),
    (b"urandom", Dev::Urandom),
    (b"fb0", Dev::Fb),
    (b"event0", Dev::Input(0)),
    (b"event1", Dev::Input(1)),
    (b"ptmx", Dev::Ptmx),
];

pub fn lookup(name: &[u8]) -> Option<Dev> {
    let mut i = 0;
    while i < ENTRIES.len() {
        if ENTRIES[i].0 == name {
            return Some(ENTRIES[i].1);
        }
        i += 1;
    }
    if let Some(rest) = name.strip_prefix(b"pts/") {
        let mut value = 0usize;
        let mut digits = 0;
        for &byte in rest {
            if !byte.is_ascii_digit() {
                return None;
            }
            value = value.checked_mul(10)?.checked_add((byte - b'0') as usize)?;
            digits += 1;
        }
        if digits != 0 && value < crate::pty::MAX_PTYS {
            return Some(Dev::PtySlave(value));
        }
    }
    None
}

pub fn name(dev: Dev) -> &'static [u8] {
    let mut i = 0;
    while i < ENTRIES.len() {
        if ENTRIES[i].1 == dev {
            return ENTRIES[i].0;
        }
        i += 1;
    }
    match dev {
        Dev::PtyMaster(_) | Dev::PtySlave(_) => b"pts",
        _ => b"?",
    }
}

pub fn entry(index: usize) -> Option<(&'static [u8], Dev)> {
    ENTRIES.get(index).copied()
}

pub fn mode(dev: Dev) -> u32 {
    match dev {
        Dev::Console | Dev::Tty | Dev::Ptmx | Dev::PtyMaster(_) | Dev::PtySlave(_) => 0o020620,
        Dev::Fb | Dev::Input(_) => 0o020600,
        _ => 0o020666,
    }
}

pub fn inode(dev: Dev) -> u64 {
    if let Dev::PtyMaster(index) = dev {
        return 0x600 + index as u64;
    }
    if let Dev::PtySlave(index) = dev {
        return 0x700 + index as u64;
    }
    let mut i = 0;
    while i < ENTRIES.len() {
        if ENTRIES[i].1 == dev {
            return 0x500 + i as u64;
        }
        i += 1;
    }
    0x5ff
}

static RANDOM_STATE: AtomicU64 = AtomicU64::new(0);

fn random_byte() -> u8 {
    let mut state = RANDOM_STATE.load(Ordering::Relaxed);
    if state == 0 {
        state = crate::trap::rdtime() ^ 0x9e37_79b9_7f4a_7c15;
    }
    // xorshift64*; this is not a security boundary.
    state ^= state >> 12;
    state ^= state << 25;
    state ^= state >> 27;
    RANDOM_STATE.store(state, Ordering::Relaxed);
    (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8
}

pub fn read(dev: Dev, _offset: usize, dst: &mut [u8]) -> Result<usize, isize> {
    match dev {
        Dev::Null => Ok(0),
        Dev::Zero | Dev::Full => {
            dst.fill(0);
            Ok(dst.len())
        }
        Dev::Random | Dev::Urandom => {
            for byte in dst.iter_mut() {
                *byte = random_byte();
            }
            Ok(dst.len())
        }
        Dev::Console | Dev::Tty | Dev::Ptmx => Err(EACCES),
        Dev::Fb => Err(EINVAL),
        Dev::PtyMaster(index) => crate::pty::read_master(index, dst),
        Dev::PtySlave(index) => crate::pty::read_slave(index, dst),
        Dev::Input(index) => {
            if dst.len() < 24 {
                return Err(EINVAL);
            }
            let mut raw = [0u8; 8];
            match crate::virtio_input::read_raw(index, &mut raw) {
                Some(()) => {
                    let ticks = crate::trap::rdtime();
                    let sec = (ticks / 10_000_000) as i64;
                    let usec = ((ticks / 10) % 1_000_000) as i64;
                    dst[0..8].copy_from_slice(&sec.to_ne_bytes());
                    dst[8..16].copy_from_slice(&usec.to_ne_bytes());
                    dst[16..18].copy_from_slice(&u16::from_le_bytes(raw[0..2].try_into().unwrap()).to_ne_bytes());
                    dst[18..20].copy_from_slice(&u16::from_le_bytes(raw[2..4].try_into().unwrap()).to_ne_bytes());
                    dst[20..24].copy_from_slice(&i32::from_le_bytes(raw[4..8].try_into().unwrap()).to_ne_bytes());
                    Ok(24)
                }
                None => Err(-11),
            }
        }
    }
}

pub fn write(dev: Dev, src: &[u8]) -> Result<usize, isize> {
    match dev {
        Dev::Null | Dev::Zero | Dev::Random | Dev::Urandom => Ok(src.len()),
        Dev::Full => Err(ENOSPC),
        Dev::Console | Dev::Tty | Dev::Ptmx => Err(EACCES),
        Dev::PtyMaster(index) => crate::pty::write_master(index, src),
        Dev::PtySlave(index) => crate::pty::write_slave(index, src),
        Dev::Fb | Dev::Input(_) => Err(EINVAL),
    }
}
