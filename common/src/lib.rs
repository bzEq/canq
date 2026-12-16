//! Architecture-independent pieces shared by the RISC-V and x86_64 kernels.
//!
//! The two ports still have separate boot, paging and driver code.  This
//! crate is the first step of unifying them: protocol constants and pure
//! algorithms live here so both kernels cannot drift apart silently.

#![cfg_attr(not(test), no_std)]

pub mod arch;
pub mod boot;
pub mod buddy;
pub mod child_table;
pub mod cpio;
pub mod cpu;
pub mod epoll;
pub mod eventfd;
pub mod fd;
pub mod fork_copy;
pub mod frame_alloc;
pub mod frame_cache;
pub mod frame_refs;
pub mod futex;
pub mod generation;
pub mod irq;
pub mod memfs;
pub mod oom;
pub mod path;
pub mod pi;
pub mod poll;
pub mod process;
pub mod priority;
pub mod pty;
pub mod reap;
pub mod ring;
pub mod runqueue;
pub mod segment;
pub mod shootdown;
pub mod signal;
pub mod signalfd;
pub mod slab;
pub mod syscall;
pub mod task_ref;
pub mod timerfd;
pub mod trap;
pub mod tty;
pub mod turnstile;
pub mod unix_socket;
pub mod va;
pub mod vfs;
pub mod virtio;
pub mod vma;
