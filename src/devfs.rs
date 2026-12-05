//! Minimal device filesystem mounted at `/dev`.
//!
//! The console is special-cased by the descriptor layer: opening
//! `/dev/console` or `/dev/tty` produces a console descriptor, so read/write
//! use the same termios line discipline as fd 0..2.  The remaining nodes are
//! pure byte devices with no blocking or state.

use core::sync::atomic::{AtomicU64, Ordering};

const EACCES: isize = -13;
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
}

pub const ENTRIES: [(&[u8], Dev); 7] = [
    (b"null", Dev::Null),
    (b"zero", Dev::Zero),
    (b"full", Dev::Full),
    (b"console", Dev::Console),
    (b"tty", Dev::Tty),
    (b"random", Dev::Random),
    (b"urandom", Dev::Urandom),
];

pub fn lookup(name: &[u8]) -> Option<Dev> {
    let mut i = 0;
    while i < ENTRIES.len() {
        if ENTRIES[i].0 == name {
            return Some(ENTRIES[i].1);
        }
        i += 1;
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
    b"?"
}

pub fn entry(index: usize) -> Option<(&'static [u8], Dev)> {
    ENTRIES.get(index).copied()
}

pub fn mode(dev: Dev) -> u32 {
    match dev {
        Dev::Console | Dev::Tty => 0o020600,
        _ => 0o020666,
    }
}

pub fn inode(dev: Dev) -> u64 {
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
        Dev::Console | Dev::Tty => Err(EACCES),
    }
}

pub fn write(dev: Dev, src: &[u8]) -> Result<usize, isize> {
    match dev {
        Dev::Null | Dev::Zero | Dev::Random | Dev::Urandom => Ok(src.len()),
        Dev::Full => Err(ENOSPC),
        Dev::Console | Dev::Tty => Err(EACCES),
    }
}
