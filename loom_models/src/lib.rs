//! Loom/permutation models for Canq's lock-free protocols.
//!
//! The refcount and shootdown tests compile the kernel's source directly;
//! `cfg(loom)` selects instrumented atomics while the tests supply threads.
//! Timer and turnstile remain protocol mirrors because their kernel code is
//! coupled to the intrusive heap, runqueues and scheduler.
//!
//! None of this is linked into the kernel.  The models explore interleavings;
//! they are not a refinement proof of the full Rust source.

#![cfg(test)]

mod refcount;
mod shootdown;
mod timer;
mod turnstile;
