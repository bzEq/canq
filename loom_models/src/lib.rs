//! Loom/permutation models for Canq's lock-free protocols.
//!
//! These are executable models that mirror the atomic handshakes in the
//! kernel.  They are not linked into the kernel: `loom` replaces atomics and
//! locks with instrumented versions and explores thread interleavings.
//!
//! The models are protocol-level, not a refinement proof of the Rust source.

#![cfg(test)]

mod refcount;
mod shootdown;
mod timer;
mod turnstile;
