//! An intrusive binary min-heap for timer queues.
//!
//! The node layout and the `insert` / `front` / `pop_front` / `erase` API are
//! modeled after NVIDIA stdexec's
//! [`intrusive_heap.hpp`](https://github.com/NVIDIA/stdexec/blob/main/include/exec/detail/intrusive_heap.hpp),
//! but this is an independent implementation: it keeps the same
//! `prev`/`left`/`right` links and complete-tree shape, while sift-up and
//! sift-down are expressed as explicit parent/child swaps.
//!
//! The heap never allocates and never owns nodes.  A node embeds a
//! [`HeapLink`] and is kept alive by the caller; while a node is in a heap it
//! must not move, and its key must not change.  Keep the [`NonNull`] used for
//! insertion and reuse it for `erase`; do not create a new `&mut` reference
//! to a linked node, because that would invalidate the raw pointer held by the
//! heap.  To re-arm a timer, erase it, update the deadline (through the
//! stable pointer or after removing it), and insert it again.
//!
//! ```
//! use core::ptr::NonNull;
//! use intrusive_heap::{HeapLink, HeapNode, IntrusiveHeap};
//!
//! struct Timer {
//!     deadline: u64,
//!     link: HeapLink<Timer>,
//! }
//!
//! // SAFETY: the link is embedded, the timer is pinned, and it is only in
//! // one heap at a time.
//! unsafe impl HeapNode for Timer {
//!     type Key = u64;
//!
//!     fn key(&self) -> &u64 {
//!         &self.deadline
//!     }
//!
//!     fn heap_link(&self) -> &HeapLink<Self> {
//!         &self.link
//!     }
//! }
//!
//! let mut timer = Box::new(Timer {
//!     deadline: 42,
//!     link: HeapLink::new(),
//! });
//! let timer_ptr = NonNull::from(&mut *timer);
//! let mut heap = IntrusiveHeap::new();
//! // SAFETY: the timer is boxed, alive, and not linked anywhere else.
//! unsafe { heap.insert(timer_ptr) };
//! assert_eq!(unsafe { heap.front().unwrap().as_ref().deadline }, 42);
//! assert!(heap.pop_front().is_some());
//! ```
//!
//! Operations:
//!
//! | operation | complexity |
//! |---|---|
//! | `insert` | O(log n) |
//! | `front` | O(1) |
//! | `pop_front` | O(log n) |
//! | `erase` | O(log n) |
//! | `len` / `is_empty` | O(1) |
//!
//! The heap is not internally synchronized.  In the kernel it will live
//! behind an `IrqSpinLock` (or an equivalent timer-queue lock).

#![cfg_attr(not(test), no_std)]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

use core::cell::Cell;
use core::ptr::{self, NonNull};

/// The intrusive links embedded in a heap node.
///
/// `prev` is the parent pointer (not a previous sibling), matching the
/// stdexec layout.  `left` and `right` are the children.  All three are null
/// when the node is not in a heap.
///
/// The links use [`Cell`] so the heap can update them through shared
/// references while the node is stored externally.  A node must only be
/// linked into one heap at a time, and the heap must be externally
/// synchronized.
pub struct HeapLink<T> {
    prev: Cell<*mut T>,
    left: Cell<*mut T>,
    right: Cell<*mut T>,
}

impl<T> HeapLink<T> {
    /// Create an unlinked heap link.  This is a `const fn`, so it can be used
    /// in a `static` node definition.
    pub const fn new() -> Self {
        Self {
            prev: Cell::new(ptr::null_mut()),
            left: Cell::new(ptr::null_mut()),
            right: Cell::new(ptr::null_mut()),
        }
    }

    #[inline]
    fn prev(&self) -> *mut T {
        self.prev.get()
    }

    #[inline]
    fn left(&self) -> *mut T {
        self.left.get()
    }

    #[inline]
    fn right(&self) -> *mut T {
        self.right.get()
    }

    #[inline]
    fn set_prev(&self, node: *mut T) {
        self.prev.set(node);
    }

    #[inline]
    fn set_left(&self, node: *mut T) {
        self.left.set(node);
    }

    #[inline]
    fn set_right(&self, node: *mut T) {
        self.right.set(node);
    }

    #[inline]
    fn is_unlinked(&self) -> bool {
        self.prev().is_null() && self.left().is_null() && self.right().is_null()
    }
}

impl<T> Default for HeapLink<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// A type that can be linked into an [`IntrusiveHeap`].
///
/// # Safety
///
/// Implementors must satisfy all of the following:
///
/// * [`heap_link`](HeapNode::heap_link) returns a link embedded in `self` at
///   an address that does not change while the node is in a heap.
/// * A node is inserted into at most one heap at a time.
/// * The node outlives its membership in the heap; the heap stores raw
///   pointers and does not keep the node alive.
/// * A stable `NonNull` is kept for a linked node, and no new `&mut`
///   reference to that node is created while it is linked.  Reuse the stable
///   pointer for `erase`; a new `&mut` would invalidate the heap's pointer.
/// * The key is not mutated while the node is in the heap.  Erase the node,
///   mutate the key, then insert it again.
pub unsafe trait HeapNode: Sized {
    /// The ordering key (for a timer, usually the deadline).
    type Key: Ord;

    /// Return a reference to the key.
    fn key(&self) -> &Self::Key;

    /// Return the node's embedded links.
    fn heap_link(&self) -> &HeapLink<Self>;
}

/// An intrusive binary min-heap.
///
/// `front()` is the node with the smallest key.  The heap stores raw
/// pointers, so callers must keep inserted nodes alive and pinned.
pub struct IntrusiveHeap<T: HeapNode> {
    root: *mut T,
    len: usize,
}

impl<T: HeapNode> IntrusiveHeap<T> {
    /// Create an empty heap.
    pub const fn new() -> Self {
        Self {
            root: ptr::null_mut(),
            len: 0,
        }
    }

    /// Number of nodes currently in the heap.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the heap is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The smallest-key node, or `None` when the heap is empty.
    #[inline]
    pub fn front(&self) -> Option<NonNull<T>> {
        NonNull::new(self.root)
    }

    /// Insert a node.
    ///
    /// # Safety
    ///
    /// `node` must point to a live, pinned `T` that is not currently in any
    /// heap.  Its links must be unlinked (which [`HeapLink::new`] guarantees
    /// for a fresh node, and `pop_front`/`erase` guarantee for a removed
    /// node).  The caller must keep the node alive until it is popped,
    /// erased, or the heap is cleared/dropped, and must not create a new
    /// `&mut` reference to it while it is linked.
    pub unsafe fn insert(&mut self, node: NonNull<T>) {
        let node = node.as_ptr();
        {
            // SAFETY: the caller guarantees a live node.
            let link = unsafe { Self::node_link(node) };
            debug_assert!(link.is_unlinked(), "node is already linked");
            // Clear defensively in release builds too: stale links from a
            // previous heap must never be followed.
            link.set_prev(ptr::null_mut());
            link.set_left(ptr::null_mut());
            link.set_right(ptr::null_mut());
        }
        // SAFETY: the node is live and now unlinked.
        unsafe { self.append(node) };
        // SAFETY: the node is in the tree.
        unsafe { self.sift_up(node) };
    }

    /// Remove and return the smallest-key node.
    ///
    /// The returned node's links are cleared, so it can be inserted again.
    pub fn pop_front(&mut self) -> Option<NonNull<T>> {
        let old = self.root;
        if old.is_null() {
            return None;
        }

        if self.len == 1 {
            self.root = ptr::null_mut();
            self.len = 0;
            // SAFETY: `old` is the live root node.
            unsafe { Self::clear_links(old) };
            return NonNull::new(old);
        }

        // SAFETY: len >= 2 and the tree is valid.
        let last = unsafe { self.remove_last() };
        self.len -= 1;

        // SAFETY: `old` and `last` are live nodes; `last` was just detached
        // from its old position and is about to replace the root.
        let (left, right) = unsafe {
            let old_link = Self::node_link(old);
            (old_link.left(), old_link.right())
        };
        unsafe {
            let last_link = Self::node_link(last);
            last_link.set_prev(ptr::null_mut());
            last_link.set_left(left);
            last_link.set_right(right);
        }
        if !left.is_null() {
            // SAFETY: `left` is a live child of the old root.
            unsafe { Self::node_link(left) }.set_prev(last);
        }
        if !right.is_null() {
            // SAFETY: `right` is a live child of the old root.
            unsafe { Self::node_link(right) }.set_prev(last);
        }

        self.root = last;
        // SAFETY: the new root is linked and the heap property may be broken.
        unsafe { self.sift_down(last) };
        // SAFETY: `old` is detached; clear its links for reuse.
        unsafe { Self::clear_links(old) };
        NonNull::new(old)
    }

    /// Remove a specific node.
    ///
    /// Returns `false` if the node is not in this heap.  On success the
    /// node's links are cleared and it can be inserted again.
    ///
    /// # Safety
    ///
    /// `node` must point to a live `T`, and it must be the same stable
    /// pointer used for insertion (or an equivalent pointer that has not
    /// been invalidated by a newer `&mut`).  If it is in a heap, it must be
    /// this heap; passing a node with a stale non-null parent from another
    /// heap is undefined behavior.
    pub unsafe fn erase(&mut self, node: NonNull<T>) -> bool {
        let node = node.as_ptr();
        if self.root.is_null() {
            return false;
        }

        // SAFETY: the caller guarantees a live node.
        let link = unsafe { Self::node_link(node) };
        // The stdexec membership test: the root has a null parent, every
        // other member has a non-null parent, and a removed node is unlinked.
        if link.prev().is_null() && node != self.root {
            return false;
        }
        debug_assert!(self.len > 0);

        if self.len == 1 {
            debug_assert_eq!(node, self.root);
            self.root = ptr::null_mut();
            self.len = 0;
            // SAFETY: `node` is the live root.
            unsafe { Self::clear_links(node) };
            return true;
        }

        // SAFETY: len >= 2 and the tree is valid.
        let last = unsafe { self.remove_last() };
        self.len -= 1;

        if last == node {
            // The erased node was the last leaf; it is already detached.
            // SAFETY: `node` is live and detached.
            unsafe { Self::clear_links(node) };
            return true;
        }

        // SAFETY: `node` is still in the tree (unless it was the last leaf,
        // handled above) and `last` is a detached leaf.
        let (parent, left, right) = unsafe {
            let node_link = Self::node_link(node);
            (node_link.prev(), node_link.left(), node_link.right())
        };

        // Replace `node` with `last`.  If `last` was a direct child of
        // `node`, remove_last() already cleared that child link, so `left`
        // and `right` here cannot contain `last`.
        debug_assert_ne!(parent, last);
        unsafe {
            let last_link = Self::node_link(last);
            last_link.set_prev(parent);
            last_link.set_left(left);
            last_link.set_right(right);
        }
        if !left.is_null() {
            // SAFETY: `left` is a live child of `node`.
            unsafe { Self::node_link(left) }.set_prev(last);
        }
        if !right.is_null() {
            // SAFETY: `right` is a live child of `node`.
            unsafe { Self::node_link(right) }.set_prev(last);
        }

        if parent.is_null() {
            self.root = last;
        } else {
            // SAFETY: `parent` is a live member of the tree.
            let parent_link = unsafe { Self::node_link(parent) };
            if parent_link.left() == node {
                parent_link.set_left(last);
            } else {
                debug_assert_eq!(parent_link.right(), node);
                parent_link.set_right(last);
            }
        }

        // The replacement may be smaller than its new parent or larger than
        // one of its new children; only one direction can be needed.
        let needs_up = !parent.is_null() && unsafe { Self::key_less(last, parent) };
        // SAFETY: `node` is detached; clear its links for reuse.
        unsafe { Self::clear_links(node) };
        if needs_up {
            // SAFETY: `last` is linked in the tree.
            unsafe { self.sift_up(last) };
        } else {
            // SAFETY: `last` is linked in the tree.
            unsafe { self.sift_down(last) };
        }
        true
    }

    /// Remove every node, clearing each node's links.
    pub fn clear(&mut self) {
        while self.pop_front().is_some() {}
    }

    // ---- internal tree operations ----------------------------------------

    /// # Safety
    /// `node` must point to a live `T`.
    #[inline]
    unsafe fn node_link<'a>(node: *mut T) -> &'a HeapLink<T> {
        // SAFETY: the caller guarantees the node is live for the duration of
        // the returned reference.
        unsafe { (*node).heap_link() }
    }

    /// # Safety
    /// `a` and `b` must point to live nodes.
    #[inline]
    unsafe fn key_less(a: *mut T, b: *mut T) -> bool {
        // SAFETY: the caller guarantees both nodes are live.
        unsafe { (*a).key() < (*b).key() }
    }

    /// # Safety
    /// `node` must point to a live node.
    #[inline]
    unsafe fn clear_links(node: *mut T) {
        // SAFETY: the caller guarantees a live node.
        let link = unsafe { Self::node_link(node) };
        link.set_prev(ptr::null_mut());
        link.set_left(ptr::null_mut());
        link.set_right(ptr::null_mut());
    }

    /// Append `node` at the next complete-tree position (index `len + 1`).
    ///
    /// # Safety
    /// `node` must be live, unlinked, and the heap must not be full.
    unsafe fn append(&mut self, node: *mut T) {
        let index = self
            .len
            .checked_add(1)
            .expect("intrusive heap length overflow");

        if index == 1 {
            self.root = node;
            self.len = 1;
            return;
        }

        // Navigate from the root to the parent of `index`, using the bits of
        // the parent index below its most significant bit.
        let parent_index = index >> 1;
        let mut parent = self.root;
        let mut mask = highest_power_of_two(parent_index) >> 1;
        while mask != 0 {
            // SAFETY: `parent` is a live member of the complete tree.
            let link = unsafe { Self::node_link(parent) };
            parent = if parent_index & mask != 0 {
                link.right()
            } else {
                link.left()
            };
            debug_assert!(!parent.is_null(), "complete tree is corrupt");
            mask >>= 1;
        }

        // SAFETY: `parent` is live and the new position is its left or right
        // child, which must be empty in a complete tree.
        let link = unsafe { Self::node_link(parent) };
        if index & 1 == 0 {
            debug_assert!(link.left().is_null());
            link.set_left(node);
        } else {
            debug_assert!(link.right().is_null());
            link.set_right(node);
        }
        // SAFETY: `node` is live.
        unsafe { Self::node_link(node) }.set_prev(parent);
        self.len = index;
    }

    /// Detach and return the last leaf (index `len`, len >= 2).
    ///
    /// # Safety
    /// The heap must contain at least two valid nodes.
    unsafe fn remove_last(&mut self) -> *mut T {
        debug_assert!(self.len >= 2);
        let index = self.len;
        let parent_index = index >> 1;
        let mut parent = self.root;
        let mut mask = highest_power_of_two(parent_index) >> 1;
        while mask != 0 {
            // SAFETY: `parent` is a live member of the complete tree.
            let link = unsafe { Self::node_link(parent) };
            parent = if parent_index & mask != 0 {
                link.right()
            } else {
                link.left()
            };
            debug_assert!(!parent.is_null(), "complete tree is corrupt");
            mask >>= 1;
        }

        // SAFETY: `parent` is live and has the last leaf as a child.
        let link = unsafe { Self::node_link(parent) };
        let last = if index & 1 == 0 {
            link.left()
        } else {
            link.right()
        };
        debug_assert!(!last.is_null());
        if index & 1 == 0 {
            link.set_left(ptr::null_mut());
        } else {
            link.set_right(ptr::null_mut());
        }
        // SAFETY: `last` is live and now detached.
        unsafe { Self::node_link(last) }.set_prev(ptr::null_mut());
        last
    }

    /// Swap a parent with one of its direct children, preserving the
    /// complete-tree shape.  After the swap the child is at the parent's old
    /// position and the parent is at the child's old position.
    ///
    /// # Safety
    /// `parent` and `child` must be live, and `child` must be the left or
    /// right child of `parent`.
    unsafe fn swap_parent_child(&mut self, parent: *mut T, child: *mut T) {
        debug_assert!(!parent.is_null() && !child.is_null());

        // SAFETY: both nodes are live and directly linked.
        let parent_link = unsafe { Self::node_link(parent) };
        let child_link = unsafe { Self::node_link(child) };

        let grand = parent_link.prev();
        let child_is_left = parent_link.left() == child;
        debug_assert!(child_is_left || parent_link.right() == child);
        let sibling = if child_is_left {
            parent_link.right()
        } else {
            parent_link.left()
        };
        let child_left = child_link.left();
        let child_right = child_link.right();

        // The child takes the parent's position.
        child_link.set_prev(grand);
        if child_is_left {
            child_link.set_left(parent);
            child_link.set_right(sibling);
        } else {
            child_link.set_left(sibling);
            child_link.set_right(parent);
        }

        // The parent takes the child's old position and keeps the child's
        // old subtrees.
        parent_link.set_left(child_left);
        parent_link.set_right(child_right);
        parent_link.set_prev(child);

        if !sibling.is_null() {
            // SAFETY: `sibling` is a live child of the old parent.
            unsafe { Self::node_link(sibling) }.set_prev(child);
        }
        if !child_left.is_null() {
            // SAFETY: `child_left` is a live child of the old child.
            unsafe { Self::node_link(child_left) }.set_prev(parent);
        }
        if !child_right.is_null() {
            // SAFETY: `child_right` is a live child of the old child.
            unsafe { Self::node_link(child_right) }.set_prev(parent);
        }

        if grand.is_null() {
            self.root = child;
        } else {
            // SAFETY: `grand` is a live member of the tree.
            let grand_link = unsafe { Self::node_link(grand) };
            if grand_link.left() == parent {
                grand_link.set_left(child);
            } else {
                debug_assert_eq!(grand_link.right(), parent);
                grand_link.set_right(child);
            }
        }
    }

    /// Restore the heap property upward from `node`.
    ///
    /// # Safety
    /// `node` must be a live member of this heap.
    unsafe fn sift_up(&mut self, node: *mut T) {
        loop {
            // SAFETY: `node` is live and linked.
            let parent = unsafe { Self::node_link(node) }.prev();
            if parent.is_null() {
                return;
            }
            // SAFETY: both nodes are live.
            if !unsafe { Self::key_less(node, parent) } {
                return;
            }
            // SAFETY: `parent` is the direct parent of `node`.
            unsafe { self.swap_parent_child(parent, node) };
            // `node` is now at the parent's old position; continue upward.
        }
    }

    /// Restore the heap property downward from `node`.
    ///
    /// # Safety
    /// `node` must be a live member of this heap.
    unsafe fn sift_down(&mut self, node: *mut T) {
        loop {
            // SAFETY: `node` is live and linked.
            let (left, right) = unsafe {
                let link = Self::node_link(node);
                (link.left(), link.right())
            };

            let child = if left.is_null() {
                if right.is_null() {
                    return;
                }
                right
            } else if right.is_null() {
                left
            } else {
                // SAFETY: both children are live.
                if unsafe { Self::key_less(right, left) } {
                    right
                } else {
                    left
                }
            };

            // SAFETY: the child is live.
            if !unsafe { Self::key_less(child, node) } {
                return;
            }
            // SAFETY: `child` is a direct child of `node`.
            unsafe { self.swap_parent_child(node, child) };
            // `node` is now at the child's old position; continue downward.
        }
    }
}

impl<T: HeapNode> Default for IntrusiveHeap<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: HeapNode> Drop for IntrusiveHeap<T> {
    fn drop(&mut self) {
        // Leave every node unlinked so it can be reused or dropped safely.
        self.clear();
    }
}

/// Largest power of two less than or equal to `n` (n >= 1).
#[inline]
fn highest_power_of_two(n: usize) -> usize {
    debug_assert!(n > 0);
    1usize << (usize::BITS - 1 - n.leading_zeros())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::boxed::Box;
    use std::vec::Vec;

    struct TestNode {
        key: u64,
        id: usize,
        link: HeapLink<TestNode>,
    }

    impl TestNode {
        fn new(key: u64, id: usize) -> Box<Self> {
            Box::new(Self {
                key,
                id,
                link: HeapLink::new(),
            })
        }
    }

    unsafe impl HeapNode for TestNode {
        type Key = u64;

        fn key(&self) -> &u64 {
            &self.key
        }

        fn heap_link(&self) -> &HeapLink<Self> {
            &self.link
        }
    }

    /// Take one stable pointer per node.  Tests must not create new `&mut`
    /// references to a linked node afterwards: that would invalidate the
    /// pointer stored in the heap (and is exactly the aliasing rule Miri
    /// checks).
    fn node_ptrs(nodes: &mut [Box<TestNode>]) -> Vec<NonNull<TestNode>> {
        nodes
            .iter_mut()
            .map(|node| NonNull::from(&mut **node))
            .collect()
    }

    fn key(node: NonNull<TestNode>) -> u64 {
        // SAFETY: the test keeps every node alive for the whole test.
        unsafe { node.as_ref().key }
    }

    fn drain(heap: &mut IntrusiveHeap<TestNode>) -> Vec<u64> {
        let mut out = Vec::new();
        while let Some(node) = heap.pop_front() {
            out.push(key(node));
        }
        out
    }

    #[test]
    fn empty_heap() {
        let mut heap: IntrusiveHeap<TestNode> = IntrusiveHeap::new();
        assert!(heap.is_empty());
        assert_eq!(heap.len(), 0);
        assert!(heap.front().is_none());
        assert!(heap.pop_front().is_none());
    }

    #[test]
    fn insert_pop_is_sorted() {
        let mut nodes: Vec<Box<TestNode>> = (0..64)
            .map(|i| TestNode::new((i * 37 % 101) as u64, i))
            .collect();
        let ptrs = node_ptrs(&mut nodes);
        let mut heap = IntrusiveHeap::new();
        for &node in &ptrs {
            // SAFETY: nodes are boxed, pinned, and inserted once.
            unsafe { heap.insert(node) };
        }
        assert_eq!(heap.len(), 64);

        let out = drain(&mut heap);
        assert_eq!(out.len(), 64);
        assert!(out.windows(2).all(|w| w[0] <= w[1]));
        assert!(heap.is_empty());

        // Popped nodes are unlinked and no longer erasable.
        for &node in &ptrs {
            // SAFETY: nodes are still alive.
            assert!(!unsafe { heap.erase(node) });
        }
    }

    #[test]
    fn erase_every_position() {
        for erased in 0..16 {
            let mut nodes: Vec<Box<TestNode>> = (0..16)
                .map(|i| TestNode::new((i * 13 % 31) as u64, i))
                .collect();
            let ptrs = node_ptrs(&mut nodes);
            let mut heap = IntrusiveHeap::new();
            for &node in &ptrs {
                // SAFETY: nodes are boxed and inserted once.
                unsafe { heap.insert(node) };
            }

            // SAFETY: the node is a live member.
            assert!(unsafe { heap.erase(ptrs[erased]) });
            // A second erase must fail.
            // SAFETY: the node is live but no longer a member.
            assert!(!unsafe { heap.erase(ptrs[erased]) });

            let mut expected: Vec<u64> = ptrs
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != erased)
                .map(|(_, &node)| key(node))
                .collect();
            expected.sort();
            assert_eq!(drain(&mut heap), expected);
        }
    }

    #[test]
    fn erase_not_in_heap() {
        let mut nodes: Vec<Box<TestNode>> = (0..4).map(|i| TestNode::new(i as u64, i)).collect();
        let ptrs = node_ptrs(&mut nodes);
        let mut heap: IntrusiveHeap<TestNode> = IntrusiveHeap::new();
        // SAFETY: node is alive.
        assert!(!unsafe { heap.erase(ptrs[0]) });

        // SAFETY: node is boxed and inserted once.
        unsafe { heap.insert(ptrs[0]) };
        // SAFETY: node is a live member.
        assert!(unsafe { heap.erase(ptrs[0]) });
        // SAFETY: node is alive but no longer a member.
        assert!(!unsafe { heap.erase(ptrs[0]) });
        assert!(heap.is_empty());
    }

    #[test]
    fn reinsert_after_pop_and_erase() {
        let mut nodes: Vec<Box<TestNode>> = (0..8)
            .map(|i| TestNode::new((i * 7 % 11) as u64, i))
            .collect();
        let ptrs = node_ptrs(&mut nodes);
        let mut heap = IntrusiveHeap::new();
        for &node in &ptrs {
            // SAFETY: nodes are boxed and inserted once.
            unsafe { heap.insert(node) };
        }

        // Pop the minimum, then put the same node back with a larger key.
        let first = heap.pop_front().unwrap();
        // SAFETY: `first` is alive, unlinked, and the test owns it.  Writing
        // through the stable pointer does not create a new `&mut` alias.
        unsafe { (*first.as_ptr()).key = 100 };
        // SAFETY: `first` is alive and unlinked.
        unsafe { heap.insert(first) };

        // Erase one arbitrary node and reinsert it with the same pointer.
        // SAFETY: node 4 is a live member.
        assert!(unsafe { heap.erase(ptrs[4]) });
        // SAFETY: node 4 is alive and unlinked.
        unsafe { heap.insert(ptrs[4]) };

        let mut expected: Vec<u64> = ptrs.iter().map(|&node| key(node)).collect();
        expected.sort();
        assert_eq!(drain(&mut heap), expected);
    }

    #[test]
    fn duplicate_keys() {
        let mut nodes: Vec<Box<TestNode>> = (0..10).map(|i| TestNode::new(7, i)).collect();
        let ptrs = node_ptrs(&mut nodes);
        let mut heap = IntrusiveHeap::new();
        for &node in &ptrs {
            // SAFETY: nodes are boxed and inserted once.
            unsafe { heap.insert(node) };
        }
        assert_eq!(heap.len(), 10);
        let out = drain(&mut heap);
        assert_eq!(out, std::vec![7; 10]);
    }

    #[test]
    fn clear_and_reuse() {
        let mut nodes: Vec<Box<TestNode>> = (0..10)
            .map(|i| TestNode::new((i * 3 % 17) as u64, i))
            .collect();
        let ptrs = node_ptrs(&mut nodes);
        let mut heap = IntrusiveHeap::new();
        for &node in &ptrs {
            // SAFETY: nodes are boxed and inserted once.
            unsafe { heap.insert(node) };
        }
        heap.clear();
        assert!(heap.is_empty());

        // All nodes must be unlinked and reusable.
        for &node in &ptrs {
            // SAFETY: nodes are boxed and now unlinked.
            unsafe { heap.insert(node) };
        }
        let mut expected: Vec<u64> = ptrs.iter().map(|&node| key(node)).collect();
        expected.sort();
        assert_eq!(drain(&mut heap), expected);
    }

    #[test]
    fn drop_unlinks_nodes() {
        let mut nodes: Vec<Box<TestNode>> = (0..10)
            .map(|i| TestNode::new((i * 5 % 13) as u64, i))
            .collect();
        let ptrs = node_ptrs(&mut nodes);
        {
            let mut heap = IntrusiveHeap::new();
            for &node in &ptrs {
                // SAFETY: nodes are boxed and inserted once.
                unsafe { heap.insert(node) };
            }
        }

        // The dropped heap must have cleared every link.
        let mut heap = IntrusiveHeap::new();
        for &node in &ptrs {
            // SAFETY: nodes are boxed and unlinked by Drop.
            unsafe { heap.insert(node) };
        }
        assert_eq!(heap.len(), 10);
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            // xorshift64*
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
    }

    fn random_run(seed: u64) {
        const N: usize = 32;
        const STEPS: usize = 4000;

        let mut rng = Rng(seed);
        let mut nodes: Vec<Box<TestNode>> = (0..N)
            .map(|i| TestNode::new(rng.next() % 1000, i))
            .collect();
        let ptrs = node_ptrs(&mut nodes);
        let mut in_heap = std::vec![false; N];
        let mut model: Vec<u64> = Vec::new();
        let mut heap = IntrusiveHeap::new();

        for _ in 0..STEPS {
            match rng.next() % 4 {
                0 | 1 => {
                    // Find an inactive node and insert it.
                    let mut tries = 0;
                    while tries < N {
                        let i = (rng.next() as usize) % N;
                        if !in_heap[i] {
                            // SAFETY: the node is boxed, alive, and inactive.
                            unsafe { heap.insert(ptrs[i]) };
                            in_heap[i] = true;
                            model.push(key(ptrs[i]));
                            break;
                        }
                        tries += 1;
                    }
                }
                2 => {
                    // Erase a random active node.
                    let mut tries = 0;
                    while tries < N {
                        let i = (rng.next() as usize) % N;
                        if in_heap[i] {
                            // SAFETY: the node is a live member.
                            assert!(unsafe { heap.erase(ptrs[i]) });
                            in_heap[i] = false;
                            let k = key(ptrs[i]);
                            let pos = model.iter().position(|&x| x == k).unwrap();
                            model.remove(pos);
                            break;
                        }
                        tries += 1;
                    }
                }
                _ => {
                    if let Some(node) = heap.pop_front() {
                        let k = key(node);
                        // SAFETY: the popped node is alive.
                        let i = unsafe { node.as_ref().id };
                        assert!(in_heap[i]);
                        in_heap[i] = false;
                        let pos = model.iter().position(|&x| x == k).unwrap();
                        model.remove(pos);
                    }
                }
            }

            assert_eq!(heap.len(), model.len());
            assert_eq!(heap.is_empty(), model.is_empty());
            if let Some(front) = heap.front() {
                assert_eq!(key(front), *model.iter().min().unwrap());
            }
        }

        let mut out = Vec::new();
        while let Some(node) = heap.pop_front() {
            let k = key(node);
            // SAFETY: the popped node is alive.
            let i = unsafe { node.as_ref().id };
            assert!(in_heap[i]);
            in_heap[i] = false;
            out.push(k);
        }
        let mut expected = model;
        expected.sort();
        assert_eq!(out.len(), expected.len());
        assert!(out.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(out, expected);
        assert!(in_heap.iter().all(|&b| !b));
    }

    #[test]
    fn random_operations_match_model() {
        for seed in [
            0x9E37_79B9_7F4A_7C15,
            0x1234_5678_9ABC_DEF0,
            0xD1B5_4A32_D192_ED03,
        ] {
            random_run(seed);
        }
    }
}
