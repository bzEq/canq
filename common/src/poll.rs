//! Shared `poll`, `select` and `pselect` ABI helpers.
//!
//! The readiness sources differ by kernel, but the user-visible event bits,
//! `pollfd` layout, `fd_set` layout and the translation between `select`
//! readiness and `poll` events are the same on both ports.

pub const POLLIN: u16 = 0x0001;
pub const POLLPRI: u16 = 0x0002;
pub const POLLOUT: u16 = 0x0004;
pub const POLLERR: u16 = 0x0008;
pub const POLLHUP: u16 = 0x0010;
pub const POLLNVAL: u16 = 0x0020;

pub const POLLRDNORM: u16 = 0x0040;
pub const POLLRDBAND: u16 = 0x0080;
pub const POLLWRNORM: u16 = 0x0100;
pub const POLLWRBAND: u16 = 0x0200;

pub const POLL_EVENTS: u16 = POLLIN
    | POLLPRI
    | POLLOUT
    | POLLERR
    | POLLHUP
    | POLLNVAL
    | POLLRDNORM
    | POLLRDBAND
    | POLLWRNORM
    | POLLWRBAND;

/// One `struct pollfd` (8 bytes on both supported ABIs).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PollFd {
    pub fd: i32,
    pub events: u16,
    pub revents: u16,
}

const _: () = assert!(core::mem::size_of::<PollFd>() == 8);
const _: () = assert!(core::mem::offset_of!(PollFd, events) == 4);
const _: () = assert!(core::mem::offset_of!(PollFd, revents) == 6);

impl PollFd {
    pub const fn new(fd: i32, events: u16) -> Self {
        Self {
            fd,
            events,
            revents: 0,
        }
    }

    pub fn from_ne_bytes(raw: [u8; 8]) -> Self {
        Self {
            fd: i32::from_ne_bytes(raw[0..4].try_into().unwrap()),
            events: u16::from_ne_bytes(raw[4..6].try_into().unwrap()),
            revents: u16::from_ne_bytes(raw[6..8].try_into().unwrap()),
        }
    }

    pub fn to_ne_bytes(self) -> [u8; 8] {
        let mut raw = [0u8; 8];
        raw[0..4].copy_from_slice(&self.fd.to_ne_bytes());
        raw[4..6].copy_from_slice(&self.events.to_ne_bytes());
        raw[6..8].copy_from_slice(&self.revents.to_ne_bytes());
        raw
    }

    pub fn ready(self) -> bool {
        self.revents != 0
    }
}

/// Map `select` interest sets to a `poll` event mask.
pub const fn select_events(read: bool, write: bool, except: bool) -> u16 {
    let mut events = 0;
    if read {
        events |= POLLIN;
    }
    if write {
        events |= POLLOUT;
    }
    if except {
        events |= POLLPRI;
    }
    events
}

pub const fn read_ready(revents: u16) -> bool {
    revents & (POLLIN | POLLHUP | POLLERR) != 0
}

pub const fn write_ready(revents: u16) -> bool {
    revents & (POLLOUT | POLLERR) != 0
}

pub const fn except_ready(revents: u16) -> bool {
    revents & POLLPRI != 0
}

pub const FD_SETSIZE: usize = 1024;
pub const FD_SET_WORDS: usize = FD_SETSIZE / 64;

/// Fixed-size `fd_set` in the kernel's native word representation.
#[derive(Clone, Copy)]
pub struct FdSet {
    bits: [u64; FD_SET_WORDS],
}

impl FdSet {
    pub const fn new() -> Self {
        Self {
            bits: [0; FD_SET_WORDS],
        }
    }

    pub fn clear(&mut self) {
        self.bits = [0; FD_SET_WORDS];
    }

    pub fn insert(&mut self, fd: usize) -> bool {
        if fd >= FD_SETSIZE {
            return false;
        }
        self.bits[fd / 64] |= 1u64 << (fd % 64);
        true
    }

    pub fn remove(&mut self, fd: usize) -> bool {
        if fd >= FD_SETSIZE {
            return false;
        }
        self.bits[fd / 64] &= !(1u64 << (fd % 64));
        true
    }

    pub fn contains(&self, fd: usize) -> bool {
        fd < FD_SETSIZE && self.bits[fd / 64] & (1u64 << (fd % 64)) != 0
    }

    pub fn count(&self) -> usize {
        self.bits
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    /// Decode the native `fd_set` bytes used by `select`/`pselect`.
    pub fn from_ne_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > FD_SET_WORDS * 8 || !bytes.len().is_multiple_of(8) {
            return None;
        }
        let mut set = Self::new();
        for (word, chunk) in bytes.chunks_exact(8).enumerate() {
            set.bits[word] = u64::from_ne_bytes(chunk.try_into().ok()?);
        }
        Some(set)
    }

    /// Encode the first `words` words of the set.
    pub fn write_ne_bytes(&self, out: &mut [u8]) -> bool {
        if out.len() > FD_SET_WORDS * 8 || !out.len().is_multiple_of(8) {
            return false;
        }
        for (word, chunk) in out.chunks_exact_mut(8).enumerate() {
            chunk.copy_from_slice(&self.bits[word].to_ne_bytes());
        }
        true
    }
}

impl Default for FdSet {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pollfd_layout_and_round_trip() {
        let entry = PollFd::new(-1, POLLIN | POLLOUT);
        assert_eq!(
            entry.to_ne_bytes(),
            [0xff, 0xff, 0xff, 0xff, 0x05, 0x00, 0x00, 0x00]
        );
        let mut ready = entry;
        ready.revents = POLLIN;
        assert_eq!(PollFd::from_ne_bytes(ready.to_ne_bytes()), ready);
        assert!(ready.ready());
        assert!(!entry.ready());
    }

    #[test]
    fn select_and_poll_readiness_agree() {
        assert_eq!(select_events(true, false, false), POLLIN);
        assert_eq!(select_events(false, true, false), POLLOUT);
        assert_eq!(select_events(true, true, true), POLLIN | POLLOUT | POLLPRI);
        assert!(read_ready(POLLIN));
        assert!(read_ready(POLLHUP));
        assert!(read_ready(POLLERR));
        assert!(!read_ready(POLLOUT));
        assert!(write_ready(POLLOUT));
        assert!(write_ready(POLLERR));
        assert!(except_ready(POLLPRI));
        assert!(!except_ready(POLLIN));
    }

    #[test]
    fn fd_set_bit_operations_and_encoding() {
        let mut set = FdSet::new();
        assert!(set.insert(0));
        assert!(set.insert(63));
        assert!(set.insert(64));
        assert!(set.insert(1023));
        assert!(!set.insert(1024));
        assert!(set.contains(0));
        assert!(set.contains(63));
        assert!(set.contains(64));
        assert!(set.contains(1023));
        assert!(!set.contains(1024));
        assert_eq!(set.count(), 4);
        assert!(set.remove(63));
        assert!(!set.contains(63));
        assert_eq!(set.count(), 3);

        let mut raw = [0u8; FD_SET_WORDS * 8];
        assert!(set.write_ne_bytes(&mut raw));
        let decoded = FdSet::from_ne_bytes(&raw).unwrap();
        assert!(decoded.contains(0));
        assert!(decoded.contains(64));
        assert!(decoded.contains(1023));
        assert!(!decoded.contains(63));
        assert!(FdSet::from_ne_bytes(&[0u8; 15]).is_none());
        assert!(FdSet::from_ne_bytes(&[0u8; FD_SET_WORDS * 8 + 8]).is_none());
    }
}
