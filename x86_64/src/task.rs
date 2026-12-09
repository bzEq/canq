//! BSP/AP task scheduler: kernel threads and ring-3 tasks.
//!
//! Tasks are pinned to a CPU and live in per-CPU run queues.  A global
//! scheduler lock protects the task table and queues; context switches happen
//! after releasing it.  APs start as idle tasks, run pinned work woken by a
//! targeted reschedule IPI, and are timer-preempted using per-CPU LAPIC tick
//! counts.  Ring-3 tasks can be pinned to any CPU, and Ready or Running tasks
//! can migrate between per-CPU queues; a running handoff defers the queue
//! insert until the old CPU has saved the task's context.  `tlb` provides
//! cross-CPU shootdown and the user remap syscall uses it; wiring it into the
//! remaining user unmap/COW paths is future work.

use core::arch::{asm, global_asm};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::sync::{IrqSpinLock, SyncUnsafeCell};
use crate::{apic, cpu, frames, gdt, mm, percpu, vmalloc};

const MAX_TASKS: usize = 128;
const STACK_PAGES: usize = 64;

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

#[derive(Clone, Copy)]
enum TaskStart {
    None,
    Kernel(fn()),
    User { rip: u64, rsp: u64, arg: u64 },
    ForkedUser(crate::user::UserContext),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TaskState {
    Unused,
    Ready,
    Running,
    Blocked,
    Exited,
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
    cpu: usize,
    migrate_to: Option<usize>,
    /// Owning process, or 0 for kernel tasks and raw user test tasks.
    pid: u64,
    /// Thread id reported by `gettid`; equals `pid` for the main thread.
    tid: u64,
    exit_status: i64,
    fs_base: u64,
    /// `CLONE_CHILD_CLEARTID` address, cleared when the thread exits.
    clear_child_tid: u64,
    /// Blocked signal mask (bits 0..63 correspond to signals 1..64).
    blocked: u64,
    /// Wait generation observed when this task blocked in poll/epoll/wait4.
    /// Zero for tasks blocked on a futex or otherwise not poll-waiting.
    wait_epoch: u64,
    /// PIT tick at which a blocked wait times out; zero means no deadline.
    wake_at: u64,
    /// Last syscall number entered, for diagnostics.
    last_syscall: u64,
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
        cpu: 0,
        migrate_to: None,
        pid: 0,
        tid: 0,
        exit_status: 0,
        fs_base: 0,
        clear_child_tid: 0,
        blocked: 0,
        wait_epoch: 0,
        wake_at: 0,
        last_syscall: 0,
    };
}

#[derive(Clone, Copy)]
struct RunQueues {
    items: [[usize; MAX_TASKS]; percpu::MAX_CPUS],
    len: [usize; percpu::MAX_CPUS],
}

impl RunQueues {
    const EMPTY: Self = Self {
        items: [[0; MAX_TASKS]; percpu::MAX_CPUS],
        len: [0; percpu::MAX_CPUS],
    };
}

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static PREEMPT_ENABLED: AtomicBool = AtomicBool::new(false);
static SCHED_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
static TASKS: SyncUnsafeCell<[Task; MAX_TASKS]> = SyncUnsafeCell::new([Task::EMPTY; MAX_TASKS]);

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct FpuState([u8; 512]);

static FPU: SyncUnsafeCell<[FpuState; MAX_TASKS]> =
    SyncUnsafeCell::new([FpuState([0; 512]); MAX_TASKS]);

fn fpu_state(index: usize) -> *mut u8 {
    assert!(index < MAX_TASKS, "FPU slot out of range");
    unsafe { FPU.get().cast::<FpuState>().add(index).cast::<u8>() }
}

unsafe fn init_fpu_state(index: usize) {
    let mut mxcsr: u32 = 0x1f80;
    asm!(
        "fninit",
        "ldmxcsr [{}]",
        "fxsave64 [{}]",
        in(reg) &mut mxcsr,
        in(reg) fpu_state(index),
        options(nostack),
    );
}

/// Save the running task's SSE/x87 state from the interrupt/syscall path.
#[no_mangle]
pub extern "C" fn task_fpu_save() {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    if index >= MAX_TASKS {
        return;
    }
    unsafe {
        asm!("fxsave64 [{}]", in(reg) fpu_state(index), options(nostack));
    }
}

/// Restore the running task's SSE/x87 state before returning to user mode.
#[no_mangle]
pub extern "C" fn task_fpu_restore() {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    if index >= MAX_TASKS {
        return;
    }
    unsafe {
        asm!("fxrstor64 [{}]", in(reg) fpu_state(index), options(nostack));
    }
}

/// Save the running task's SSE/x87 state so a forked child can inherit it.
pub fn save_current_fpu() {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe {
        asm!("fxsave64 [{}]", in(reg) fpu_state(index), options(nostack));
    }
}
static QUEUES: SyncUnsafeCell<RunQueues> = SyncUnsafeCell::new(RunQueues::EMPTY);
static PENDING_MIGRATION: SyncUnsafeCell<[Option<usize>; percpu::MAX_CPUS]> =
    SyncUnsafeCell::new([None; percpu::MAX_CPUS]);
static CURRENT: [AtomicUsize; percpu::MAX_CPUS] = [const { AtomicUsize::new(0) }; percpu::MAX_CPUS];
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static SWITCHES: AtomicU64 = AtomicU64::new(0);
static EXITED: AtomicU64 = AtomicU64::new(0);
static PREEMPTIONS: AtomicU64 = AtomicU64::new(0);
static PREEMPTIONS_CPU: [AtomicU64; percpu::MAX_CPUS] =
    [const { AtomicU64::new(0) }; percpu::MAX_CPUS];
/// Bumped whenever a waited-on object becomes readable, writable or ready to
/// reap.  Blocked poll waiters compare this with the generation they slept on.
static WAIT_EPOCH: AtomicU64 = AtomicU64::new(1);
/// Poll waiters blocked on each CPU, used to skip wake IPIs to idle CPUs.
static WAITERS_CPU: [AtomicU64; percpu::MAX_CPUS] =
    [const { AtomicU64::new(0) }; percpu::MAX_CPUS];
/// Last generation processed by each CPU.
static SEEN_EPOCH: [AtomicU64; percpu::MAX_CPUS] =
    [const { AtomicU64::new(1) }; percpu::MAX_CPUS];

fn task(index: usize) -> *mut Task {
    assert!(index < MAX_TASKS, "task index out of range");
    unsafe { TASKS.get().cast::<Task>().add(index) }
}

fn this_cpu() -> usize {
    let pc = unsafe { percpu::current() };
    if pc.is_null() {
        0
    } else {
        unsafe { (*pc).cpu_index as usize }
    }
}

fn queue_push(cpu: usize, index: usize) {
    let queues = QUEUES.get();
    unsafe {
        let len = (*queues).len[cpu];
        assert!(len < MAX_TASKS, "run queue full");
        (*queues).items[cpu][len] = index;
        (*queues).len[cpu] = len + 1;
    }
}

fn queue_pop(cpu: usize) -> Option<usize> {
    let queues = QUEUES.get();
    unsafe {
        let len = (*queues).len[cpu];
        if len == 0 {
            return None;
        }
        let index = (*queues).items[cpu][0];
        for slot in 1..len {
            (*queues).items[cpu][slot - 1] = (*queues).items[cpu][slot];
        }
        (*queues).len[cpu] = len - 1;
        Some(index)
    }
}

fn queue_len(cpu: usize) -> usize {
    unsafe { (*QUEUES.get()).len[cpu] }
}

fn queue_remove(cpu: usize, index: usize) -> bool {
    let queues = QUEUES.get();
    unsafe {
        let len = (*queues).len[cpu];
        let mut found = None;
        for slot in 0..len {
            if (*queues).items[cpu][slot] == index {
                found = Some(slot);
                break;
            }
        }
        let Some(slot) = found else {
            return false;
        };
        for i in slot + 1..len {
            (*queues).items[cpu][i - 1] = (*queues).items[cpu][i];
        }
        (*queues).len[cpu] = len - 1;
        true
    }
}

/// Finish a Running-task migration after the old CPU has saved the task's
/// context.  The caller must hold `SCHED_LOCK`.
unsafe fn process_pending_migration_locked(cpu: usize) -> Option<usize> {
    let pending = PENDING_MIGRATION.get();
    let index = (*pending)[cpu].take()?;
    let t = &mut *task(index);
    if t.state != TaskState::Ready {
        t.migrate_to = None;
        return None;
    }
    let dst = t.migrate_to.take().unwrap_or(cpu);
    t.cpu = dst;
    queue_push(dst, index);
    Some(dst)
}

fn process_pending_migration_and_wake(cpu: usize) {
    let target = {
        let _guard = SCHED_LOCK.lock();
        unsafe { process_pending_migration_locked(cpu) }
    };
    if let Some(target) = target {
        wake(target);
    }
}

/// Set up the boot context as task 0.  Must run on the BSP before the APs are
/// released.
pub fn init() {
    if INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }

    {
        let _guard = SCHED_LOCK.lock();
        let t = unsafe { &mut *task(0) };
        *t = Task {
            id: 0,
            state: TaskState::Running,
            rsp: 0,
            stack_top: percpu::bsp_kernel_stack_top(),
            stack_pages: 0,
            start: TaskStart::None,
            root: crate::page_table::kernel_root(),
            owns_root: false,
            aspace: ptr::null_mut(),
            cpu: 0,
            migrate_to: None,
            pid: 0,
            tid: 0,
            exit_status: 0,
            fs_base: 0,
            clear_child_tid: 0,
            blocked: 0,
            wait_epoch: 0,
            wake_at: 0,
            last_syscall: 0,
        };
        CURRENT[0].store(0, Ordering::Release);
        unsafe {
            (*QUEUES.get()).len[0] = 0;
            init_fpu_state(0);
        }
    }
}

/// Register an AP's boot context as its idle task.  The AP stack is owned by
/// `smp`, so it is never freed by the scheduler.
///
/// # Safety
/// Must run on the AP after GS/TSS setup and after [`init`].
pub unsafe fn init_ap(cpu_index: usize, stack_top: u64) {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    assert!(
        cpu_index > 0 && cpu_index < percpu::MAX_CPUS,
        "bad AP index"
    );

    {
        let _guard = SCHED_LOCK.lock();
        assert_eq!(
            (*task(cpu_index)).state,
            TaskState::Unused,
            "AP task slot busy"
        );
        *task(cpu_index) = Task {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            state: TaskState::Running,
            rsp: 0,
            stack_top,
            stack_pages: 0,
            start: TaskStart::None,
            root: crate::page_table::kernel_root(),
            owns_root: false,
            aspace: ptr::null_mut(),
            cpu: cpu_index,
            migrate_to: None,
            pid: 0,
            tid: 0,
            exit_status: 0,
            fs_base: 0,
            clear_child_tid: 0,
            blocked: 0,
            wait_epoch: 0,
            wake_at: 0,
            last_syscall: 0,
        };
        CURRENT[cpu_index].store(cpu_index, Ordering::Release);
        (*QUEUES.get()).len[cpu_index] = 0;
        init_fpu_state(cpu_index);
    }
    activate_stack(cpu_index);
}

/// Update the boot task's kernel stack after the VMALLOC guard-page stack has
/// been mapped.  `stack_pages` stays zero because the boot stack is owned by
/// `main`, not by the scheduler.
pub fn set_boot_stack(top: u64) {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    {
        let _guard = SCHED_LOCK.lock();
        let t = unsafe { &mut *task(0) };
        t.stack_top = top;
        t.stack_pages = 0;
    }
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
    assert_eq!(t.cpu, cpu_index, "task activated on the wrong CPU");
    (*pc).kernel_rsp = t.stack_top;
    gdt::set_tss_rsp0(cpu_index, t.stack_top);
}

/// Create a runnable kernel thread on the current CPU.
///
/// # Safety
/// The scheduler must be initialized; the new thread may start on the next
/// yield and must not return a reference to stack data.
pub unsafe fn spawn(entry: fn()) -> u64 {
    spawn_on(this_cpu(), entry)
}

/// Create a runnable kernel thread pinned to `cpu`.
///
/// # Safety
/// Same requirements as [`spawn`]; `cpu` must be an online CPU index.
pub unsafe fn spawn_on(cpu: usize, entry: fn()) -> u64 {
    spawn_raw(
        TaskStart::Kernel(entry),
        crate::page_table::kernel_root(),
        false,
        ptr::null_mut(),
        cpu,
        0,
        0,
        0,
        0,
    )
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
        this_cpu(),
        0,
        0,
        0,
        0,
    )
}

/// Create a ring-3 task on the current CPU.  The address-space object and its
/// root stay owned by the caller; the scheduler only switches to them.
///
/// # Safety
/// `root` must contain the shared kernel half and the user mappings for
/// `rip`/`rsp`; `aspace` must remain valid until the task is destroyed by the
/// caller.  Syscall MSRs and the per-CPU GS base must already be configured.
pub unsafe fn spawn_user(
    rip: u64,
    rsp: u64,
    arg: u64,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
) -> u64 {
    spawn_user_on(this_cpu(), rip, rsp, arg, root, aspace)
}

/// Create a ring-3 task pinned to `cpu`.  The address-space object and its
/// root stay owned by the caller; the scheduler only switches to them.
///
/// # Safety
/// `cpu` must be online; `root` must contain the shared kernel half and the
/// user mappings for `rip`/`rsp`; `aspace` must remain valid until the caller
/// destroys it.
pub unsafe fn spawn_user_on(
    cpu: usize,
    rip: u64,
    rsp: u64,
    arg: u64,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
) -> u64 {
    assert!(!aspace.is_null(), "user task without an address space");
    assert!(cpu < percpu::MAX_CPUS, "user task CPU out of range");
    spawn_raw(
        TaskStart::User { rip, rsp, arg },
        root,
        false,
        aspace,
        cpu,
        0,
        0,
        0,
        0,
    )
}

/// Create a ring-3 task that belongs to a process on `cpu`.
///
/// # Safety
/// Same requirements as [`spawn_user_on`]; `pid` must name a live process
/// whose address space is `aspace`.
pub unsafe fn spawn_user_process_on(
    cpu: usize,
    rip: u64,
    rsp: u64,
    arg: u64,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
    pid: u64,
) -> u64 {
    assert!(!aspace.is_null(), "user task without an address space");
    assert!(cpu < percpu::MAX_CPUS, "user task CPU out of range");
    assert!(pid != 0, "process task without a pid");
    spawn_raw(
        TaskStart::User { rip, rsp, arg },
        root,
        false,
        aspace,
        cpu,
        pid,
        pid,
        0,
        0,
    )
}

/// Create a ring-3 task that resumes a forked user context on `cpu`.
///
/// # Safety
/// Same requirements as [`spawn_user_on`]; the context must describe a valid
/// user instruction pointer and stack in `aspace`.
pub unsafe fn spawn_forked_user_on(
    cpu: usize,
    context: crate::user::UserContext,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
    pid: u64,
) -> u64 {
    assert!(!aspace.is_null(), "forked task without an address space");
    assert!(cpu < percpu::MAX_CPUS, "forked task CPU out of range");
    assert!(pid != 0, "forked task without a pid");
    spawn_raw(
        TaskStart::ForkedUser(context),
        root,
        false,
        aspace,
        cpu,
        pid,
        pid,
        current_fs_base(),
        0,
    )
}

/// Create a ring-3 thread that shares `pid`'s address space and file table.
///
/// # Safety
/// Same requirements as [`spawn_user_on`]; the context must describe a valid
/// user instruction pointer and stack in `aspace`.
pub unsafe fn spawn_thread_user_on(
    cpu: usize,
    context: crate::user::UserContext,
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
    pid: u64,
    tid: u64,
    fs_base: u64,
    clear_child_tid: u64,
) -> u64 {
    assert!(!aspace.is_null(), "thread without an address space");
    assert!(cpu < percpu::MAX_CPUS, "thread CPU out of range");
    assert!(pid != 0 && tid != 0, "thread without a pid/tid");
    spawn_raw(
        TaskStart::ForkedUser(context),
        root,
        false,
        aspace,
        cpu,
        pid,
        tid,
        fs_base,
        clear_child_tid,
    )
}

unsafe fn spawn_raw(
    start: TaskStart,
    root: u64,
    owns_root: bool,
    aspace: *mut crate::mm::AddressSpace,
    cpu: usize,
    pid: u64,
    tid: u64,
    fs_base: u64,
    clear_child_tid: u64,
) -> u64 {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    assert!(cpu < percpu::MAX_CPUS, "task CPU out of range");

    let mut source = frames::PageSource;
    let top = vmalloc::kernel_stack(&mut source, STACK_PAGES);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        let mut slot = None;
        for index in 1..MAX_TASKS {
            if (*tasks.add(index)).state == TaskState::Unused {
                slot = Some(index);
                break;
            }
        }
        let Some(index) = slot else {
            drop(_guard);
            vmalloc::kernel_stack_free(top, STACK_PAGES);
            panic!("task table full");
        };

        let mut sp = top - 8;
        ptr::write(sp as *mut u64, task_trampoline as usize as u64);
        for _ in 0..6 {
            sp -= 8;
            ptr::write(sp as *mut u64, 0);
        }

        *tasks.add(index) = Task {
            id,
            state: TaskState::Ready,
            rsp: sp,
            stack_top: top,
            stack_pages: STACK_PAGES,
            start,
            root,
            owns_root,
            aspace,
            cpu,
            migrate_to: None,
            pid,
            tid,
            exit_status: 0,
            fs_base,
            clear_child_tid,
            blocked: unsafe { (*tasks.add(CURRENT[cpu].load(Ordering::Acquire))).blocked },
            wait_epoch: 0,
            wake_at: 0,
            last_syscall: 0,
        };
        init_fpu_state(index);
        if matches!(start, TaskStart::ForkedUser(_)) && pid != 0 {
            let parent = CURRENT[cpu].load(Ordering::Acquire);
            ptr::copy_nonoverlapping(
                fpu_state(parent),
                fpu_state(index),
                core::mem::size_of::<FpuState>(),
            );
        }
        queue_push(cpu, index);
    }

    wake(cpu);
    id
}

fn wake(cpu: usize) {
    if cpu == this_cpu() {
        return;
    }
    let pc = percpu::get(cpu);
    if unsafe { (*pc).online } == 0 {
        return;
    }
    let lapic_id = unsafe { (*pc).lapic_id };
    unsafe {
        apic::send_ipi_to(lapic_id as u8, apic::RESCHEDULE_VECTOR);
    }
}

/// Move a task to another online CPU.  A Ready task moves between run queues
/// immediately.  A Running task is marked and its CPU is interrupted; after
/// its context is saved, the next task on that CPU completes the handoff.
pub fn migrate(task_id: u64, cpu: usize) -> bool {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    assert!(cpu < percpu::MAX_CPUS, "task CPU out of range");
    if unsafe { (*percpu::get(cpu)).online } == 0 {
        return false;
    }

    let mut wake_cpu = None;
    let moved = {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        let mut found = None;
        for index in 0..MAX_TASKS {
            let t = unsafe { &*tasks.add(index) };
            if t.id == task_id && t.state != TaskState::Unused {
                found = Some(index);
                break;
            }
        }
        let Some(index) = found else {
            return false;
        };

        let t = unsafe { &mut *tasks.add(index) };
        let old = t.cpu;
        if old == cpu {
            true
        } else {
            match t.state {
                TaskState::Ready => {
                    if unsafe { (*PENDING_MIGRATION.get())[old] == Some(index) } {
                        return false;
                    }
                    assert!(
                        queue_remove(old, index),
                        "ready task missing from its run queue"
                    );
                    t.migrate_to = None;
                    t.cpu = cpu;
                    queue_push(cpu, index);
                    wake_cpu = Some(cpu);
                    true
                }
                TaskState::Running => {
                    if old == this_cpu()
                        || t.migrate_to.is_some()
                        || unsafe { (*PENDING_MIGRATION.get())[old] == Some(index) }
                    {
                        return false;
                    }
                    t.migrate_to = Some(cpu);
                    wake_cpu = Some(old);
                    true
                }
                _ => false,
            }
        }
    };

    if moved {
        if let Some(target) = wake_cpu {
            wake(target);
        }
    }
    moved
}

/// Does this CPU have queued work or a pending migration for its current
/// task?  The caller must hold `SCHED_LOCK`.
fn needs_resched(cpu: usize) -> bool {
    if queue_len(cpu) != 0 {
        return true;
    }
    let index = CURRENT[cpu].load(Ordering::Relaxed);
    let tasks = TASKS.get().cast::<Task>();
    unsafe { (*tasks.add(index)).migrate_to.is_some() }
}

/// Wake blocked poll waiters on `cpu` whose generation changed or whose
/// deadline expired.  The caller must hold `SCHED_LOCK`.
unsafe fn wake_waiters_locked(cpu: usize) {
    let epoch = WAIT_EPOCH.load(Ordering::Acquire);
    SEEN_EPOCH[cpu].store(epoch, Ordering::Relaxed);
    if WAITERS_CPU[cpu].load(Ordering::Relaxed) == 0 {
        return;
    }
    let now = crate::apic::pit_ticks();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let t = &mut *tasks.add(index);
        if t.state != TaskState::Blocked || t.cpu != cpu || t.wait_epoch == 0 {
            continue;
        }
        if t.wait_epoch == epoch && (t.wake_at == 0 || now < t.wake_at) {
            continue;
        }
        t.state = TaskState::Ready;
        t.wait_epoch = 0;
        t.wake_at = 0;
        WAITERS_CPU[cpu].fetch_sub(1, Ordering::Relaxed);
        queue_push(cpu, index);
    }
}

/// Current wait generation.  Callers snapshot this before checking readiness,
/// then pass it to [`block_current_wait`] so an event between the check and
/// the block cannot be lost.
pub fn wait_epoch() -> u64 {
    WAIT_EPOCH.load(Ordering::Acquire)
}

/// Tell the scheduler that a polled object changed state.  This only bumps a
/// generation and pokes CPUs that have blocked waiters; it never takes a
/// scheduler or object lock, so event sources may call it freely.
pub fn notify() {
    WAIT_EPOCH.fetch_add(1, Ordering::AcqRel);
    let current = this_cpu();
    for cpu in 0..percpu::MAX_CPUS {
        if cpu == current || WAITERS_CPU[cpu].load(Ordering::Relaxed) == 0 {
            continue;
        }
        let pc = percpu::get(cpu);
        if pc.is_null() || unsafe { (*pc).online } == 0 {
            continue;
        }
        unsafe {
            apic::send_ipi_to((*pc).lapic_id as u8, apic::RESCHEDULE_VECTOR);
        }
    }
}

/// Block the running task until `epoch` changes or `wake_at` passes.  Returns
/// false when the generation already changed, so the caller should re-check
/// readiness instead of sleeping.
pub fn block_current_wait(epoch: u64, wake_at: u64) -> bool {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    let blocked = {
        let _guard = SCHED_LOCK.lock();
        let t = unsafe { &mut *task(index) };
        if t.state == TaskState::Running && WAIT_EPOCH.load(Ordering::Acquire) == epoch {
            t.state = TaskState::Blocked;
            t.wait_epoch = epoch;
            t.wake_at = wake_at;
            WAITERS_CPU[cpu].fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    };
    if !blocked {
        return false;
    }
    yield_now();

    // A waker normally clears these fields.  Clear a leftover registration
    // defensively and make the caller re-check readiness.
    let mut leftover = false;
    {
        let _guard = SCHED_LOCK.lock();
        let t = unsafe { &mut *task(index) };
        if t.wait_epoch != 0 {
            t.wait_epoch = 0;
            t.wake_at = 0;
            WAITERS_CPU[cpu].fetch_sub(1, Ordering::Relaxed);
            leftover = true;
        }
    }
    !leftover
}

/// Process local poll wakeups after a syscall or before scheduling.
pub fn poll_wakeups() {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    if WAITERS_CPU[cpu].load(Ordering::Relaxed) == 0
        || SEEN_EPOCH[cpu].load(Ordering::Relaxed) == WAIT_EPOCH.load(Ordering::Acquire)
    {
        return;
    }
    let _guard = SCHED_LOCK.lock();
    unsafe {
        wake_waiters_locked(cpu);
    }
}

/// Timer-IRQ hook: switch to another runnable task when one is queued.
pub fn on_timer() {
    if !INITIALIZED.load(Ordering::Acquire) || !PREEMPT_ENABLED.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    if {
        let _guard = SCHED_LOCK.lock();
        unsafe {
            wake_waiters_locked(cpu);
        }
        needs_resched(cpu)
    } {
        PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
        PREEMPTIONS_CPU[cpu].fetch_add(1, Ordering::Relaxed);
        yield_now();
    }
}

/// Timer preemptions observed on one CPU.
pub fn cpu_preemptions(cpu: usize) -> u64 {
    PREEMPTIONS_CPU[cpu].load(Ordering::Relaxed)
}

/// IPI hook: run a newly queued task, or process a pending migration.
pub fn on_ipi() {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    if {
        let _guard = SCHED_LOCK.lock();
        unsafe {
            wake_waiters_locked(cpu);
        }
        needs_resched(cpu)
    } {
        yield_now();
    }
}

fn has_id(id: u64) -> bool {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let t = unsafe { &*tasks.add(index) };
        if t.id == id && t.state != TaskState::Unused {
            return true;
        }
    }
    false
}

pub fn task_cpu(id: u64) -> Option<usize> {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let t = unsafe { &*tasks.add(index) };
        if t.id == id && t.state != TaskState::Unused {
            return Some(t.cpu);
        }
    }
    None
}

/// Release exited tasks that were pinned to this CPU.
unsafe fn reap_exited_locked(cpu: usize) {
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let t = &mut *tasks.add(index);
        if t.state == TaskState::Exited && t.cpu == cpu {
            assert!(t.stack_top != 0, "exited task without a stack");
            vmalloc::kernel_stack_free(t.stack_top, t.stack_pages);
            if t.owns_root {
                crate::page_table::teardown_user(t.root, crate::addr::HHDM_BASE);
            }
            if t.pid != 0 {
                // The task has already switched away, so a process with no
                // remaining tasks can release its address space here.
                if let Some(aspace) = crate::proc::task_reaped(t.pid, t.exit_status) {
                    (*aspace).destroy();
                }
            }
            if t.wait_epoch != 0 {
                WAITERS_CPU[t.cpu].fetch_sub(1, Ordering::Relaxed);
            }
            *t = Task::EMPTY;
            EXITED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Switch to the next runnable task (cooperative yield or timer/IPI preemption).
pub fn yield_now() {
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );

    let flags = unsafe { cpu::interrupt_save_disable() };
    let cpu = this_cpu();
    let prev;
    let mut next_info = None;

    {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        prev = CURRENT[cpu].load(Ordering::Relaxed);
        unsafe {
            wake_waiters_locked(cpu);
        }

        unsafe {
            if (*tasks.add(prev)).state == TaskState::Running {
                (*tasks.add(prev)).state = TaskState::Ready;
                let mut queued = false;
                if let Some(dst) = (*tasks.add(prev)).migrate_to {
                    if dst != cpu && queue_len(cpu) != 0 {
                        // The next task completes the handoff after the
                        // context switch below saves prev.rsp.
                        (*PENDING_MIGRATION.get())[cpu] = Some(prev);
                        queued = true;
                    } else {
                        (*tasks.add(prev)).migrate_to = None;
                    }
                }
                if !queued {
                    queue_push(cpu, prev);
                }
            }

            match queue_pop(cpu) {
                Some(next) if next != prev => {
                    (*tasks.add(next)).state = TaskState::Running;
                    CURRENT[cpu].store(next, Ordering::Release);
                    next_info = Some((
                        next,
                        (*tasks.add(next)).rsp,
                        (*tasks.add(next)).root,
                        (*tasks.add(next)).aspace,
                        (*tasks.add(prev)).root,
                        (*tasks.add(prev)).aspace,
                    ));
                }
                Some(_) => {
                    (*tasks.add(prev)).state = TaskState::Running;
                }
                None => {
                    // A blocked task may be the only user context on this
                    // CPU.  Fall back to the per-CPU idle context instead of
                    // returning into the blocked task.
                    let idle = if cpu == 0 { 0 } else { cpu };
                    if prev != idle
                        && (*tasks.add(prev)).state != TaskState::Running
                        && (*tasks.add(idle)).state == TaskState::Running
                    {
                        CURRENT[cpu].store(idle, Ordering::Release);
                        next_info = Some((
                            idle,
                            (*tasks.add(idle)).rsp,
                            (*tasks.add(idle)).root,
                            (*tasks.add(idle)).aspace,
                            (*tasks.add(prev)).root,
                            (*tasks.add(prev)).aspace,
                        ));
                    }
                }
            }
        }
    }

    if let Some((next, next_rsp, next_root, next_aspace, prev_root, prev_aspace)) = next_info {
        unsafe {
            activate_stack(next);
        }
        mm::switch_to(prev_aspace, next_aspace);
        if next_root != prev_root {
            unsafe {
                cpu::write_cr3(next_root);
            }
        }
        SWITCHES.fetch_add(1, Ordering::Relaxed);
        unsafe {
            (*task(prev)).fs_base = cpu::read_fs_base();
            cpu::write_fs_base((*task(next)).fs_base);
            asm!("fxsave64 [{}]", in(reg) fpu_state(prev), options(nostack));
            asm!("fxrstor64 [{}]", in(reg) fpu_state(next), options(nostack));
            task_context_switch(ptr::addr_of_mut!((*task(prev)).rsp), next_rsp);
        }
        let wake_target = {
            let _guard = SCHED_LOCK.lock();
            unsafe {
                reap_exited_locked(cpu);
                process_pending_migration_locked(cpu)
            }
        };
        if let Some(target) = wake_target {
            wake(target);
        }
    }

    unsafe {
        cpu::interrupt_restore(flags);
    }
}

/// Entry point for a new task after the initial context switch.
#[no_mangle]
pub extern "C" fn task_start() -> ! {
    let cpu = this_cpu();
    process_pending_migration_and_wake(cpu);
    let index = CURRENT[cpu].load(Ordering::Acquire);
    match unsafe { (*task(index)).start } {
        TaskStart::Kernel(entry) => entry(),
        TaskStart::User { rip, rsp, arg } => unsafe { crate::user::enter_user(rip, rsp, arg) },
        TaskStart::ForkedUser(context) => unsafe { crate::user::enter_forked(context) },
        TaskStart::None => {}
    }
    exit_current(0)
}

/// Mark the current task as exited with `status` and switch away.
pub fn exit_current(status: i64) -> ! {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    let clear = unsafe { (*task(index)).clear_child_tid };
    if clear != 0 {
        unsafe {
            crate::user::clear_child_tid(clear);
        }
    }
    {
        let _guard = SCHED_LOCK.lock();
        unsafe {
            let t = &mut *task(index);
            t.exit_status = status;
            t.state = TaskState::Exited;
        }
    }
    yield_now();

    crate::println!("canq-x86: task {index} exited with no runnable task");
    cpu::halt()
}

/// FS base of the running task.
pub fn set_current_syscall(nr: u64) {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe {
        (*task(index)).last_syscall = nr;
    }
}

/// Mark the syscall as returned so a task dump only shows syscalls that are
/// currently in progress.
pub fn clear_current_syscall() {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe {
        (*task(index)).last_syscall = 0;
    }
}

/// Print a compact task table to the serial console.
pub fn dump() {
    let _guard = SCHED_LOCK.lock();
    let tasks = TASKS.get().cast::<Task>();
    for index in 0..MAX_TASKS {
        let t = unsafe { &*tasks.add(index) };
        if t.state == TaskState::Unused {
            continue;
        }
        crate::println!(
            "canq-ps: task={index} id={} pid={} tid={} state={:?} cpu={} syscall={} rsp={:#x}",
            t.id,
            t.pid,
            t.tid,
            t.state,
            t.cpu,
            t.last_syscall,
            t.rsp
        );
    }
}

pub fn current_fs_base() -> u64 {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe { (*task(index)).fs_base }
}

/// Update the running task's FS base after arch_prctl.
/// Set the `CLONE_CHILD_CLEARTID` address of the running task.
pub fn set_current_clear_child_tid(addr: u64) {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe {
        (*task(index)).clear_child_tid = addr;
    }
}

/// Blocked signal mask of the running task.
pub fn current_blocked() -> u64 {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe { (*task(index)).blocked }
}

pub fn set_current_blocked(mask: u64) {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe {
        (*task(index)).blocked = mask & !((1u64 << 8) | (1u64 << 18));
    }
}

pub fn set_current_fs_base(base: u64) {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe {
        (*task(index)).fs_base = base;
    }
}

/// Owning process of the running task, or 0 for kernel/raw user tasks.
pub fn current_pid() -> u64 {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe { (*task(index)).pid }
}

/// Scheduler id of the running task.
pub fn current_task_id() -> u64 {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe { (*task(index)).id }
}

/// Thread id of the running task.
pub fn current_tid() -> u64 {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    unsafe { (*task(index)).tid }
}

/// Mark the running task blocked and switch away.  A waker must call
/// [`wake_task`] to queue it again.
pub fn block_current() {
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    {
        let _guard = SCHED_LOCK.lock();
        unsafe {
            let t = &mut *task(index);
            if t.state == TaskState::Running {
                t.state = TaskState::Blocked;
            }
        }
    }
    yield_now();
}

/// Wake a blocked task by id, queueing it on its pinned CPU.
pub fn wake_task(id: u64) -> bool {
    let mut target = None;
    {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        for index in 0..MAX_TASKS {
            let t = unsafe { &mut *tasks.add(index) };
            if t.id == id && t.state == TaskState::Blocked {
                t.state = TaskState::Ready;
                if t.wait_epoch != 0 {
                    t.wait_epoch = 0;
                    t.wake_at = 0;
                    WAITERS_CPU[t.cpu].fetch_sub(1, Ordering::Relaxed);
                }
                queue_push(t.cpu, index);
                target = Some(t.cpu);
                break;
            }
        }
    }
    if let Some(cpu) = target {
        wake(cpu);
        true
    } else {
        false
    }
}

/// Mark every other task of the running process as exited.
pub fn exit_other_threads(status: i64) {
    let cpu = this_cpu();
    let pid = current_pid();
    if pid == 0 {
        return;
    }
    let current = CURRENT[cpu].load(Ordering::Acquire);
    let mut wake_cpus = [false; percpu::MAX_CPUS];
    {
        let _guard = SCHED_LOCK.lock();
        let tasks = TASKS.get().cast::<Task>();
        for index in 0..MAX_TASKS {
            if index == current {
                continue;
            }
            let t = unsafe { &mut *tasks.add(index) };
            if t.pid != pid || t.state == TaskState::Unused {
                continue;
            }
            if t.state == TaskState::Ready {
                queue_remove(t.cpu, index);
            }
            if t.state == TaskState::Running {
                wake_cpus[t.cpu] = true;
            }
            if t.wait_epoch != 0 {
                t.wait_epoch = 0;
                t.wake_at = 0;
                WAITERS_CPU[t.cpu].fetch_sub(1, Ordering::Relaxed);
            }
            t.exit_status = status;
            t.state = TaskState::Exited;
        }
    }
    for (index, needed) in wake_cpus.iter().enumerate() {
        if *needed && index != cpu {
            wake(index);
        }
    }
}

/// Update the page-table root recorded for the running task.
pub fn set_current_root(root: u64) {
    let cpu = this_cpu();
    {
        let _guard = SCHED_LOCK.lock();
        let index = CURRENT[cpu].load(Ordering::Acquire);
        unsafe {
            (*task(index)).root = root;
        }
    }
}

/// AP idle loop: yield queued work, then wait for the next interrupt.
pub fn idle() -> ! {
    loop {
        yield_now();
        unsafe {
            asm!("sti", "hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

/// Enable timer-driven preemption on this CPU.
pub fn enable_preemption() {
    PREEMPT_ENABLED.store(true, Ordering::Release);
}

pub fn preemptions() -> u64 {
    PREEMPTIONS.load(Ordering::Relaxed)
}

/// Number of tasks fully switched away and reaped.
pub fn exited() -> u64 {
    EXITED.load(Ordering::Relaxed)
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

/// Spawn cooperative workers, round-robin them, and verify stack/root
/// reclamation.  Runs on the BSP before the AP task test.
pub fn self_test() {
    init();
    let before_exited = EXITED.load(Ordering::Acquire);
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

    while EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) < 3 {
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
    assert!(!has_id(id_a), "worker A stack not reclaimed");
    assert!(!has_id(id_b), "worker B stack not reclaimed");
    assert!(!has_id(id_c), "worker C stack not reclaimed");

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
    assert!(!has_id(id), "spinner stack not reclaimed");

    crate::println!(
        "canq-x86: preempt self-test ok: id={id} preemptions={observed} total={} spins={}",
        preemptions(),
        SPIN_COUNT.load(Ordering::Relaxed)
    );
}

static AP_RAN: [AtomicBool; percpu::MAX_CPUS] =
    [const { AtomicBool::new(false) }; percpu::MAX_CPUS];
static AP_LAPIC: [AtomicU64; percpu::MAX_CPUS] = [const { AtomicU64::new(0) }; percpu::MAX_CPUS];
static AP_TIMER_OK: [AtomicBool; percpu::MAX_CPUS] =
    [const { AtomicBool::new(false) }; percpu::MAX_CPUS];
static AP_PREEMPTED: [AtomicBool; percpu::MAX_CPUS] =
    [const { AtomicBool::new(false) }; percpu::MAX_CPUS];
static AP_DONE: AtomicU64 = AtomicU64::new(0);

fn ap_worker() {
    let pc = unsafe { percpu::current() };
    if pc.is_null() {
        return;
    }
    let cpu = unsafe { (*pc).cpu_index as usize };
    if cpu == 0 || cpu >= percpu::MAX_CPUS {
        return;
    }
    AP_LAPIC[cpu].store(unsafe { (*pc).lapic_id }, Ordering::Release);

    let preempt_before = cpu_preemptions(cpu);
    let tick_before = apic::ticks();
    cpu::interrupts_enable();
    let tsc_start = cpu::rdtsc();
    while apic::ticks().wrapping_sub(tick_before) < 2 {
        if cpu::rdtsc().wrapping_sub(tsc_start) > 10_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }
    let timer_ok = apic::ticks().wrapping_sub(tick_before) >= 2;
    let was_preempted = cpu_preemptions(cpu).wrapping_sub(preempt_before) != 0;

    AP_TIMER_OK[cpu].store(timer_ok, Ordering::Release);
    AP_PREEMPTED[cpu].store(was_preempted, Ordering::Release);
    AP_RAN[cpu].store(true, Ordering::Release);
    AP_DONE.fetch_add(1, Ordering::Release);
}

/// Spawn one pinned kernel thread per AP and verify each one runs on the
/// expected CPU and is reaped by that CPU's idle task.
pub fn ap_self_test(ap_count: usize) {
    if ap_count == 0 {
        return;
    }
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );
    assert!(
        ap_count < percpu::MAX_CPUS,
        "too many APs for the task test"
    );

    let before_exited = EXITED.load(Ordering::Acquire);
    AP_DONE.store(0, Ordering::Release);
    for cpu in 1..=ap_count {
        AP_RAN[cpu].store(false, Ordering::Release);
        AP_LAPIC[cpu].store(0, Ordering::Release);
        AP_TIMER_OK[cpu].store(false, Ordering::Release);
        AP_PREEMPTED[cpu].store(false, Ordering::Release);
        unsafe {
            spawn_on(cpu, ap_worker);
        }
    }

    let start = cpu::rdtsc();
    while AP_DONE.load(Ordering::Acquire) < ap_count as u64 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }

    let start = cpu::rdtsc();
    while EXITED.load(Ordering::Acquire).saturating_sub(before_exited) < ap_count as u64 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }

    assert_eq!(
        AP_DONE.load(Ordering::Acquire),
        ap_count as u64,
        "not all AP tasks ran"
    );
    for cpu in 1..=ap_count {
        assert!(
            AP_RAN[cpu].load(Ordering::Acquire),
            "AP {cpu} did not run its task"
        );
        let expected = unsafe { (*percpu::get(cpu)).lapic_id };
        assert_eq!(
            AP_LAPIC[cpu].load(Ordering::Acquire),
            expected,
            "AP {cpu} ran on the wrong LAPIC"
        );
        assert!(
            AP_TIMER_OK[cpu].load(Ordering::Acquire),
            "AP {cpu} timer did not tick"
        );
        assert!(
            AP_PREEMPTED[cpu].load(Ordering::Acquire),
            "AP {cpu} task was not timer-preempted"
        );
    }
    assert!(
        EXITED.load(Ordering::Acquire).saturating_sub(before_exited) >= ap_count as u64,
        "AP task stacks were not reaped"
    );

    crate::println!(
        "canq-x86: ap task self-test ok: cpus={ap_count} timer=yes preempted=yes switches={}",
        SWITCHES.load(Ordering::Relaxed)
    );
}

static MIG_RUNS: AtomicU64 = AtomicU64::new(0);
static MIG_FIRST: AtomicU64 = AtomicU64::new(0);
static MIG_SECOND: AtomicU64 = AtomicU64::new(0);
static MIG_DONE: AtomicBool = AtomicBool::new(false);

fn migration_worker() {
    let cpu = this_cpu() as u64;
    if MIG_RUNS.fetch_add(1, Ordering::Relaxed) == 0 {
        MIG_FIRST.store(cpu, Ordering::Release);
        yield_now();
    }
    MIG_SECOND.store(this_cpu() as u64, Ordering::Release);
    MIG_DONE.store(true, Ordering::Release);
}

/// Run a worker on the BSP, let it yield, migrate it while Ready, and verify
/// it resumes on the AP.
pub fn migration_self_test(ap_count: usize) {
    if ap_count == 0 {
        return;
    }
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );

    MIG_RUNS.store(0, Ordering::Relaxed);
    MIG_FIRST.store(u64::MAX, Ordering::Release);
    MIG_SECOND.store(u64::MAX, Ordering::Release);
    MIG_DONE.store(false, Ordering::Release);
    let before_exited = EXITED.load(Ordering::Acquire);

    let id = unsafe { spawn_on(0, migration_worker) };
    yield_now();
    assert!(migrate(id, 1), "could not migrate the ready worker");
    let start = cpu::rdtsc();
    while !MIG_DONE.load(Ordering::Acquire) {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("migrated worker did not finish");
        }
        core::hint::spin_loop();
    }

    let start = cpu::rdtsc();
    while EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) < 1 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        core::hint::spin_loop();
    }

    let first = MIG_FIRST.load(Ordering::Acquire);
    let second = MIG_SECOND.load(Ordering::Acquire);
    assert_eq!(first, 0, "worker did not start on the BSP");
    assert_eq!(second, 1, "worker did not resume on the AP");
    assert!(
        EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) >= 1,
        "migrated worker stack was not reaped"
    );

    crate::println!("canq-x86: migration self-test ok: task={id} first=0 second=1");
}

static RUN_MIG_STARTED: AtomicBool = AtomicBool::new(false);
static RUN_MIG_GO: AtomicBool = AtomicBool::new(false);
static RUN_MIG_DONE: AtomicBool = AtomicBool::new(false);
static RUN_MIG_FIRST: AtomicU64 = AtomicU64::new(0);
static RUN_MIG_SECOND: AtomicU64 = AtomicU64::new(0);

fn running_migration_worker() {
    let first = this_cpu();
    RUN_MIG_FIRST.store(first as u64, Ordering::Release);
    RUN_MIG_STARTED.store(true, Ordering::Release);
    cpu::interrupts_enable();
    while !RUN_MIG_GO.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let second = this_cpu();
    RUN_MIG_SECOND.store(second as u64, Ordering::Release);
    RUN_MIG_DONE.store(true, Ordering::Release);
}

/// Start a worker on an AP, migrate it while it is running, and verify it
/// resumes on the BSP once its context has been saved.
pub fn running_migration_self_test(ap_count: usize) {
    if ap_count == 0 {
        return;
    }
    assert!(
        INITIALIZED.load(Ordering::Acquire),
        "scheduler not initialized"
    );

    RUN_MIG_STARTED.store(false, Ordering::Release);
    RUN_MIG_GO.store(false, Ordering::Release);
    RUN_MIG_DONE.store(false, Ordering::Release);
    RUN_MIG_FIRST.store(u64::MAX, Ordering::Release);
    RUN_MIG_SECOND.store(u64::MAX, Ordering::Release);
    let before_exited = EXITED.load(Ordering::Acquire);

    let id = unsafe { spawn_on(1, running_migration_worker) };
    let start = cpu::rdtsc();
    while !RUN_MIG_STARTED.load(Ordering::Acquire) {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("running worker did not start");
        }
        core::hint::spin_loop();
    }

    assert!(migrate(id, 0), "could not request the running migration");
    let start = cpu::rdtsc();
    while task_cpu(id) != Some(0) {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("running worker did not move to the BSP");
        }
        core::hint::spin_loop();
    }

    RUN_MIG_GO.store(true, Ordering::Release);
    let start = cpu::rdtsc();
    while !RUN_MIG_DONE.load(Ordering::Acquire) {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("running worker did not finish after migration");
        }
        yield_now();
    }

    let start = cpu::rdtsc();
    while EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) < 1 {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        yield_now();
    }

    let first = RUN_MIG_FIRST.load(Ordering::Acquire);
    let second = RUN_MIG_SECOND.load(Ordering::Acquire);
    assert_eq!(first, 1, "running worker did not start on the AP");
    assert_eq!(second, 0, "running worker did not resume on the BSP");
    assert!(
        EXITED.load(Ordering::Acquire).wrapping_sub(before_exited) >= 1,
        "running migration stack was not reaped"
    );

    crate::println!("canq-x86: running migration self-test ok: task={id} first=1 second=0");
}
