//! Shared descriptor-slot policy.
//!
//! The two kernels store different descriptor payloads (`FdKind` on RISC-V,
//! `FileDesc` on x86), but both need the same Linux rules for finding a free
//! slot, installing, duplicating and closing descriptors.  This module owns
//! that policy; each kernel keeps its payload, locking and object release.

/// One entry of a fixed descriptor table.
pub trait Slot: Copy {
    const EMPTY: Self;
    fn is_free(&self) -> bool;
}

/// Lowest free descriptor at or above `start`.
pub fn first_free<T: Slot>(slots: &[T], start: usize) -> Option<usize> {
    slots
        .iter()
        .enumerate()
        .skip(start)
        .find_map(|(fd, slot)| slot.is_free().then_some(fd))
}

/// Install `value` in the lowest free descriptor at or above `start`.
pub fn install<T: Slot>(slots: &mut [T], start: usize, value: T) -> Option<usize> {
    let fd = first_free(slots, start)?;
    slots[fd] = value;
    Some(fd)
}

/// Install `value` at exactly `fd`, returning the previous entry.
pub fn install_at<T: Slot>(slots: &mut [T], fd: usize, value: T) -> Option<T> {
    let slot = slots.get_mut(fd)?;
    Some(core::mem::replace(slot, value))
}

/// Duplicate `old` into the lowest free descriptor at or above `min`.
///
/// The caller must retain any shared object reference copied with the slot.
pub fn duplicate<T: Slot>(slots: &mut [T], old: usize, min: usize) -> Option<usize> {
    let value = *slots.get(old)?;
    if value.is_free() {
        return None;
    }
    install(slots, min, value)
}

/// Close `fd`, returning the removed payload for object release.
pub fn close<T: Slot>(slots: &mut [T], fd: usize) -> Option<T> {
    let slot = slots.get_mut(fd)?;
    if slot.is_free() {
        return None;
    }
    Some(core::mem::replace(slot, T::EMPTY))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Entry(u16);

    impl Entry {
        const FREE: Self = Self(0);
    }

    impl Slot for Entry {
        const EMPTY: Self = Self::FREE;
        fn is_free(&self) -> bool {
            *self == Self::FREE
        }
    }

    #[test]
    fn finds_installs_and_duplicates() {
        let mut slots = [Entry::FREE; 8];
        slots[0] = Entry(10);
        slots[1] = Entry(11);
        slots[2] = Entry(12);
        assert_eq!(first_free(&slots, 0), Some(3));
        assert_eq!(first_free(&slots, 3), Some(3));
        assert_eq!(install(&mut slots, 3, Entry(13)), Some(3));
        assert_eq!(slots[3], Entry(13));
        assert_eq!(duplicate(&mut slots, 1, 0), Some(4));
        assert_eq!(slots[4], Entry(11));
        assert_eq!(duplicate(&mut slots, 4, 0), Some(5));
        assert_eq!(duplicate(&mut slots, 7, 0), None);
    }

    #[test]
    fn install_at_returns_the_previous_payload() {
        let mut slots = [Entry::FREE; 4];
        slots[2] = Entry(7);
        assert_eq!(install_at(&mut slots, 2, Entry(9)), Some(Entry(7)));
        assert_eq!(slots[2], Entry(9));
        assert_eq!(install_at(&mut slots, 4, Entry(1)), None);
    }

    #[test]
    fn close_clears_only_live_entries() {
        let mut slots = [Entry::FREE; 4];
        slots[1] = Entry(5);
        assert_eq!(close(&mut slots, 1), Some(Entry(5)));
        assert_eq!(slots[1], Entry::FREE);
        assert_eq!(close(&mut slots, 1), None);
        assert_eq!(close(&mut slots, 9), None);
    }
}
