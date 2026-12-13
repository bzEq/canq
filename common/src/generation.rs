//! Shared task-slot generation counters.
//!
//! Both schedulers use a fixed table of task slots.  A slot may host a new
//! task after the previous occupant has been reaped, so the slot carries a
//! generation that is bumped on release.  References combine the slot and the
//! generation; a stale reference fails validation instead of naming a new task.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::task_ref::TaskRef;

pub struct GenerationTable<const N: usize> {
    generations: [AtomicU32; N],
}

impl<const N: usize> GenerationTable<N> {
    pub const fn new() -> Self {
        assert!(N <= u16::MAX as usize);
        Self {
            generations: [const { AtomicU32::new(1) }; N],
        }
    }

    /// Current generation of `slot`, or zero for an out-of-range slot.
    pub fn get(&self, slot: usize) -> u32 {
        if slot >= N {
            return 0;
        }
        self.generations[slot].load(Ordering::Acquire)
    }

    /// Handle naming the current occupant of `slot`.
    pub fn handle(&self, slot: usize) -> Option<TaskRef> {
        let generation = self.get(slot);
        (generation != 0).then(|| TaskRef::new(slot as u16, generation))
    }

    /// Advance `slot` after its occupant is released and return the new
    /// generation.  Zero is skipped so it can mark an invalid slot.
    pub fn bump(&self, slot: usize) -> u32 {
        if slot >= N {
            return 0;
        }
        let mut generation = self.generations[slot].load(Ordering::Relaxed);
        loop {
            let next = generation.wrapping_add(1);
            let next = if next == 0 { 1 } else { next };
            match self.generations[slot].compare_exchange_weak(
                generation,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(observed) => generation = observed,
            }
        }
    }

    pub fn validate(&self, task: TaskRef) -> bool {
        !task.is_none() && task.generation != 0 && self.get(task.slot as usize) == task.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_generations_start_at_one() {
        let table = GenerationTable::<4>::new();
        assert_eq!(table.get(0), 1);
        assert_eq!(table.handle(3), Some(TaskRef::new(3, 1)));
        assert_eq!(table.get(4), 0);
        assert_eq!(table.handle(4), None);
        assert!(!table.validate(TaskRef::new(0, 2)));
    }

    #[test]
    fn bump_invalidates_old_handles() {
        let table = GenerationTable::<2>::new();
        let old = table.handle(1).unwrap();
        assert_eq!(table.bump(1), 2);
        assert!(!table.validate(old));
        assert!(table.validate(TaskRef::new(1, 2)));
        assert_eq!(table.bump(1), 3);
    }
}
