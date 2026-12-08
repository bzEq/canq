//! Cooperative kernel-thread scheduler (BSP bring-up).
//!
//! This first step establishes per-task kernel stacks, context switching and
//! round-robin yielding on the BSP.  Timer preemption, user tasks and AP
//! scheduling arrive with the next scheduler stage.

use core::arch::global_asm;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::sync::SyncUnsafeCell;
use crate::{cpu, frames, vmalloc};

const MAX_TASKS: usize = 8;
const STACK_PAGES: usize = 4;

global_asm!(
    r#"
    .section .text
    .global task_context_switch
task_context_switch:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov [rdi], rsp
    mov rsp, rsi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

    .global task_trampoline
task_trampoline:
    call task_start
1:
    cli
    hlt
    jmp 1b
"#
);

extern "C" {
    fn task_context_switch(prev_rsp: *mut u64, next_rsp: u64);
    fn task_trampoline();
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TaskState {
    Unused,
    Ready,
    Running,
    Exited,
}

#[derive(Clone, Copy)]
struct Task {
    id: u64,
    state: TaskState,
    rsp: u64,
    stack_top: u64,
    stack_pages: usize,
    entry: Option<fn()>,
    root: u64,
    owns_root: bool,
}

impl Task {
    const EMPTY: Self = Self {
        id: 0,
        state: TaskState::Unused,
        rsp: 0,
        stack_top: 0,
        stack_pages: 0,
        entry: None,
        root: 0,
        owns_root: false,
    };
}

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static TASKS: SyncUnsafeCell<[Task; MAX_TASKS]> = SyncUnsafeCell::new([Task::EMPTY; MAX_TASKS]);
static CURRENT: AtomicUsize = AtomicUsize::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static SWITCHES: AtomicU64 = AtomicU64::new(0);
static EXITED: AtomicU64 = AtomicU64::new(0);

/// Set up the boot context as task 0.  Must run on the BSP with the kernel
/// root active and interrupts disabled.
pub fn init() {
    if INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }

    unsafe {
        let tasks = TASKS.get().cast::<Task>();
        (*tasks).id = 0;
        (*tasks).state = TaskState::Running;
        (*tasks).rsp = 0;
        (*tasks).stack_top = 0;
        (*tasks).stack_pages = 0;
        (*tasks).root = crate::page_table::kernel_root();
    }
    CURRENT.store(0, Ordering::Release);
}

fn task(index: usize) -> *mut Task {
    assert!(index < MAX_TASKS, "task index out of range");
    unsafe { TASKS.get().cast::<Task>().add(index) }
}

/// Create a runnable kernel thread and return its task id.
///
/// # Safety
/// The scheduler must be initialized and the kernel root active; the new
/// thread may start on the next [`yield_now`] and must not return a reference
/// to stack data.
pub unsafe fn spawn(entry: fn()) -> u64 {
    spawn_in(entry, crate::page_table::kernel_root())
}

/// Create a kernel thread that runs on `root`, which must contain the shared
/// kernel half (including this crate's VMALLOC stack mapping).  The scheduler
/// owns the root and tears down its user half when the task exits.
///
/// # Safety
/// Same requirements as [`spawn`], plus: `root` must be a valid page-table
/// root with the kernel half copied and no CPU using it yet.
pub unsafe fn spawn_in(entry: fn(), root: u64) -> u64 {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );

    let mut slot = None;
    for index in 1..MAX_TASKS {
        if (*task(index)).state == TaskState::Unused {
            slot = Some(index);
            break;
        }
    }
    let index = slot.expect("task table full");

    let mut source = frames::PageSource;
    let top = vmalloc::kernel_stack(&mut source, STACK_PAGES);

    // Build the initial frame consumed by task_context_switch: six
    // callee-saved registers and the return address of the trampoline.
    let mut sp = top - 8;
    ptr::write(sp as *mut u64, task_trampoline as usize as u64);
    for _ in 0..6 {
        sp -= 8;
        ptr::write(sp as *mut u64, 0);
    }

    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let t = &mut *task(index);
    *t = Task {
        id,
        state: TaskState::Ready,
        rsp: sp,
        stack_top: top,
        stack_pages: STACK_PAGES,
        entry: Some(entry),
        root,
        owns_root: root != crate::page_table::kernel_root(),
    };
    id
}

fn pick_next(prev: usize) -> Option<usize> {
    let tasks = TASKS.get().cast::<Task>();
    for step in 1..MAX_TASKS {
        let index = (prev + step) % MAX_TASKS;
        if unsafe { (*tasks.add(index)).state } == TaskState::Ready {
            return Some(index);
        }
    }

    match unsafe { (*tasks.add(prev)).state } {
        TaskState::Running | TaskState::Ready => Some(prev),
        _ => None,
    }
}

/// Release stacks of tasks that exited after their last context switch.
unsafe fn reap_exited(current: usize) {
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        if index == current {
            continue;
        }
        let t = &mut *tasks.add(index);
        if t.state == TaskState::Exited {
            assert!(t.stack_top != 0, "exited task without a stack");
            vmalloc::kernel_stack_free(t.stack_top, t.stack_pages);
            if t.owns_root {
                crate::page_table::teardown_user(t.root, crate::addr::HHDM_BASE);
            }
            *t = Task::EMPTY;
            EXITED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Cooperatively switch to the next runnable task.
pub fn yield_now() {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );

    let flags = unsafe { cpu::interrupt_save_disable() };
    let prev = CURRENT.load(Ordering::Relaxed);
    let tasks = TASKS.get().cast::<Task>();

    unsafe {
        if (*tasks.add(prev)).state == TaskState::Running {
            (*tasks.add(prev)).state = TaskState::Ready;
        }

        match pick_next(prev) {
            Some(next) if next != prev => {
                (*tasks.add(next)).state = TaskState::Running;
                CURRENT.store(next, Ordering::Release);
                SWITCHES.fetch_add(1, Ordering::Relaxed);
                let prev_root = (*tasks.add(prev)).root;
                let next_root = (*tasks.add(next)).root;
                if next_root != prev_root {
                    cpu::write_cr3(next_root);
                }
                task_context_switch(
                    ptr::addr_of_mut!((*tasks.add(prev)).rsp),
                    (*tasks.add(next)).rsp,
                );
                reap_exited(CURRENT.load(Ordering::Acquire));
            }
            Some(_) => {
                (*tasks.add(prev)).state = TaskState::Running;
            }
            None => {
                // An exited task with nothing else runnable: halt in task_start.
            }
        }
    }

    unsafe {
        cpu::interrupt_restore(flags);
    }
}

/// Entry point for a new task after the initial context switch.
#[no_mangle]
pub extern "C" fn task_start() -> ! {
    let index = CURRENT.load(Ordering::Acquire);
    let entry = unsafe { (*task(index)).entry.take() };

    if let Some(entry) = entry {
        entry();
    }

    unsafe {
        (*task(index)).state = TaskState::Exited;
    }
    yield_now();

    crate::println!("canq-x86: task {index} exited with no runnable task");
    cpu::halt()
}

static COUNTER_A: AtomicU64 = AtomicU64::new(0);
static COUNTER_B: AtomicU64 = AtomicU64::new(0);
static COUNTER_C: AtomicU64 = AtomicU64::new(0);
static CR3_OK: AtomicBool = AtomicBool::new(false);
static PRIVATE_ROOT: AtomicU64 = AtomicU64::new(0);

fn worker_a() {
    for _ in 0..3 {
        COUNTER_A.fetch_add(1, Ordering::Relaxed);
        yield_now();
    }
}

fn worker_b() {
    for _ in 0..3 {
        COUNTER_B.fetch_add(1, Ordering::Relaxed);
        yield_now();
    }
}

fn worker_cr3() {
    if unsafe { cpu::read_cr3() } == PRIVATE_ROOT.load(Ordering::Acquire) {
        CR3_OK.store(true, Ordering::Release);
    }
    COUNTER_C.fetch_add(1, Ordering::Relaxed);
    yield_now();
}

/// Spawn two cooperative threads, round-robin them, and verify that both
/// stacks are reclaimed after exit.
pub fn self_test() {
    init();
    let id_a = unsafe { spawn(worker_a) };
    let id_b = unsafe { spawn(worker_b) };

    let private_root = frames::alloc_frame().expect("task self-test: private root");
    unsafe {
        crate::page_table::zero_frame(crate::addr::HHDM_BASE, private_root);
        crate::page_table::copy_kernel_half(
            private_root,
            crate::page_table::kernel_root(),
            crate::addr::HHDM_BASE,
        );
    }
    PRIVATE_ROOT.store(private_root, Ordering::Release);
    let id_c = unsafe { spawn_in(worker_cr3, private_root) };

    while EXITED.load(Ordering::Acquire) < 3 {
        yield_now();
    }

    assert_eq!(COUNTER_A.load(Ordering::Relaxed), 3, "worker A counter");
    assert_eq!(COUNTER_B.load(Ordering::Relaxed), 3, "worker B counter");
    assert_eq!(COUNTER_C.load(Ordering::Relaxed), 1, "worker C counter");
    assert!(
        CR3_OK.load(Ordering::Acquire),
        "worker C did not run on its private root"
    );
    assert_eq!(
        frames::refs(private_root),
        0,
        "private root was not reclaimed"
    );
    assert_eq!(
        unsafe { (*task(1)).state },
        TaskState::Unused,
        "worker A stack not reclaimed"
    );
    assert_eq!(
        unsafe { (*task(2)).state },
        TaskState::Unused,
        "worker B stack not reclaimed"
    );
    assert_eq!(
        unsafe { (*task(3)).state },
        TaskState::Unused,
        "worker C stack not reclaimed"
    );

    crate::println!(
        "canq-x86: task self-test ok: ids={id_a},{id_b},{id_c} a=3 b=3 c=1 switches={} cr3=private stacks reclaimed",
        SWITCHES.load(Ordering::Relaxed)
    );
}
