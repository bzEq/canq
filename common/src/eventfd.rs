//! Shared `eventfd` object semantics.
//!
//! Each kernel owns its fixed eventfd table, descriptor flags and wakeups;
//! the counter/semaphore state machine and byte ABI conversions live here.

use crate::poll::{POLLIN, POLLOUT};
use crate::syscall::{Errno, EAGAIN, EINVAL};

pub const EFD_SEMAPHORE: u32 = 1;
pub const EFD_NONBLOCK: u32 = 0x800;
pub const EFD_CLOEXEC: u32 = 0x8_0000;
pub const EFD_ALLOWED_FLAGS: u32 = EFD_SEMAPHORE | EFD_NONBLOCK | EFD_CLOEXEC;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventFd {
    counter: u64,
    semaphore: bool,
}

impl EventFd {
    pub const EMPTY: Self = Self {
        counter: 0,
        semaphore: false,
    };

    pub const fn new(init: u32, semaphore: bool) -> Self {
        Self {
            counter: init as u64,
            semaphore,
        }
    }

    pub const fn counter(&self) -> u64 {
        self.counter
    }

    pub const fn semaphore(&self) -> bool {
        self.semaphore
    }

    pub const fn readable(&self) -> bool {
        self.counter != 0
    }

    /// Consume one value: the whole counter normally, or one token in
    /// semaphore mode.
    pub fn read_value(&mut self) -> Result<u64, Errno> {
        if self.counter == 0 {
            return Err(EAGAIN);
        }
        if self.semaphore {
            self.counter -= 1;
            Ok(1)
        } else {
            let value = self.counter;
            self.counter = 0;
            Ok(value)
        }
    }

    /// Add `value`, rejecting `u64::MAX` and overflowing counters the way
    /// Linux's eventfd_write does.
    pub fn write_value(&mut self, value: u64) -> Result<(), Errno> {
        if value == u64::MAX {
            return Err(EINVAL);
        }
        let limit = u64::MAX - 1;
        if value > limit - self.counter {
            return Err(EAGAIN);
        }
        self.counter += value;
        Ok(())
    }

    pub fn read_bytes(&mut self, dst: &mut [u8]) -> Result<usize, Errno> {
        if dst.len() < 8 {
            return Err(EINVAL);
        }
        let value = self.read_value()?;
        dst[..8].copy_from_slice(&value.to_ne_bytes());
        Ok(8)
    }

    pub fn write_bytes(&mut self, src: &[u8]) -> Result<usize, Errno> {
        if src.len() < 8 {
            return Err(EINVAL);
        }
        let value = u64::from_ne_bytes(src[..8].try_into().unwrap());
        self.write_value(value)?;
        Ok(8)
    }

    /// Readiness bits for `poll`/`epoll`.
    pub fn poll_events(&self, requested: u16) -> u16 {
        let mut ready = 0;
        if requested & POLLIN != 0 && self.readable() {
            ready |= POLLIN;
        }
        if requested & POLLOUT != 0 {
            ready |= POLLOUT;
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_round_trip_and_semaphore() {
        let mut fd = EventFd::new(0, false);
        assert!(!fd.readable());
        assert_eq!(fd.read_value(), Err(EAGAIN));
        assert_eq!(fd.write_value(5), Ok(()));
        assert!(fd.readable());
        assert_eq!(fd.read_value(), Ok(5));
        assert_eq!(fd.counter(), 0);

        let mut sem = EventFd::new(0, true);
        assert_eq!(sem.write_bytes(&2u64.to_ne_bytes()), Ok(8));
        assert_eq!(sem.counter(), 2);
        let mut raw = [0u8; 8];
        assert_eq!(sem.read_bytes(&mut raw), Ok(8));
        assert_eq!(u64::from_ne_bytes(raw), 1);
        assert_eq!(sem.read_value(), Ok(1));
        assert_eq!(sem.read_value(), Err(EAGAIN));
    }

    #[test]
    fn overflow_and_short_buffers_validate() {
        let mut fd = EventFd::new(u32::MAX, false);
        let before = fd.counter();
        assert_eq!(fd.write_value(u64::MAX), Err(EINVAL));
        assert_eq!(fd.write_value(u64::MAX - before), Err(EAGAIN));
        assert_eq!(fd.write_value(1), Ok(()));
        let mut short = [0u8; 4];
        assert_eq!(fd.read_bytes(&mut short), Err(EINVAL));
        assert_eq!(fd.write_bytes(&short), Err(EINVAL));
    }

    #[test]
    fn poll_events_match_readiness() {
        let mut fd = EventFd::new(0, false);
        assert_eq!(fd.poll_events(POLLIN | POLLOUT), POLLOUT);
        fd.write_value(1).unwrap();
        assert_eq!(fd.poll_events(POLLIN | POLLOUT), POLLIN | POLLOUT);
        assert_eq!(fd.poll_events(0), 0);
    }
}
