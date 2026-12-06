//! Host-only tests for architecture-independent kernel modules.
//!
//! `frame_alloc` and `paging_core` are shared with the kernel and the Kani
//! harnesses. Including them by path lets `cargo test` exercise their
//! `#[cfg(test)]` suites on the host without building the bare-metal binary.

#[path = "../../src/frame_alloc.rs"]
pub mod frame_alloc;

#[path = "../../src/paging_core.rs"]
pub mod paging_core;
