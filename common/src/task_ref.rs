//! Generation-tagged task-slot references.
//!
//! A scheduler slot can be reused after a task exits.  Handles stored in a
//! turnstile or another asynchronous structure must not silently refer to the
//! new occupant, so every reference carries the slot generation observed when
//! it was created.

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskRef {
    pub slot: u16,
    pub generation: u32,
}

impl TaskRef {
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
}
