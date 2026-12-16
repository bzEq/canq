//! Architecture-independent kernel policy shared by the Canq ports.
//!
//! Scheduler, process, VFS, descriptor, syscall and IPC state machines live
//! here.  The lower-level protocols, allocators and data structures they use
//! stay in `canq-common`.

#![cfg_attr(not(test), no_std)]

pub mod syscall;
pub mod vfs;
pub mod memfs;
pub mod fd;
pub mod poll;
pub mod process;
pub mod runqueue;
pub mod turnstile;
pub mod pi;
pub mod futex;
pub mod eventfd;
pub mod timerfd;
pub mod signalfd;
pub mod epoll;
pub mod unix_socket;
pub mod pty;
pub mod reap;
pub mod oom;
pub mod vma;
