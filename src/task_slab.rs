//! Slab allocator for `Task` structs.
//!
//! Slabs are carved from the bump heap on demand. Freed objects are pushed
//! onto an intrusive free list that reuses the first word of the object;
//! the slot is fully initialized again by `sched::alloc_task_struct`.
//!
//! Only a joined task is returned to the slab. Detached tasks, and tasks
//! that exit without a joiner, keep their slot until reboot.

use core::ptr;

use crate::sched::Task;
use crate::sync::IrqSpinLock;

const OBJECTS_PER_SLAB: usize = 16;
const SLAB_BYTES: usize = core::mem::size_of::<Task>() * OBJECTS_PER_SLAB;

struct FreeList {
    head: *mut Task,
    free: usize,
    allocated: usize,
    slabs: usize,
    slab_bytes: usize,
}

static FREE: IrqSpinLock<FreeList> = IrqSpinLock::new(FreeList {
    head: ptr::null_mut(),
    free: 0,
    allocated: 0,
    slabs: 0,
    slab_bytes: 0,
});

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub free: usize,
    pub allocated: usize,
    pub slabs: usize,
    pub slab_bytes: usize,
}

pub fn stats() -> Stats {
    let list = FREE.lock();
    Stats {
        free: list.free,
        allocated: list.allocated,
        slabs: list.slabs,
        slab_bytes: list.slab_bytes,
    }
}

fn push_locked(list: &mut FreeList, task: *mut Task) {
    // SAFETY: the task is dead and off every scheduler list; its first word
    // is free for the free-list link until the slot is allocated again.
    unsafe { *(task as *mut *mut Task) = list.head };
    list.head = task;
    list.free += 1;
}

fn grow(list: &mut FreeList) {
    let base = crate::alloc::alloc_bytes(SLAB_BYTES, core::mem::align_of::<Task>()) as *mut Task;
    list.slabs += 1;
    list.slab_bytes += SLAB_BYTES;
    for index in 0..OBJECTS_PER_SLAB {
        // SAFETY: `base` points at `SLAB_BYTES` of heap memory aligned for
        // `Task`, so each object is in bounds and correctly aligned.
        push_locked(list, unsafe { base.add(index) });
    }
}

/// Allocate one uninitialized task slot. The caller must initialize it.
pub fn alloc() -> *mut Task {
    let mut list = FREE.lock();
    if list.head.is_null() {
        grow(&mut list);
    }
    let task = list.head;
    debug_assert!(!task.is_null());
    // SAFETY: `task` was placed on the free list by `push_locked`.
    unsafe { list.head = *(task as *mut *mut Task) };
    list.free -= 1;
    list.allocated += 1;
    task
}

/// Return a joined, fully reaped task slot to the slab.
pub fn free(task: *mut Task) {
    debug_assert!(!task.is_null());
    let mut list = FREE.lock();
    push_locked(&mut list, task);
    list.allocated -= 1;
}
