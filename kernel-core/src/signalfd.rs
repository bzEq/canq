//! Shared `signalfd` object state and pending-signal selection.

use canq_common::signal::signalfd_mask;

pub use canq_common::signal::{encode_signalfd_siginfo, SIGNALFD_SIGINFO_SIZE};

pub const SFD_NONBLOCK: u32 = 0x800;
pub const SFD_CLOEXEC: u32 = 0x8_0000;
pub const SFD_ALLOWED_FLAGS: u32 = SFD_NONBLOCK | SFD_CLOEXEC;
pub const SIGNALFD_MASK_SIZE: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignalFd {
    mask: u64,
}

impl SignalFd {
    pub const EMPTY: Self = Self { mask: 0 };

    pub const fn new(mask: u64) -> Self {
        Self {
            mask: signalfd_mask(mask),
        }
    }

    pub const fn mask(&self) -> u64 {
        self.mask
    }

    pub fn set_mask(&mut self, mask: u64) {
        self.mask = signalfd_mask(mask);
    }

    pub fn pending(&self, pending: u64) -> Option<u32> {
        pending_signal(self.mask, pending)
    }
}

impl Default for SignalFd {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Pick the lowest pending signal selected by `mask`.  Bit N of both words
/// represents signal N+1.
pub fn pending_signal(mask: u64, pending: u64) -> Option<u32> {
    let bits = pending & mask;
    if bits == 0 {
        None
    } else {
        Some(bits.trailing_zeros() + 1)
    }
}

/// Bit mask for one signal number (1..=64).
pub const fn signal_bit(sig: u32) -> u64 {
    1u64 << (sig - 1)
}

pub const fn signalfd_size_valid(size: u64) -> bool {
    size == SIGNALFD_MASK_SIZE as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_sanitize_and_select_lowest_signal() {
        let mut fd = SignalFd::new(signal_bit(2) | signal_bit(10) | signal_bit(12));
        assert_eq!(fd.pending(signal_bit(2) | signal_bit(10)), Some(2));
        fd.set_mask(signal_bit(12));
        assert_eq!(fd.pending(signal_bit(2) | signal_bit(10)), None);
        assert_eq!(fd.pending(signal_bit(12) | signal_bit(10)), Some(12));
        // SIGKILL/SIGSTOP cannot be selected through signalfd.
        let blocked = SignalFd::new(signal_bit(9) | signal_bit(19) | signal_bit(10));
        assert_eq!(blocked.mask(), signal_bit(10));
        assert_eq!(pending_signal(0b1010, 0b1010), Some(2));
        assert_eq!(pending_signal(0b1000, 0b1010), Some(4));
        assert_eq!(pending_signal(0b0001, 0b0010), None);
        assert!(signalfd_size_valid(8));
        assert!(!signalfd_size_valid(16));
        assert_eq!(signal_bit(9), 1 << 8);
    }
}
