//! BSP task scheduler: kernel threads and ring-3 tasks.
//!
//! Per-task kernel stacks, context switching, CR3/TSS.RSP0/syscall-stack
//! switching, cooperative yielding and LAPIC-timer preemption.  AP task entry
//! and cross-CPU TLB shootdown arrive with the next scheduler stage.

use core::arch::global_asm;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::sync::SyncUnsafeCell;
use crate::{cpu, frames, gdt, percpu, vmalloc};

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
enum TaskStart {
    None,
    Kernel(fn()),
    User { rip: u64, rsp: u64 },
}

#[derive(Clone, Copy)]
struct Task {
    id: u64,
    state: TaskState,
    rsp: u64,
    stack_top: u64,
    stack_pages: usize,
    start: TaskStart,
    root: u64,
    owns_root: bool,
    aspace: *mut crate::mm::AddressSpace,
}

impl Task {
    const EMPTY: Self = Self {
        id: 0,
        state: TaskState::Unused,
        rsp: 0,
        stack_top: 0,
        stack_pages: 0,
        start: TaskStart::None,
        root: 0,
        owns_root: false,
        aspace: ptr::null_mut(),
    };
}

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static PREEMPT_ENABLED: AtomicBool = AtomicBool::new(false);
static TASKS: SyncUnsafeCell<[Task; MAX_TASKS]> = SyncUnsafeCell::new([Task::EMPTY; MAX_TASKS]);
static CURRENT: AtomicUsize = AtomicUsize::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static SWITCHES: AtomicU64 = AtomicU64::new(0);
static EXITED: AtomicU64 = AtomicU64::new(0);
static PREEMPTIONS: AtomicU64 = AtomicU64::new(0);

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
        (*tasks).stack_top = percpu::bsp_kernel_stack_top();
        (*tasks).stack_pages = 0;
        (*tasks).root = crate::page_table::kernel_root();
    }
    CURRENT.store(0, Ordering::Release);
    unsafe {
        activate_stack(0);
    }
}

/// Update the boot task's kernel stack after the VMALLOC guard-page stack has
/// been mapped.  `stack_pages` stays zero because the boot stack is owned by
/// `main`, not by the scheduler.
pub fn set_boot_stack(top: u64) {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    let t = unsafe { &mut *task(0) };
    t.stack_top = top;
    t.stack_pages = 0;
    unsafe {
        activate_stack(0);
    }
}

/// Point this CPU's syscall and privilege-transition stack at `index`.
unsafe fn activate_stack(index: usize) {
    let t = &*task(index);
    if t.stack_top == 0 {
        return;
    }
    let pc = percpu::current();
    if pc.is_null() {
        return;
    }
    let cpu_index = (*pc).cpu_index as usize;
    (*pc).kernel_rsp = t.stack_top;
    gdt::set_tss_rsp0(cpu_index, t.stack_top);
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
    spawn_raw(
        TaskStart::Kernel(entry),
        root,
        root != crate::page_table::kernel_root(),
        ptr::null_mut(),
    )
}

/// Create a ring-3 task.  The address-space object and its root stay owned by
/// the caller; the scheduler only switches to them.
///
/// # Safety
/// `root` must contain the shared kernel half and the user mappings for
/// `rip`/`rsp`; `aspace` must remain valid until the task is destroyed by the
/// caller.  Syscall MSRs and the per-CPU GS base must already be configured.
pub unsafe fn spawn_user(
    rip: u64,
    rsp: u64,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
) -> u64 {
    assert!(!aspace.is_null(), "user task without an address space");
    spawn_raw(TaskStart::User { rip, rsp }, root, false, aspace)
}

unsafe fn spawn_raw(
    start: TaskStart,
    root: u64,
    owns_root: bool,
    aspace: *mut crate::mm::AddressSpace,
) -> u64 {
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
        start,
        root,
        owns_root,
        aspace,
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

fn has_other_ready(prev: usize) -> bool {
    let tasks = TASKS.get().cast::<Task>();
    for step in 1..MAX_TASKS {
        let index = (prev + step) % MAX_TASKS;
        if unsafe { (*tasks.add(index)).state } == TaskState::Ready {
            return true;
        }
    }
    false
}

/// Enable timer-driven preemption on the BSP.
pub fn enable_preemption() {
    PREEMPT_ENABLED.store(true, Ordering::Release);
}

pub fn preemptions() -> u64 {
    PREEMPTIONS.load(Ordering::Relaxed)
}

/// Timer-IRQ hook: switch to another runnable task when one exists.  Called
/// with interrupts already disabled by the interrupt gate.
pub fn on_timer() {
    if !INITIALIZED.load(Ordering::Acquire) || !PREEMPT_ENABLED.load(Ordering::Acquire) {
        return;
    }
    let pc = unsafe { percpu::current() };
    if pc.is_null() || unsafe { (*pc).cpu_index } != 0 {
        return;
    }

    let prev = CURRENT.load(Ordering::Relaxed);
    if !has_other_ready(prev) {
        return;
    }
    PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
    yield_now();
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

/// Switch to the next runnable task (cooperative yield or timer preemption).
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
                activate_stack(next);
                crate::mm::set_current((*tasks.add(next)).aspace);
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
    match unsafe { (*task(index)).start } {
        TaskStart::Kernel(entry) => entry(),
        TaskStart::User { rip, rsp } => unsafe { crate::user::enter_user(rip, rsp) },
        TaskStart::None => {}
    }
    exit_current()
}

/// Mark the current task as exited and switch away.  Used by the exit syscall
/// and by kernel threads whose entry function returns.
pub fn exit_current() -> ! {
    let index = CURRENT.load(Ordering::Acquire);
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

static STOP_SPINNER: AtomicBool = AtomicBool::new(false);
static SPIN_TIMEOUT: AtomicBool = AtomicBool::new(false);
static SPIN_COUNT: AtomicU64 = AtomicU64::new(0);

fn spinner() {
    cpu::interrupts_enable();
    let start = cpu::rdtsc();
    while !STOP_SPINNER.load(Ordering::Acquire) {
        SPIN_COUNT.fetch_add(1, Ordering::Relaxed);
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            SPIN_TIMEOUT.store(true, Ordering::Release);
            break;
        }
        core::hint::spin_loop();
    }
}

/// Verify that the BSP timer interrupt preempts a CPU-bound kernel thread.
/// The timer is already running when this is called.
pub fn preempt_self_test() {
    init();
    enable_preemption();

    let before_exited = EXITED.load(Ordering::Acquire);
    let before_preempt = PREEMPTIONS.load(Ordering::Acquire);
    STOP_SPINNER.store(false, Ordering::Release);
    SPIN_TIMEOUT.store(false, Ordering::Release);
    SPIN_COUNT.store(0, Ordering::Relaxed);

    let id = unsafe { spawn(spinner) };
    let start = cpu::rdtsc();
    while PREEMPTIONS
        .load(Ordering::Acquire)
        .wrapping_sub(before_preempt)
        < 2
        && !SPIN_TIMEOUT.load(Ordering::Acquire)
    {
        if cpu::rdtsc().wrapping_sub(start) > 15_000_000_000 {
            break;
        }
        yield_now();
    }

    let observed = PREEMPTIONS
        .load(Ordering::Acquire)
        .wrapping_sub(before_preempt);
    STOP_SPINNER.store(true, Ordering::Release);
    while EXITED.load(Ordering::Acquire) == before_exited {
        yield_now();
    }

    assert!(!SPIN_TIMEOUT.load(Ordering::Acquire), "spinner timed out");
    assert!(observed >= 2, "timer did not preempt the kernel thread");
    assert!(
        SPIN_COUNT.load(Ordering::Relaxed) != 0,
        "spinner did not run"
    );
    assert_eq!(
        unsafe { (*task(1)).state },
        TaskState::Unused,
        "spinner stack not reclaimed"
    );

    crate::println!(
        "canq-x86: preempt self-test ok: id={id} preemptions={observed} total={} spins={}",
        preemptions(),
        SPIN_COUNT.load(Ordering::Relaxed)
    );
}
