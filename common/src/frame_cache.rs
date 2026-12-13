//! Fixed-size per-CPU frame cache.
//!
//! Entries are physical frame addresses.  A cache is owned by one CPU and
//! is only touched with IRQs disabled or under the owning cache lock; no
//! frame may appear in two caches.

#[derive(Clone, Copy, Debug)]
pub struct FrameCache<const N: usize> {
    slots: [usize; N],
    len: usize,
}

impl<const N: usize> FrameCache<N> {
    pub const fn new() -> Self {
        Self {
            slots: [0; N],
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_full(&self) -> bool {
        self.len == N
    }

    pub fn push(&mut self, frame: usize) -> bool {
        if self.len == N {
            return false;
        }
        self.slots[self.len] = frame;
        self.len += 1;
        true
    }

    pub fn pop(&mut self) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        Some(self.slots[self.len])
    }

    pub fn contains(&self, frame: usize) -> bool {
        let mut i = 0;
        while i < self.len {
            if self.slots[i] == frame {
                return true;
            }
            i += 1;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_capacity_and_lifo_order() {
        let mut cache = FrameCache::<2>::new();
        assert!(cache.is_empty());
        assert!(cache.push(1));
        assert!(cache.push(2));
        assert!(!cache.push(3));
        assert!(cache.contains(1) && cache.contains(2) && !cache.contains(3));
        assert_eq!(cache.pop(), Some(2));
        assert_eq!(cache.pop(), Some(1));
        assert_eq!(cache.pop(), None);
    }
}
