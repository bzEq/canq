//! Shared bitmap physical frame allocator.
//!
//! The implementation lives in `canq-common`; this module preserves the
//! kernel-local path used by `frames.rs` and the verification harness.

pub use canq_common::frame_alloc::*;
