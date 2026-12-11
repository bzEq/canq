//! Architecture-independent fork page-copy sequencing.
//!
//! Fork walks every page in every VMA, shares the physical frame, optionally
//! write-protects the parent and installs the child leaf.  The locking and
//! PTE encoding differ between Sv39 and 4-level x86 paging, but the order of
//! operations and the rollback rule do not: a frame whose extra reference was
//! taken must be released if installing the child leaf fails.
//!
//! Backends implement [`ForkBackend`]; the caller still owns VMA iteration,
//! metadata copying, child-root construction and the final TLB shootdown.

use crate::frame_alloc::FRAME_SIZE;

#[derive(Clone, Copy, Debug)]
pub struct PreparedPage<L: Copy> {
    /// Physical address of the shared frame.
    pub pa: usize,
    /// Architecture leaf value or flags to install in the child.
    pub leaf: L,
    /// Whether `prepare_page` took an extra frame reference.
    pub shared: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Prepare<L: Copy> {
    /// No leaf is installed at this virtual address.
    Skip,
    /// The page is ready to install in the child.
    Ready(PreparedPage<L>),
    /// The parent transition failed; fork must abort.
    Failed,
}

pub trait ForkBackend {
    type Leaf: Copy;

    /// Prepare one source page, including the parent-side COW transition.
    fn prepare_page(&mut self, va: usize) -> Prepare<Self::Leaf>;

    /// Install a prepared page in the child address space.
    fn map_child(&mut self, va: usize, page: PreparedPage<Self::Leaf>) -> bool;

    /// Drop the reference taken by `prepare_page` when the child install
    /// fails.
    fn release_frame(&mut self, pa: usize);
}

/// Copy one virtual page into the child.
///
/// Returns false after a fatal parent transition or child-map failure.  A
/// frame shared by the failed page is released before returning.
pub fn copy_page<B: ForkBackend>(backend: &mut B, va: usize) -> bool {
    match backend.prepare_page(va) {
        Prepare::Skip => true,
        Prepare::Failed => false,
        Prepare::Ready(page) => {
            let pa = page.pa;
            let shared = page.shared;
            if !backend.map_child(va, page) {
                if shared {
                    backend.release_frame(pa);
                }
                false
            } else {
                true
            }
        }
    }
}

/// Copy every page in `[start, end)` into the child.
pub fn copy_pages<B: ForkBackend>(backend: &mut B, start: usize, end: usize) -> bool {
    let mut va = start;
    while va < end {
        if !copy_page(backend, va) {
            return false;
        }
        va += FRAME_SIZE;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Action {
        Skip,
        Ready { pa: usize, leaf: u32 },
        Failed,
    }

    struct Mock {
        actions: [Action; 4],
        next: usize,
        mapped: [Option<(usize, usize, u32)>; 4],
        mapped_len: usize,
        released: [Option<usize>; 4],
        released_len: usize,
        fail_map_at: Option<usize>,
    }

    impl Mock {
        fn new(actions: [Action; 4]) -> Self {
            Self {
                actions,
                next: 0,
                mapped: [None; 4],
                mapped_len: 0,
                released: [None; 4],
                released_len: 0,
                fail_map_at: None,
            }
        }
    }

    impl ForkBackend for Mock {
        type Leaf = u32;

        fn prepare_page(&mut self, _va: usize) -> Prepare<u32> {
            let action = self.actions[self.next];
            self.next += 1;
            match action {
                Action::Skip => Prepare::Skip,
                Action::Ready { pa, leaf } => Prepare::Ready(PreparedPage {
                    pa,
                    leaf,
                    shared: true,
                }),
                Action::Failed => Prepare::Failed,
            }
        }

        fn map_child(&mut self, va: usize, page: PreparedPage<u32>) -> bool {
            if self.fail_map_at == Some(self.next) {
                return false;
            }
            self.mapped[self.mapped_len] = Some((va, page.pa, page.leaf));
            self.mapped_len += 1;
            true
        }

        fn release_frame(&mut self, pa: usize) {
            self.released[self.released_len] = Some(pa);
            self.released_len += 1;
        }
    }

    #[test]
    fn copies_present_pages_in_order() {
        let mut mock = Mock::new([
            Action::Ready { pa: 0x1000, leaf: 1 },
            Action::Skip,
            Action::Ready { pa: 0x2000, leaf: 2 },
            Action::Ready { pa: 0x3000, leaf: 3 },
        ]);
        assert!(copy_pages(&mut mock, 0x4000, 0x4000 + 4 * FRAME_SIZE));
        assert_eq!(mock.mapped_len, 3);
        assert_eq!(mock.mapped[0], Some((0x4000, 0x1000, 1)));
        assert_eq!(mock.mapped[1], Some((0x6000, 0x2000, 2)));
        assert_eq!(mock.mapped[2], Some((0x7000, 0x3000, 3)));
    }

    #[test]
    fn failed_parent_transition_aborts() {
        let mut mock = Mock::new([
            Action::Ready { pa: 0x1000, leaf: 1 },
            Action::Failed,
            Action::Skip,
            Action::Skip,
        ]);
        assert!(!copy_pages(&mut mock, 0x4000, 0x4000 + 4 * FRAME_SIZE));
        assert_eq!(mock.mapped_len, 1);
        assert_eq!(mock.released_len, 0);
    }

    #[test]
    fn child_map_failure_releases_shared_frame() {
        let mut mock = Mock::new([
            Action::Ready { pa: 0x1000, leaf: 1 },
            Action::Skip,
            Action::Skip,
            Action::Skip,
        ]);
        mock.fail_map_at = Some(1);
        assert!(!copy_pages(&mut mock, 0x4000, 0x4000 + 4 * FRAME_SIZE));
        assert_eq!(mock.mapped_len, 0);
        assert_eq!(mock.released[0], Some(0x1000));
    }
}
