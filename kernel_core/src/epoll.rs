//! Shared epoll interest-table policy.
//!
//! Both kernels keep fixed-size epoll instances with different ownership
//! bookkeeping and event record layouts (16 bytes on riscv64, packed 12 on
//! x86_64).  ADD/MOD/DEL duplicate checks and slot allocation live here.

use crate::syscall::{Errno, EEXIST, EINVAL, ENOENT, ENOSPC};

pub const EPOLL_CTL_ADD: u32 = 1;
pub const EPOLL_CTL_DEL: u32 = 2;
pub const EPOLL_CTL_MOD: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpollInterest {
    pub used: bool,
    pub fd: usize,
    pub events: u32,
    pub data: u64,
}

impl EpollInterest {
    pub const EMPTY: Self = Self {
        used: false,
        fd: 0,
        events: 0,
        data: 0,
    };
}

#[derive(Clone, Copy)]
pub struct EpollInterests<const N: usize> {
    entries: [EpollInterest; N],
}

impl<const N: usize> EpollInterests<N> {
    pub const fn new() -> Self {
        Self {
            entries: [EpollInterest::EMPTY; N],
        }
    }

    pub fn clear(&mut self) {
        self.entries = [EpollInterest::EMPTY; N];
    }

    pub const fn entries(&self) -> &[EpollInterest; N] {
        &self.entries
    }

    pub fn iter(&self) -> core::slice::Iter<'_, EpollInterest> {
        self.entries.iter()
    }

    /// Apply one epoll_ctl operation, matching the shared Linux error rules.
    pub fn ctl(
        &mut self,
        op: u32,
        fd: usize,
        events: u32,
        data: u64,
    ) -> Result<(), Errno> {
        let mut existing = None;
        let mut free = None;
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.used && entry.fd == fd {
                existing = Some(index);
                break;
            }
            if !entry.used && free.is_none() {
                free = Some(index);
            }
        }
        match op {
            EPOLL_CTL_ADD => {
                if existing.is_some() {
                    return Err(EEXIST);
                }
                let slot = free.ok_or(ENOSPC)?;
                self.entries[slot] = EpollInterest {
                    used: true,
                    fd,
                    events,
                    data,
                };
                Ok(())
            }
            EPOLL_CTL_DEL => {
                let slot = existing.ok_or(ENOENT)?;
                self.entries[slot] = EpollInterest::EMPTY;
                Ok(())
            }
            EPOLL_CTL_MOD => {
                let slot = existing.ok_or(ENOENT)?;
                self.entries[slot].events = events;
                self.entries[slot].data = data;
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    /// Remove every interest in `fd`, used by close-time cleanup.
    pub fn remove_fd(&mut self, fd: usize) -> bool {
        let mut removed = false;
        for entry in self.entries.iter_mut() {
            if entry.used && entry.fd == fd {
                *entry = EpollInterest::EMPTY;
                removed = true;
            }
        }
        removed
    }
}

impl<const N: usize> Default for EpollInterests<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_mod_del_rules() {
        let mut table = EpollInterests::<4>::new();
        assert_eq!(table.ctl(EPOLL_CTL_ADD, 3, 1, 0xaa), Ok(()));
        assert_eq!(table.ctl(EPOLL_CTL_ADD, 3, 1, 0xbb), Err(EEXIST));
        assert_eq!(table.ctl(EPOLL_CTL_MOD, 3, 5, 0xcc), Ok(()));
        let entry = table.entries()[0];
        assert!(entry.used);
        assert_eq!(entry.events, 5);
        assert_eq!(entry.data, 0xcc);
        assert_eq!(table.ctl(EPOLL_CTL_DEL, 3, 0, 0), Ok(()));
        assert_eq!(table.ctl(EPOLL_CTL_DEL, 3, 0, 0), Err(ENOENT));
        assert_eq!(table.ctl(EPOLL_CTL_MOD, 9, 0, 0), Err(ENOENT));
        assert_eq!(table.ctl(99, 0, 0, 0), Err(EINVAL));
    }

    #[test]
    fn table_full_and_close_cleanup() {
        let mut table = EpollInterests::<2>::new();
        assert_eq!(table.ctl(EPOLL_CTL_ADD, 1, 0, 0), Ok(()));
        assert_eq!(table.ctl(EPOLL_CTL_ADD, 2, 0, 0), Ok(()));
        assert_eq!(table.ctl(EPOLL_CTL_ADD, 3, 0, 0), Err(ENOSPC));
        assert_eq!(table.ctl(EPOLL_CTL_DEL, 1, 0, 0), Ok(()));
        assert_eq!(table.ctl(EPOLL_CTL_ADD, 3, 0, 0), Ok(()));
        assert!(table.remove_fd(2));
        assert!(!table.remove_fd(2));
        assert_eq!(table.iter().filter(|entry| entry.used).count(), 1);
    }
}
