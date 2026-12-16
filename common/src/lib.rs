//! Architecture-independent protocols and data structures shared by the
//! RISC-V and x86_64 kernels.
//!
//! Kernel policy such as scheduler, process, VFS, syscall and IPC state
//! machines lives in the layered `kernel-core` crate.  This bottom crate
//! keeps only pure protocols, allocator structures and architecture-neutral
//! contracts so both kernels cannot drift apart silently.

#![cfg_attr(not(test), no_std)]

pub mod arch;
pub mod boot;
pub mod buddy;
pub mod child_table;
pub mod cpio;
pub mod cpu;
pub mod fork_copy;
pub mod frame_alloc;
pub mod frame_cache;
pub mod frame_refs;
pub mod generation;
pub mod irq;
pub mod path;
pub mod priority;
pub mod ring;
pub mod segment;
pub mod shootdown;
pub mod signal;
pub mod slab;
pub mod task_ref;
pub mod trap;
pub mod tty;
pub mod va;
pub mod virtio;
