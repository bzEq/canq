//! BSP/AP task scheduler: kernel threads and ring-3 tasks.
//!
//! Tasks are pinned to a CPU and live in per-CPU run queues.  A global
//! scheduler lock protects the task table and queues; context switches happen
//! after releasing it.  APs start as idle tasks, run pinned work woken by a
//! targeted reschedule IPI, and are timer-preempted using per-CPU LAPIC tick
//! counts.  Ring-3 tasks can be pinned to any CPU; `tlb` provides cross-CPU
//! shootdown.  User task migration and wiring the shootdown into user
//! unmap/COW paths remain future work.

use core::arch::{asm, global_asm};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::sync::{IrqSpinLock, SyncUnsafeCell};
use crate::{apic, cpu, frames, gdt, mm, percpu, vmalloc};

const MAX_TASKS: usize = 32;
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

#[derive(Clone, Copy)]
enum TaskStart {
    None,
    Kernel(fn()),
    User { rip: u64, rsp: u64 },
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
    start: TaskStart,
    root: u64,
    owns_root: bool,
    aspace: *mut crate::mm::AddressSpace,
    cpu: usize,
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
static QUEUES: SyncUnsafeCell<RunQueues> = SyncUnsafeCell::new(RunQueues::EMPTY);
static CURRENT: [AtomicUsize; percpu::MAX_CPUS] = [const { AtomicUsize::new(0) }; percpu::MAX_CPUS];
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static SWITCHES: AtomicU64 = AtomicU64::new(0);
static EXITED: AtomicU64 = AtomicU64::new(0);
static PREEMPTIONS: AtomicU64 = AtomicU64::new(0);
static PREEMPTIONS_CPU: [AtomicU64; percpu::MAX_CPUS] =
    [const { AtomicU64::new(0) }; percpu::MAX_CPUS];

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
        };
        CURRENT[0].store(0, Ordering::Release);
        unsafe {
            (*QUEUES.get()).len[0] = 0;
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
        };
        CURRENT[cpu_index].store(cpu_index, Ordering::Release);
        (*QUEUES.get()).len[cpu_index] = 0;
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
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
) -> u64 {
    spawn_user_on(this_cpu(), rip, rsp, root, aspace)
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
    root: u64,
    aspace: *mut crate::mm::AddressSpace,
) -> u64 {
    assert!(!aspace.is_null(), "user task without an address space");
    assert!(cpu < percpu::MAX_CPUS, "user task CPU out of range");
    spawn_raw(TaskStart::User { rip, rsp }, root, false, aspace, cpu)
}

unsafe fn spawn_raw(
    start: TaskStart,
    root: u64,
    owns_root: bool,
    aspace: *mut crate::mm::AddressSpace,
    cpu: usize,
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
        };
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

/// Timer-IRQ hook: switch to another runnable task when one is queued.
pub fn on_timer() {
    if !INITIALIZED.load(Ordering::Acquire) || !PREEMPT_ENABLED.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    if {
        let _guard = SCHED_LOCK.lock();
        queue_len(cpu) != 0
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

/// IPI hook: run a newly queued task, or round-robin to it.
pub fn on_ipi() {
    if !INITIALIZED.load(Ordering::Acquire) {
        return;
    }
    let cpu = this_cpu();
    if {
        let _guard = SCHED_LOCK.lock();
        queue_len(cpu) != 0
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
            if (*tasks.add(prev)).state == TaskState::Running {
                (*tasks.add(prev)).state = TaskState::Ready;
                queue_push(cpu, prev);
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
                    ));
                }
                Some(_) => {
                    (*tasks.add(prev)).state = TaskState::Running;
                }
                None => {}
            }
        }
    }

    if let Some((next, next_rsp, next_root, next_aspace, prev_root)) = next_info {
        unsafe {
            activate_stack(next);
        }
        mm::set_current(next_aspace);
        if next_root != prev_root {
            unsafe {
                cpu::write_cr3(next_root);
            }
        }
        SWITCHES.fetch_add(1, Ordering::Relaxed);
        unsafe {
            task_context_switch(ptr::addr_of_mut!((*task(prev)).rsp), next_rsp);
        }
        let _guard = SCHED_LOCK.lock();
        unsafe {
            reap_exited_locked(cpu);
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
    let index = CURRENT[cpu].load(Ordering::Acquire);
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
    let cpu = this_cpu();
    let index = CURRENT[cpu].load(Ordering::Acquire);
    {
        let _guard = SCHED_LOCK.lock();
        unsafe {
            (*task(index)).state = TaskState::Exited;
        }
    }
    yield_now();

    crate::println!("canq-x86: task {index} exited with no runnable task");
    cpu::halt()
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
