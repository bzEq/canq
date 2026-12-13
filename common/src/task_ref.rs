//! Generation-tagged task-slot references.
//!
//! A scheduler slot can be reused after a task exits.  Handles stored in a
//! turnstile or another asynchronous structure must not silently refer to the
//! new occupant, so every reference carries the slot generation observed when
//! it was created.

/// Sentinel stored in task links that have no successor.
pub const NONE: TaskRef = TaskRef {
    slot: u16::MAX,
    generation: 0,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskRef {
    pub slot: u16,
    pub generation: u32,
}

impl TaskRef {
    pub const NONE: Self = NONE;

    pub const fn new(slot: u16, generation: u32) -> Self {
        Self { slot, generation }
    }

    pub const fn slot(self) -> u16 {
        self.slot
    }

    pub const fn generation(self) -> u32 {
        self.generation
    }

    pub const fn matches(self, generation: u32) -> bool {
        self.generation == generation
    }

    pub const fn is_none(self) -> bool {
        self.slot == u16::MAX
    }

    /// Pack the handle into an atomic word.  Zero represents [`TaskRef::NONE`].
    pub const fn to_bits(self) -> u64 {
        if self.is_none() {
            0
        } else {
            ((self.generation as u64) << 32) | (self.slot as u64 + 1)
        }
    }

    pub const fn from_bits(bits: u64) -> Self {
        if bits == 0 {
            NONE
        } else {
            Self {
                slot: (bits as u16).wrapping_sub(1),
                generation: (bits >> 32) as u32,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_generation_does_not_match() {
        let task = TaskRef::new(7, 3);
        assert_eq!(task.slot(), 7);
        assert!(task.matches(3));
        assert!(!task.matches(4));
        assert_eq!(task, TaskRef::new(7, 3));
        assert_ne!(task, TaskRef::new(7, 4));
    }

    #[test]
    fn bits_round_trip_and_reserve_zero() {
        let task = TaskRef::new(255, 9);
        assert_eq!(TaskRef::from_bits(task.to_bits()), task);
        assert_eq!(TaskRef::NONE.to_bits(), 0);
        assert_eq!(TaskRef::from_bits(0), TaskRef::NONE);
        assert!(TaskRef::NONE.is_none());
    }
}
