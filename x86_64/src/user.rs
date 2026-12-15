//! Ring-3 test tasks and the x86_64 syscall entry path.
//!
//! User programs use the Linux x86_64 syscall ABI.  The current test images
//! exercise `write`, `getpid`, `fork`, `execve`, `wait4` and
//! `exit`/`exit_group`; `execve` resolves against an embedded image registry
//! until an initramfs VFS exists.

use core::arch::{asm, global_asm};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static TRACE_PID: AtomicU64 = AtomicU64::new(0);
static TRACE_LAST: AtomicU64 = AtomicU64::new(0);
static TRACE_MASK: AtomicU64 = AtomicU64::new(0);
static TRACE_TID: AtomicU64 = AtomicU64::new(0);

use canq_common::futex::{
    BITSET_MATCH_ANY as FUTEX_BITSET_MATCH_ANY,
    CMP_REQUEUE as FUTEX_CMP_REQUEUE,
    CMP_REQUEUE_PI as FUTEX_CMP_REQUEUE_PI,
    Key as PiKey,
    LOCK_PI as FUTEX_LOCK_PI,
    LOCK_PI2 as FUTEX_LOCK_PI2,
    OWNER_DIED as FUTEX_OWNER_DIED,
    REQUEUE as FUTEX_REQUEUE,
    TID_MASK as FUTEX_TID_MASK,
    TRYLOCK_PI as FUTEX_TRYLOCK_PI,
    UNLOCK_PI as FUTEX_UNLOCK_PI,
    WAIT as FUTEX_WAIT,
    WAITERS as FUTEX_WAITERS_BIT,
    WAIT_BITSET as FUTEX_WAIT_BITSET,
    WAIT_REQUEUE_PI as FUTEX_WAIT_REQUEUE_PI,
    WAKE as FUTEX_WAKE,
    WAKE_BITSET as FUTEX_WAKE_BITSET,
};
use canq_common::pi::{PiEntry, PiTable};
use canq_common::poll::{FdSet, PollFd, FD_SET_WORDS};
use canq_common::syscall::Errno;
use canq_common::vfs::{
    DirRecord, FdOps, NodeStat, ResolveError, StatLayout, UserMemory, DIRENT_NAME_MAX,
    STAT_BUFFER_SIZE,
};

use crate::addr::{
    HHDM_BASE, KERNEL_BASE, USER_CODE_BASE, USER_DATA_BASE, USER_REPORT_BASE, USER_STACK_TOP,
};
use crate::mm::{AddressSpace, PROT_EXEC, PROT_READ, PROT_WRITE};
use crate::page_table::{
    copy_kernel_half, remap_4k, walk, zero_frame, FrameSource, PageTableBuilder, PAGE_SIZE,
    PTE_ADDR_MASK, PTE_COW, PTE_NX, PTE_PRESENT, PTE_USER, PTE_WRITE,
};
use crate::sync::SyncUnsafeCell;
use crate::{console, cpu, gdt, trace};

const MSR_STAR: u32 = 0xc000_0081;
const MSR_LSTAR: u32 = 0xc000_0082;
const MSR_FMASK: u32 = 0xc000_0084;
const EFER_SCE: u64 = 1;

static USER_AS: SyncUnsafeCell<AddressSpace> = SyncUnsafeCell::new(AddressSpace::EMPTY);
static SHADOW_AS: SyncUnsafeCell<AddressSpace> = SyncUnsafeCell::new(AddressSpace::EMPTY);
static ELF_AS: SyncUnsafeCell<AddressSpace> = SyncUnsafeCell::new(AddressSpace::EMPTY);
static USER_EXITS: AtomicU64 = AtomicU64::new(0);

// User programs use the Linux x86_64 syscall ABI:
//   rax = 0 read, 1 write, 39 getpid, 57 fork, 59 execve, 60 exit,
//   61 wait4, 231 exit_group, 4096 remap (Canq test syscall).
//
// The first program stays in ring 3 long enough for the LAPIC timer to
// interrupt it, writes two bytes through the COW data page, then exits.

global_asm!(
    r#"
    .section .rodata
    .global user_basic_code_start
    .global user_basic_code_end
user_basic_code_start:
    mov ecx, 0x04000000
1:
    dec ecx
    jnz 1b

    mov eax, 0x600000
    mov byte ptr [rax], 0x41
    mov byte ptr [rax], 0x42

    mov byte ptr [rsp - 8], 'U'
    mov eax, 1
    mov edi, 1
    lea rsi, [rsp - 8]
    mov edx, 1
    syscall

    mov eax, 60
    xor edi, edi
    syscall
2:
    jmp 2b
user_basic_code_end:
    .section .text
"#
);

extern "C" {
    static user_basic_code_start: u8;
    static user_basic_code_end: u8;
    static user_remap_code_start: u8;
    static user_remap_code_end: u8;
    static user_pi_code_start: u8;
    static user_pi_code_end: u8;
    static user_pi_chain_code_start: u8;
    static user_pi_chain_code_end: u8;
    static user_pi_exit_code_start: u8;
    static user_pi_exit_code_end: u8;
    static user_pi_many_code_start: u8;
    static user_pi_many_code_end: u8;
    static user_robust_code_start: u8;
    static user_robust_code_end: u8;
    static user_requeue_code_start: u8;
    static user_requeue_code_end: u8;
    static user_timed_wait_code_start: u8;
    static user_timed_wait_code_end: u8;
    static user_timeout_code_start: u8;
    static user_timeout_code_end: u8;
    static user_pi_timed_code_start: u8;
    static user_pi_timed_code_end: u8;
    static user_pi_dead_code_start: u8;
    static user_pi_dead_code_end: u8;
    static user_fork_code_start: u8;
    static user_fork_code_end: u8;
    static user_exec_code_start: u8;
    static user_exec_code_end: u8;
}

fn blob(start: &'static u8, end: &'static u8) -> &'static [u8] {
    unsafe {
        let len = end as *const u8 as usize - start as *const u8 as usize;
        core::slice::from_raw_parts(start as *const u8, len)
    }
}

fn basic_code() -> &'static [u8] {
    unsafe { blob(&user_basic_code_start, &user_basic_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_remap_code_start
    .global user_remap_code_end
user_remap_code_start:
    test rdi, rdi
    jz 2f

    // Reader: populate the TLB with the old mapping, then publish 0x42.
    mov eax, 0x600000
    mov dl, [rax]
    mov eax, 0x601000
    mov byte ptr [rax], 0x42

    mov ecx, 0x02000000
1:
    mov eax, 0x600000
    mov dl, [rax]
    cmp dl, 0x43
    je 3f
    dec ecx
    jnz 1b

    mov edi, 'F'
    call 9f
    mov eax, 60
    mov edi, 1
    syscall

3:
    mov eax, 0x601000
    mov byte ptr [rax], 0x43
    mov edi, 'R'
    call 9f
    mov eax, 60
    xor edi, edi
    syscall

2:
    // Remapper: wait for the reader's first read and then remap the page.
    mov ecx, 0x04000000
4:
    mov eax, 0x601000
    cmp byte ptr [rax], 0x42
    je 5f
    dec ecx
    jnz 4b

    mov edi, 'T'
    call 9f
    mov eax, 60
    mov edi, 1
    syscall

5:
    mov eax, 4096
    syscall
    test rax, rax
    jnz 6f
    mov edi, 'M'
    call 9f
    mov eax, 60
    xor edi, edi
    syscall
6:
    mov edi, 'E'
    call 9f
    mov eax, 60
    mov edi, 1
    syscall

    // write(1, &dil, 1), preserving rax across the call.
9:
    push rax
    mov byte ptr [rsp - 8], dil
    mov eax, 1
    mov edi, 1
    lea rsi, [rsp - 8]
    mov edx, 1
    syscall
    pop rax
    ret
user_remap_code_end:
    .section .text
"#
);

fn remap_code() -> &'static [u8] {
    unsafe { blob(&user_remap_code_start, &user_remap_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_pi_code_start
    .global user_pi_code_end
user_pi_code_start:
    cmp rdi, 1
    jne 20f

    // Low-priority owner: take the PI futex, publish, wait for the kernel's
    // go word, then unlock and exit.
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600008], 1
    mov ecx, 0x20000000
10:
    cmp dword ptr [0x600014], 0
    jne 11f
    dec ecx
    jnz 10b
    jmp 90f
11:
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600020], 1
    mov eax, 60
    xor edi, edi
    syscall

    // Medium-priority waiter.
20:
    cmp rdi, 2
    jne 30f
    mov ecx, 0x20000000
21:
    cmp dword ptr [0x600008], 1
    je 22f
    dec ecx
    jnz 21b
    jmp 90f
22:
    mov dword ptr [0x60000c], 2
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x60001c], 1
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov eax, 60
    xor edi, edi
    syscall

    // High-priority waiter: the kernel starts this after the medium waiter
    // has registered.  Unlock must hand the futex to this task first.
30:
    mov ecx, 0x20000000
31:
    cmp dword ptr [0x600008], 1
    je 32f
    dec ecx
    jnz 31b
    jmp 90f
32:
    mov dword ptr [0x600010], 3
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600018], 1
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov eax, 60
    xor edi, edi
    syscall

90:
    mov eax, 60
    mov edi, 1
    syscall
91:
    jmp 91b
user_pi_code_end:
    .section .text
"#
);

fn pi_code() -> &'static [u8] {
    unsafe { blob(&user_pi_code_start, &user_pi_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_pi_chain_code_start
    .global user_pi_chain_code_end
user_pi_chain_code_start:
    cmp rdi, 1
    jne 20f

    // T2: own the second PI futex and wait for the kernel's go word.
    mov eax, 202
    mov edi, 0x600004
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600008], 1
10:
    cmp dword ptr [0x600014], 0
    je 10b
    mov eax, 202
    mov edi, 0x600004
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600020], 1
    mov eax, 60
    xor edi, edi
    syscall

20:
    cmp rdi, 2
    jne 30f
    // T1: own L1, then block on L2 while still owning L1.
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x60000c], 1
    mov eax, 202
    mov edi, 0x600004
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600018], 1
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov eax, 202
    mov edi, 0x600004
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600024], 1
    mov eax, 60
    xor edi, edi
    syscall

30:
    // T3: wait until T1 owns L1, then block on L1.
    mov ecx, 0x20000000
31:
    cmp dword ptr [0x60000c], 1
    je 32f
    dec ecx
    jnz 31b
    jmp 90f
32:
    mov dword ptr [0x600010], 3
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x60001c], 1
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov eax, 60
    xor edi, edi
    syscall

90:
    mov eax, 60
    mov edi, 1
    syscall
91:
    jmp 91b
user_pi_chain_code_end:
    .section .text
"#
);

fn pi_chain_code() -> &'static [u8] {
    unsafe { blob(&user_pi_chain_code_start, &user_pi_chain_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_pi_exit_code_start
    .global user_pi_exit_code_end
user_pi_exit_code_start:
    cmp rdi, 1
    jne 20f

    // Owner: take the futex, wait for the kernel's go word, then exit
    // without unlocking.  The kernel must hand ownership to the waiter.
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600008], 1
10:
    cmp dword ptr [0x600010], 0
    je 10b
    mov eax, dword ptr [0x600000]
    mov dword ptr [0x600030], eax
    mov eax, 60
    xor edi, edi
    syscall

    // Waiter: announce, block in LOCK_PI, then release the inherited futex.
20:
    mov ecx, 0x20000000
21:
    cmp dword ptr [0x600008], 1
    je 22f
    dec ecx
    jnz 21b
    jmp 90f
22:
    mov dword ptr [0x60000c], 1
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    jns 23f
    cmp eax, 0xffffff7e
    jne 90f
23:
    mov eax, dword ptr [0x600000]
    mov dword ptr [0x600034], eax
    mov dword ptr [0x600014], 1
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov eax, 60
    xor edi, edi
    syscall

90:
    mov eax, 60
    mov edi, 1
    syscall
91:
    jmp 91b
user_pi_exit_code_end:
    .section .text
"#
);

fn pi_exit_code() -> &'static [u8] {
    unsafe { blob(&user_pi_exit_code_start, &user_pi_exit_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_pi_many_code_start
    .global user_pi_many_code_end
user_pi_many_code_start:
    mov r12d, edi
    cmp rdi, 1
    jne 20f

    // Owner: take the PI futex, wait for 12 waiters, then unlock.
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600008], 1
10:
    cmp dword ptr [0x600010], 0
    je 10b
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600014], 1
    mov eax, 60
    xor edi, edi
    syscall

20:
    // Waiter: count an attempt, block, acquire, count, unlock, exit.
    lock inc dword ptr [0x600018]
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    jns 21f
    cmp eax, 0xffffff7e
    jne 90f
21:
    lock inc dword ptr [0x60001c]
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov eax, 60
    xor edi, edi
    syscall

90:
    mov dword ptr [0x600020], r12d
    mov eax, 60
    mov edi, 1
    syscall
91:
    jmp 91b
user_pi_many_code_end:
    .section .text
"#
);

fn pi_many_code() -> &'static [u8] {
    unsafe { blob(&user_pi_many_code_start, &user_pi_many_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_robust_code_start
    .global user_robust_code_end
user_robust_code_start:
    cmp rdi, 1
    jne 20f

    // Owner: publish tid as a normal futex word, register a one-entry robust
    // list, wait for the waiter, then exit without unlocking.
    mov eax, 186
    syscall
    mov dword ptr [0x600000], eax
    mov qword ptr [0x600040], 0x600100
    mov qword ptr [0x600100], 0x600040
    mov qword ptr [0x600108], 0x40
    mov qword ptr [0x600110], 0
    mov eax, 273
    mov edi, 0x600100
    mov esi, 24
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov eax, 274
    xor edi, edi
    mov esi, 0x600120
    mov edx, 0x600128
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600008], 1
10:
    cmp dword ptr [0x600010], 0
    je 10b
    mov eax, 60
    xor edi, edi
    syscall

20:
    // Waiter: block on the normal futex, then report the word after the
    // robust walk wakes it.
    mov ecx, 0x20000000
21:
    cmp dword ptr [0x600008], 1
    je 22f
    dec ecx
    jnz 21b
    jmp 90f
22:
    mov dword ptr [0x60000c], 1
    mov eax, 202
    mov edi, 0x600000
    xor esi, esi
    mov edx, dword ptr [0x600000]
    xor r10d, r10d
    xor r8d, r8d
    xor r9d, r9d
    syscall
    test rax, rax
    js 90f
    mov eax, dword ptr [0x600000]
    mov dword ptr [0x600030], eax
    mov dword ptr [0x600014], 1
    mov eax, 60
    xor edi, edi
    syscall

90:
    mov eax, 60
    mov edi, 1
    syscall
91:
    jmp 91b
user_robust_code_end:
    .section .text
"#
);

fn robust_code() -> &'static [u8] {
    unsafe { blob(&user_robust_code_start, &user_robust_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_requeue_code_start
    .global user_requeue_code_end
user_requeue_code_start:
    cmp rdi, 1
    jne 20f

    // Waiter: WAIT_REQUEUE_PI on the condition, then report the acquired PI
    // mutex word before unlocking it.
    mov dword ptr [0x60000c], 1
    mov eax, 202
    mov edi, 0x600000
    mov esi, 11
    xor edx, edx
    xor r10d, r10d
    mov r8d, 0x600004
    xor r9d, r9d
    syscall
    test rax, rax
    js 90f
    mov eax, dword ptr [0x600004]
    mov dword ptr [0x600030], eax
    mov dword ptr [0x600014], 1
    mov eax, 202
    mov edi, 0x600004
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov eax, 60
    xor edi, edi
    syscall

20:
    // Signaler: wait until the waiter has published FUTEX_WAITERS, then
    // CMP_REQUEUE_PI the condition onto the PI mutex.
    mov ecx, 0x20000000
21:
    cmp dword ptr [0x60000c], 1
    je 22f
    dec ecx
    jnz 21b
    jmp 90f
22:
    mov ecx, 0x20000000
23:
    mov eax, dword ptr [0x600000]
    test eax, 0x80000000
    jnz 24f
    dec ecx
    jnz 23b
    jmp 90f
24:
    mov eax, 202
    mov edi, 0x600000
    mov esi, 12
    mov edx, 1
    mov r10, 1
    mov r8d, 0x600004
    xor r9d, r9d
    syscall
    cmp rax, 1
    jne 90f
    mov dword ptr [0x600018], 1
    mov eax, 60
    xor edi, edi
    syscall

90:
    mov eax, 60
    mov edi, 1
    syscall
91:
    jmp 91b
user_requeue_code_end:
    .section .text
"#
);

fn requeue_code() -> &'static [u8] {
    unsafe { blob(&user_requeue_code_start, &user_requeue_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_timed_wait_code_start
    .global user_timed_wait_code_end
user_timed_wait_code_start:
    cmp rdi, 1
    jne 20f

    // Waiter: sleep with a 1 second timeout.  The waker below must wake it
    // first, so the syscall returns 0 rather than -ETIMEDOUT.
    mov dword ptr [0x600008], 1
    mov qword ptr [0x600010], 1
    mov qword ptr [0x600018], 0
    mov eax, 202
    mov edi, 0x600000
    xor esi, esi
    xor edx, edx
    mov r10d, 0x600010
    xor r8d, r8d
    xor r9d, r9d
    syscall
    mov dword ptr [0x600004], eax
    mov dword ptr [0x600030], 1
    mov eax, 60
    xor edi, edi
    syscall

20:
    // Waker: wait for the waiter to publish its attempt, sleep for 50 ms so
    // the waiter is blocked, then wake it.
    mov ecx, 0x40000000
21:
    cmp dword ptr [0x600008], 1
    je 22f
    dec ecx
    jnz 21b
    jmp 90f
22:
    mov qword ptr [0x600020], 0
    mov qword ptr [0x600028], 50000000
    mov eax, 35
    mov edi, 0x600020
    xor esi, esi
    syscall
    mov eax, 202
    mov edi, 0x600000
    mov esi, 1
    mov edx, 1
    xor r10d, r10d
    xor r8d, r8d
    xor r9d, r9d
    syscall
    cmp rax, 1
    jne 90f
    mov dword ptr [0x60000c], 1
    mov eax, 60
    xor edi, edi
    syscall

90:
    mov eax, 60
    mov edi, 1
    syscall
91:
    jmp 91b
user_timed_wait_code_end:
    .section .text
"#
);

fn timed_wait_code() -> &'static [u8] {
    unsafe { blob(&user_timed_wait_code_start, &user_timed_wait_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_timeout_code_start
    .global user_timeout_code_end
user_timeout_code_start:
    // A 300 ms relative timeout on an unchanged word must expire.
    mov qword ptr [0x600010], 0
    mov qword ptr [0x600018], 300000000
    mov eax, 202
    mov edi, 0x600000
    xor esi, esi
    xor edx, edx
    mov r10d, 0x600010
    xor r8d, r8d
    xor r9d, r9d
    syscall
    mov dword ptr [0x600004], eax
    mov dword ptr [0x600030], 1
    mov eax, 60
    xor edi, edi
    syscall
user_timeout_code_end:
    .section .text
"#
);

fn timeout_code() -> &'static [u8] {
    unsafe { blob(&user_timeout_code_start, &user_timeout_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_pi_timed_code_start
    .global user_pi_timed_code_end
user_pi_timed_code_start:
    cmp rdi, 1
    jne 20f

    // Owner: take the PI mutex, then hold it until the kernel releases us.
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    xor r10d, r10d
    xor r8d, r8d
    xor r9d, r9d
    syscall
    test rax, rax
    jne 90f
    mov dword ptr [0x600004], 1
    mov ecx, 0x80000000
10:
    cmp dword ptr [0x600008], 1
    je 11f
    dec ecx
    jnz 10b
    jmp 90f
11:
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    jne 90f
    mov dword ptr [0x600028], 1
    mov eax, 60
    xor edi, edi
    syscall

20:
    // Waiter: LOCK_PI2 with a 200 ms timeout must expire, then a plain
    // LOCK_PI must acquire the mutex after the owner unlocks.
    mov ecx, 0x80000000
21:
    cmp dword ptr [0x600004], 1
    je 22f
    dec ecx
    jnz 21b
    jmp 90f
22:
    mov qword ptr [0x600018], 0
    mov qword ptr [0x600020], 200000000
    mov eax, 202
    mov edi, 0x600000
    mov esi, 13
    xor edx, edx
    mov r10d, 0x600018
    xor r8d, r8d
    xor r9d, r9d
    syscall
    mov dword ptr [0x60000c], eax
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    xor r10d, r10d
    xor r8d, r8d
    xor r9d, r9d
    syscall
    mov dword ptr [0x600010], eax
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    mov dword ptr [0x600014], 1
    mov eax, 60
    xor edi, edi
    syscall

90:
    mov eax, 60
    mov edi, 1
    syscall
91:
    jmp 91b
user_pi_timed_code_end:
    .section .text
"#
);

fn pi_timed_code() -> &'static [u8] {
    unsafe { blob(&user_pi_timed_code_start, &user_pi_timed_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_pi_dead_code_start
    .global user_pi_dead_code_end
user_pi_dead_code_start:
    cmp rdi, 1
    jne 20f

    // Owner: lock and exit without a waiter.
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov dword ptr [0x600008], 1
    mov eax, 60
    xor edi, edi
    syscall

20:
    // Late locker: must acquire with EOWNERDEAD, observe OWNER_DIED, unlock.
    mov ecx, 0x20000000
21:
    cmp dword ptr [0x600008], 1
    je 22f
    dec ecx
    jnz 21b
    jmp 90f
22:
    mov dword ptr [0x60000c], 1
    mov eax, 202
    mov edi, 0x600000
    mov esi, 6
    xor edx, edx
    syscall
    cmp eax, 0xffffff7e
    jne 90f
    mov eax, dword ptr [0x600000]
    mov dword ptr [0x600030], eax
    mov dword ptr [0x600014], 1
    mov eax, 202
    mov edi, 0x600000
    mov esi, 7
    xor edx, edx
    syscall
    test rax, rax
    js 90f
    mov eax, 60
    xor edi, edi
    syscall

90:
    mov eax, 60
    mov edi, 1
    syscall
91:
    jmp 91b
user_pi_dead_code_end:
    .section .text
"#
);

fn pi_dead_code() -> &'static [u8] {
    unsafe { blob(&user_pi_dead_code_start, &user_pi_dead_code_end) }
}

global_asm!(
    r#"
    .section .rodata
    .global user_fork_code_start
    .global user_fork_code_end
user_fork_code_start:
    mov eax, 57
    syscall
    test rax, rax
    js 3f
    jz 2f

    // Parent: wait for the child, verify its exit status, then exec /exec.
    mov r12, rax
1:
    mov eax, 61
    mov rdi, -1
    mov esi, 0x600000
    xor edx, edx
    xor r10d, r10d
    syscall
    cmp rax, r12
    jne 3f
    mov eax, dword ptr [0x600000]
    cmp eax, 0x2a00
    jne 3f
    mov edi, 'K'
    call 9f
    lea rdi, [rip + 8f]
    xor esi, esi
    xor edx, edx
    mov eax, 59
    syscall

3:
    mov edi, 'F'
    call 9f
    mov eax, 60
    mov edi, 99
    syscall

2:
    // Child: announce itself and exit with status 42.
    mov edi, 'C'
    call 9f
    mov eax, 60
    mov edi, 42
    syscall

8:
    .ascii "/exec\0"

9:
    push rax
    mov byte ptr [rsp - 8], dil
    mov eax, 1
    mov edi, 1
    lea rsi, [rsp - 8]
    mov edx, 1
    syscall
    pop rax
    ret
user_fork_code_end:

    .global user_exec_code_start
    .global user_exec_code_end
user_exec_code_start:
    mov edi, 'X'
    call 9f
    mov eax, 60
    mov edi, 21
    syscall
9:
    push rax
    mov byte ptr [rsp - 8], dil
    mov eax, 1
    mov edi, 1
    lea rsi, [rsp - 8]
    mov edx, 1
    syscall
    pop rax
    ret
user_exec_code_end:
    .section .text
"#
);

fn fork_code() -> &'static [u8] {
    unsafe { blob(&user_fork_code_start, &user_fork_code_end) }
}

fn exec_code() -> &'static [u8] {
    unsafe { blob(&user_exec_code_start, &user_exec_code_end) }
}

fn image_id_for_path(path: &[u8]) -> Option<u64> {
    match path {
        b"/init" => Some(0),
        b"/exec" => Some(1),
        b"/fork" => Some(2),
        b"/remap" => Some(3),
        _ => None,
    }
}

fn image_code(id: u64) -> Option<&'static [u8]> {
    match id {
        0 => Some(basic_code()),
        1 => Some(exec_code()),
        2 => Some(fork_code()),
        3 => Some(remap_code()),
        _ => None,
    }
}

/// User register state captured at `fork`, restored in the child.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UserContext {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rbx: u64,
    rbp: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rax: u64,
    rip: u64,
    rflags: u64,
    rsp: u64,
}

global_asm!(
    r#"
    .section .text
    .global user_fork_trampoline
user_fork_trampoline:
    // rdi points at the UserContext; rbx keeps that pointer while the
    // remaining user registers are restored.
    mov rbx, rdi
    mov ax, {user_ds}
    mov ds, ax
    mov es, ax

    push {user_ds}
    push qword ptr [rbx + 136]
    push qword ptr [rbx + 128]
    push {user_cs}
    push qword ptr [rbx + 120]

    mov r15, [rbx + 0]
    mov r14, [rbx + 8]
    mov r13, [rbx + 16]
    mov r12, [rbx + 24]
    mov r11, [rbx + 32]
    mov r10, [rbx + 40]
    mov r9,  [rbx + 48]
    mov r8,  [rbx + 56]
    mov rbp, [rbx + 72]
    mov rsi, [rbx + 88]
    mov rdx, [rbx + 96]
    mov rcx, [rbx + 104]
    mov rdi, [rbx + 80]
    mov rax, [rbx + 112]
    mov rbx, [rbx + 64]
    swapgs
    iretq
"#,
    user_ds = const gdt::USER_DS_RPL3 as u64,
    user_cs = const gdt::USER_CS_RPL3 as u64,
);

extern "C" {
    fn user_fork_trampoline(context: *const UserContext) -> !;
}

/// Layout of the values pushed by syscall_entry, in increasing memory order.
#[repr(C)]
#[allow(dead_code)]
pub(crate) struct SyscallFrame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rbx: u64,
    rbp: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rax: u64,
    user_rip: u64,
    user_rflags: u64,
    user_rsp: u64,
}

const _: () = {
    assert!(core::mem::offset_of!(SyscallFrame, rdi) == 10 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, rax) == 14 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, user_rip) == 15 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, user_rflags) == 16 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, user_rsp) == 17 * 8);
};

impl SyscallFrame {
    /// Capture the user register state for a forked child.  The child returns
    /// from the syscall with `rax = 0`.
    fn fork_context(&self) -> UserContext {
        UserContext {
            r15: self.r15,
            r14: self.r14,
            r13: self.r13,
            r12: self.r12,
            r11: 0,
            r10: self.r10,
            r9: self.r9,
            r8: self.r8,
            rbx: self.rbx,
            rbp: self.rbp,
            rdi: self.rdi,
            rsi: self.rsi,
            rdx: self.rdx,
            rcx: 0,
            rax: 0,
            rip: self.user_rip,
            rflags: self.user_rflags,
            rsp: self.user_rsp,
        }
    }

    /// Build the child context for `clone`: return after the syscall with
    /// `rax = 0` on `child_stack`.
    fn clone_context(&self, child_stack: u64) -> UserContext {
        UserContext {
            r15: self.r15,
            r14: self.r14,
            r13: self.r13,
            r12: self.r12,
            r11: 0,
            r10: self.r10,
            r9: self.r9,
            r8: self.r8,
            rbx: self.rbx,
            rbp: self.rbp,
            rdi: self.rdi,
            rsi: self.rsi,
            rdx: self.rdx,
            rcx: 0,
            rax: 0,
            rip: self.user_rip,
            rflags: self.user_rflags,
            rsp: child_stack,
        }
    }

    /// Reset the return frame for an exec'd image at `entry`/`rsp`.
    fn reset_for_exec_at(&mut self, entry: u64, rsp: u64) {
        self.r15 = 0;
        self.r14 = 0;
        self.r13 = 0;
        self.r12 = 0;
        self.r11 = 0;
        self.r10 = 0;
        self.r9 = 0;
        self.r8 = 0;
        self.rbx = 0;
        self.rbp = 0;
        self.rdi = 0;
        self.rsi = 0;
        self.rdx = 0;
        self.rcx = 0;
        self.rax = 0;
        self.user_rip = entry;
        self.user_rflags = 0x202;
        self.user_rsp = rsp;
    }

    /// Reset the return frame for one of the embedded test images.
    fn reset_for_exec(&mut self, arg: u64) {
        self.reset_for_exec_at(USER_CODE_BASE, USER_STACK_TOP - 16);
        self.rdi = arg;
    }
}

impl canq_common::trap::TrapContext for SyscallFrame {
    fn user_mode(&self) -> bool {
        true
    }

    fn pc(&self) -> u64 {
        self.user_rip
    }

    fn set_pc(&mut self, pc: u64) {
        self.user_rip = pc;
    }

    fn sp(&self) -> u64 {
        self.user_rsp
    }

    fn set_sp(&mut self, sp: u64) {
        self.user_rsp = sp;
    }

    fn return_value(&self) -> u64 {
        self.rax
    }

    fn set_return_value(&mut self, value: i64) {
        self.rax = value as u64;
    }
}

impl canq_common::trap::SyscallFrame for SyscallFrame {
    fn syscall_number(&self) -> u64 {
        self.rax
    }

    fn syscall_arg(&self, index: usize) -> u64 {
        match index {
            0 => self.rdi,
            1 => self.rsi,
            2 => self.rdx,
            3 => self.r10,
            4 => self.r8,
            5 => self.r9,
            _ => panic!("syscall argument index out of range"),
        }
    }

    fn advance_syscall(&mut self) {
        // SYSCALL already saved the next RIP in RCX/user_rip.
    }
}

global_asm!(
    r#"
    .section .text
    .global syscall_entry
syscall_entry:
    swapgs
    mov gs:[0], rsp
    mov rsp, gs:[8]

    push qword ptr gs:[0]
    push r11
    push rcx
    push rax
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push rbx
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    call task_fpu_save
    sti
    mov rbp, rsp
    mov rdi, rsp
    call syscall_dispatch
    cli
    mov rsp, rbp
    call task_fpu_restore

    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbx
    pop rbp
    pop rdi
    pop rsi
    pop rdx

    // The saved return RIP sits just above the saved return value.  Check it
    // with RAX as scratch before loading the real return value; R11 must stay
    // untouched because SYSRET takes RFLAGS from it.
    pop rax
    mov rax, [rsp + 8]
    shr rax, 47
    jnz 2f
    pop rax
    pop rcx
    pop r11

    pop rsp
    swapgs
    sysretq

2:
    mov rdi, [rsp + 8]
    call syscall_bad_rip
    hlt
    jmp 2b
"#
);

extern "C" {
    fn syscall_entry();
}

const SYS_READ: u64 = 0;
const SYS_WRITE: u64 = 1;
const SYS_OPEN: u64 = 2;
const SYS_CLOSE: u64 = 3;
const SYS_FSTAT: u64 = 5;
const SYS_LSEEK: u64 = 8;
const SYS_PREAD64: u64 = 17;
const SYS_MSYNC: u64 = 26;
const SYS_PWRITE64: u64 = 18;
const SYS_FTRUNCATE: u64 = 77;
const SYS_MREMAP: u64 = 25;
const SYS_MMAP: u64 = 9;
const SYS_MPROTECT: u64 = 10;
const SYS_READV: u64 = 19;
const SYS_WRITEV: u64 = 20;
const SYS_MUNMAP: u64 = 11;
const SYS_BRK: u64 = 12;
const SYS_RT_SIGACTION: u64 = 13;
const SYS_RT_SIGPROCMASK: u64 = 14;
const SYS_RT_SIGRETURN: u64 = 15;
const SYS_STAT: u64 = 4;
const SYS_LSTAT: u64 = 6;
const SYS_READLINK: u64 = 89;
const SYS_POLL: u64 = 7;
const SYS_CHMOD: u64 = 90;
const SYS_FCHMOD: u64 = 91;
const SYS_CHOWN: u64 = 92;
const SYS_FCHOWN: u64 = 93;
const SYS_LCHOWN: u64 = 94;
const SYS_UMASK: u64 = 95;
const SYS_GETRLIMIT: u64 = 97;
const SYS_GETRUSAGE: u64 = 98;
const SYS_SYSINFO: u64 = 99;
const SYS_SETUID: u64 = 105;
const SYS_SETGID: u64 = 106;
const SYS_GETGROUPS: u64 = 115;
const SYS_SETGROUPS: u64 = 116;
const SYS_SETRESUID: u64 = 117;
const SYS_GETRESUID: u64 = 118;
const SYS_SETRESGID: u64 = 119;
const SYS_GETRESGID: u64 = 120;
const SYS_SETSID: u64 = 112;
const SYS_SETPGID: u64 = 109;
const SYS_GETPGID: u64 = 121;
const SYS_GETSID: u64 = 124;
const SYS_CLOCK_GETRES: u64 = 229;
const SYS_IOCTL: u64 = 16;
const SYS_PIPE: u64 = 22;
const SYS_SELECT: u64 = 23;
const SYS_NANOSLEEP: u64 = 35;
const SYS_SOCKET: u64 = 41;
const SYS_CONNECT: u64 = 42;
const SYS_ACCEPT: u64 = 43;
const SYS_SENDTO: u64 = 44;
const SYS_RECVFROM: u64 = 45;
const SYS_SENDMSG: u64 = 46;
const SYS_RECVMSG: u64 = 47;
const SYS_SHUTDOWN: u64 = 48;
const SYS_BIND: u64 = 49;
const SYS_LISTEN: u64 = 50;
const SYS_GETSOCKNAME: u64 = 51;
const SYS_GETPEERNAME: u64 = 52;
const SYS_SOCKETPAIR: u64 = 53;
const SYS_SETSOCKOPT: u64 = 54;
const SYS_GETSOCKOPT: u64 = 55;
const SYS_ACCESS: u64 = 21;
const SYS_MADVISE: u64 = 28;
const SYS_DUP: u64 = 32;
const SYS_DUP2: u64 = 33;
const SYS_UNAME: u64 = 63;
const SYS_MKDIR: u64 = 83;
const SYS_LINK: u64 = 86;
const SYS_SYMLINK: u64 = 88;
const SYS_FACCESSAT: u64 = 269;
const SYS_FALLOCATE: u64 = 285;
const SYS_FACCESSAT2: u64 = 439;
const SYS_FLOCK: u64 = 73;
const SYS_FSYNC: u64 = 74;
const SYS_FDATASYNC: u64 = 75;
const SYS_FADVISE64: u64 = 221;
const SYS_PIDFD_OPEN: u64 = 434;
const SYS_CLONE3: u64 = 435;
const SYS_OPENAT2: u64 = 437;
const SYS_RENAME: u64 = 82;
const SYS_RMDIR: u64 = 84;
const SYS_UNLINK: u64 = 87;
const SYS_CHDIR: u64 = 80;
const SYS_FCHDIR: u64 = 81;
const SYS_FCNTL: u64 = 72;
const SYS_GETCWD: u64 = 79;
const SYS_GETUID: u64 = 102;
const SYS_GETGID: u64 = 104;
const SYS_GETEUID: u64 = 107;
const SYS_GETEGID: u64 = 108;
const SYS_GETPPID: u64 = 110;
const SYS_ARCH_PRCTL: u64 = 158;
const SYS_SET_TID_ADDRESS: u64 = 218;
const SYS_CLOCK_GETTIME: u64 = 228;
const SYS_CLOCK_NANOSLEEP: u64 = 230;
const SYS_GETTIMEOFDAY: u64 = 96;
const SYS_GETITIMER: u64 = 36;
const SYS_SENDFILE: u64 = 40;
const SYS_GETPRIORITY: u64 = 140;
const SYS_STATFS: u64 = 137;
const SYS_FSTATFS: u64 = 138;
const SYS_SETPRIORITY: u64 = 141;
const SYS_SETITIMER: u64 = 38;
const SYS_SCHED_GETAFFINITY: u64 = 204;
const SYS_SCHED_SETAFFINITY: u64 = 203;
const SYS_MEMBARRIER: u64 = 324;
const SYS_SET_ROBUST_LIST: u64 = 273;
const SYS_GET_ROBUST_LIST: u64 = 274;
const SYS_GETRANDOM: u64 = 318;
const SYS_SCHED_YIELD: u64 = 24;
const SYS_GETPID: u64 = 39;
const SYS_CLONE: u64 = 56;
const SYS_KILL: u64 = 62;
const SYS_VFORK: u64 = 58;
const SYS_FORK: u64 = 57;
const SYS_EXECVE: u64 = 59;
const SYS_EXIT: u64 = 60;
const SYS_WAIT4: u64 = 61;
const SYS_GETTID: u64 = 186;
const SYS_TKILL: u64 = 200;
const SYS_TGKILL: u64 = 234;
const SYS_EPOLL_WAIT: u64 = 232;
const SYS_EPOLL_PWAIT: u64 = 281;
const SYS_EPOLL_PWAIT2: u64 = 441;
const SYS_SIGNALFD4: u64 = 282;
const SYS_EVENTFD: u64 = 284;
const SYS_EVENTFD2: u64 = 290;
const SYS_TIMERFD_CREATE: u64 = 283;
const SYS_TIMERFD_SETTIME: u64 = 286;
const SYS_TIMERFD_GETTIME: u64 = 287;
const SYS_EPOLL_CTL: u64 = 233;
const SYS_ACCEPT4: u64 = 288;
const SYS_EPOLL_CREATE1: u64 = 291;
const SYS_PRLIMIT64: u64 = 302;
const SYS_PSELECT6: u64 = 270;
const SYS_PPOLL: u64 = 271;
const SYS_STATX: u64 = 332;
const SYS_PRCTL: u64 = 157;
const SYS_INOTIFY_INIT: u64 = 253;
const SYS_INOTIFY_ADD_WATCH: u64 = 254;
const SYS_INOTIFY_RM_WATCH: u64 = 255;
const SYS_INOTIFY_INIT1: u64 = 294;
const SYS_CLOSE_RANGE: u64 = 436;
const SYS_PIPE2: u64 = 293;
const SYS_FUTEX: u64 = 202;
const SYS_GETDENTS64: u64 = 217;
const SYS_EXIT_GROUP: u64 = 231;
const SYS_SIGALTSTACK: u64 = 131;
const SYS_OPENAT: u64 = 257;
const SYS_UNLINKAT: u64 = 263;
const SYS_DUP3: u64 = 292;
const SYS_MKDIRAT: u64 = 258;
const SYS_NEWFSTATAT: u64 = 262;
const SYS_CANQ_REMAP: u64 = 4096;
const SYS_CANQ_TRACE_DUMP: u64 = 4097;
const SYS_CANQ_PS: u64 = 4098;
const SYS_CANQ_TRACE: u64 = 4099;

const CLONE_VM: u64 = 0x0000_0100;
const CLONE_SIGHAND: u64 = 0x0000_0800;
const CLONE_VFORK: u64 = 0x0000_4000;
const CLONE_THREAD: u64 = 0x0001_0000;
const CLONE_SETTLS: u64 = 0x0008_0000;
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
const CLONE_CHILD_SETTID: u64 = 0x0100_0000;

const EOWNERDEAD: i64 = 130;
const MAX_PI_FUTEX: usize = 512;
const EDEADLK: i64 = 35;

const AT_FDCWD: i64 = canq_common::syscall::AT_FDCWD as i64;
const O_CREAT: u64 = canq_common::syscall::O_CREAT as u64;
const O_TRUNC: u64 = canq_common::syscall::O_TRUNC as u64;
const O_NONBLOCK: u64 = canq_common::syscall::O_NONBLOCK as u64;
const O_CLOEXEC: u64 = canq_common::syscall::O_CLOEXEC as u64;

const ENOENT: i64 = canq_common::syscall::ENOENT as i64;
const EPERM: i64 = canq_common::syscall::EPERM as i64;
const EINTR: i64 = canq_common::syscall::EINTR as i64;
const ESRCH: i64 = canq_common::syscall::ESRCH as i64;
const EACCES: i64 = canq_common::syscall::EACCES as i64;
const EEXIST: i64 = canq_common::syscall::EEXIST as i64;
const ENOSPC: i64 = canq_common::syscall::ENOSPC as i64;
const EBADF: i64 = canq_common::syscall::EBADF as i64;
const ECHILD: i64 = canq_common::syscall::ECHILD as i64;
const EAGAIN: i64 = canq_common::syscall::EAGAIN as i64;
const EAFNOSUPPORT: i64 = canq_common::syscall::EAFNOSUPPORT as i64;
const ENOMEM: i64 = canq_common::syscall::ENOMEM as i64;
const ENODEV: i64 = canq_common::syscall::ENODEV as i64;
const EFAULT: i64 = canq_common::syscall::EFAULT as i64;
const ENOEXEC: i64 = canq_common::syscall::ENOEXEC as i64;
const E2BIG: i64 = canq_common::syscall::E2BIG as i64;
const ENOTDIR: i64 = canq_common::syscall::ENOTDIR as i64;
const EISDIR: i64 = canq_common::syscall::EISDIR as i64;
const EINVAL: i64 = canq_common::syscall::EINVAL as i64;
const EROFS: i64 = canq_common::syscall::EROFS as i64;
const ERANGE: i64 = canq_common::syscall::ERANGE as i64;
const ENOTTY: i64 = canq_common::syscall::ENOTTY as i64;
const ENXIO: i64 = canq_common::syscall::ENXIO as i64;
const ENAMETOOLONG: i64 = canq_common::syscall::ENAMETOOLONG as i64;
const ELOOP: i64 = canq_common::syscall::ELOOP as i64;
const ENOSYS: i64 = canq_common::syscall::ENOSYS as i64;
const ETIMEDOUT: i64 = canq_common::syscall::ETIMEDOUT as i64;

#[no_mangle]
pub extern "C" fn syscall_dispatch(frame: *mut SyscallFrame) {
    let frame = unsafe { &mut *frame };
    let nr = frame.rax;
    trace::record(trace::SYSCALL_ENTER, nr, frame.rdi, 0);
    crate::task::set_current_syscall(nr);
    let trace_tid = TRACE_TID.load(Ordering::Relaxed);
    let pid_now = crate::task::current_pid();
    let tid_now = crate::task::current_tid();
    let traced = TRACE_PID.load(Ordering::Relaxed) == pid_now
        && pid_now != 0
        && (trace_tid == 0 || trace_tid == tid_now);
    let trace_this = traced && trace_wanted(nr);
    if trace_this {
        trace_syscall(nr, frame);
    }
    let result = match nr {
        SYS_READ => unsafe { sys_read(frame.rdi, frame.rsi, frame.rdx) },
        SYS_WRITE => unsafe { sys_write(frame.rdi, frame.rsi, frame.rdx) },
        SYS_OPEN => unsafe { sys_openat(AT_FDCWD, frame.rdi, frame.rsi, frame.rdx) },
        SYS_OPENAT => unsafe { sys_openat(frame.rdi as i64, frame.rsi, frame.rdx, frame.r10) },
        SYS_CLOSE => sys_close(frame.rdi),
        SYS_FSTAT => unsafe { sys_fstat(frame.rdi, frame.rsi) },
        SYS_NEWFSTATAT => unsafe { sys_fstatat(frame.rdi as i64, frame.rsi, frame.rdx, frame.r10) },
        SYS_LSEEK => unsafe { sys_lseek(frame.rdi, frame.rsi as i64, frame.rdx) },
        SYS_PREAD64 => unsafe {
            sys_pread64(frame.rdi, frame.rsi, frame.rdx, frame.r10 as i64)
        },
        SYS_PWRITE64 => unsafe {
            sys_pwrite64(frame.rdi, frame.rsi, frame.rdx, frame.r10 as i64)
        },
        SYS_FTRUNCATE => unsafe { sys_ftruncate(frame.rdi, frame.rsi as i64) },
        SYS_MMAP => unsafe {
            sys_mmap(
                frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9,
            )
        },
        SYS_MPROTECT => unsafe { sys_mprotect(frame.rdi, frame.rsi, frame.rdx) },
        SYS_WRITEV => unsafe { sys_writev(frame.rdi, frame.rsi, frame.rdx) },
        SYS_READV => unsafe { sys_readv(frame.rdi, frame.rsi, frame.rdx) },
        SYS_MUNMAP => unsafe { sys_munmap(frame.rdi, frame.rsi) },
        SYS_MREMAP => unsafe { sys_mremap(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8) },
        SYS_FSYNC | SYS_FDATASYNC | SYS_FADVISE64 | SYS_FLOCK | SYS_MSYNC => 0,
        SYS_SIGALTSTACK => unsafe { sys_sigaltstack(frame.rdi, frame.rsi) },
        SYS_PIDFD_OPEN | SYS_CLONE3 | SYS_OPENAT2 => -ENOSYS,
        SYS_BRK => unsafe { sys_brk(frame.rdi) },
        SYS_GETDENTS64 => unsafe { sys_getdents64(frame.rdi, frame.rsi, frame.rdx) },
        SYS_SCHED_YIELD => {
            crate::task::yield_now();
            0
        }
        SYS_GETPID => crate::task::current_pid() as i64,
        SYS_GETTID => crate::task::current_tid() as i64,
        SYS_GETPPID => crate::proc::parent_of(crate::task::current_pid()) as i64,
        SYS_GETUID | SYS_GETGID | SYS_GETEUID | SYS_GETEGID => 0,
        SYS_ARCH_PRCTL => unsafe { sys_arch_prctl(frame.rdi, frame.rsi) },
        SYS_SET_TID_ADDRESS => {
            crate::task::set_current_clear_child_tid(frame.rdi);
            crate::task::current_tid() as i64
        }
        SYS_SET_ROBUST_LIST => unsafe { sys_set_robust_list(frame.rdi, frame.rsi) },
        SYS_GET_ROBUST_LIST => unsafe {
            sys_get_robust_list(frame.rdi, frame.rsi, frame.rdx)
        },
        SYS_RT_SIGACTION => unsafe { sys_rt_sigaction(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
        SYS_RT_SIGPROCMASK => unsafe {
            sys_rt_sigprocmask(frame.rdi, frame.rsi, frame.rdx, frame.r10)
        },
        SYS_RT_SIGRETURN => unsafe { sys_rt_sigreturn(frame) },
        SYS_KILL => unsafe { sys_kill(frame.rdi as i64, frame.rsi) },
        SYS_TKILL => unsafe { sys_tkill(frame.rdi, frame.rsi) },
        SYS_TGKILL => unsafe { sys_tgkill(frame.rdi, frame.rsi, frame.rdx) },
        SYS_IOCTL => unsafe { sys_ioctl(frame.rdi, frame.rsi, frame.rdx) },
        SYS_STAT | SYS_LSTAT => unsafe { sys_fstatat(AT_FDCWD, frame.rdi, frame.rsi, 0) },
        SYS_READLINK => unsafe { sys_readlink(frame.rdi, frame.rsi, frame.rdx) },
        SYS_POLL => unsafe { sys_poll(frame.rdi, frame.rsi as u32, frame.rdx as i32) },
        SYS_SOCKET => sys_socket(frame.rdi, frame.rsi),
        SYS_CONNECT => unsafe { sys_connect(frame.rdi, frame.rsi, frame.rdx) },
        SYS_ACCEPT | SYS_ACCEPT4 => unsafe {
            sys_accept(
                frame.rdi,
                frame.rsi,
                frame.rdx,
                frame.r10,
                nr == SYS_ACCEPT4,
            )
        },
        SYS_SENDTO => unsafe { sys_sendto(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
        SYS_RECVFROM => unsafe { sys_recvfrom(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
        SYS_SENDMSG => unsafe { sys_sendmsg(frame.rdi, frame.rsi, frame.rdx) },
        SYS_RECVMSG => unsafe { sys_recvmsg(frame.rdi, frame.rsi, frame.rdx) },
        SYS_BIND => unsafe { sys_bind(frame.rdi, frame.rsi, frame.rdx) },
        SYS_LISTEN => sys_listen(frame.rdi, frame.rsi),
        SYS_GETSOCKNAME | SYS_GETPEERNAME => unsafe {
            sys_sockname(frame.rdi, frame.rsi, frame.rdx, nr == SYS_GETPEERNAME)
        },
        SYS_SOCKETPAIR => unsafe { sys_socketpair(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
        SYS_SETSOCKOPT => unsafe {
            sys_setsockopt(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8)
        },
        SYS_GETSOCKOPT => unsafe {
            sys_getsockopt(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8)
        },
        SYS_SHUTDOWN => sys_shutdown(frame.rdi, frame.rsi),
        SYS_EPOLL_CREATE1 => sys_epoll_create1(frame.rdi),
        SYS_EPOLL_CTL => unsafe { sys_epoll_ctl(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
        SYS_EPOLL_WAIT => unsafe {
            sys_epoll_wait(frame.rdi, frame.rsi, frame.rdx, frame.r10 as i32)
        },
        SYS_EPOLL_PWAIT => unsafe {
            sys_epoll_wait(frame.rdi, frame.rsi, frame.rdx, frame.r10 as i32)
        },
        SYS_EPOLL_PWAIT2 => unsafe {
            sys_epoll_pwait2(frame.rdi, frame.rsi, frame.rdx, frame.r10)
        },
        SYS_SIGNALFD4 => unsafe {
            sys_signalfd4(frame.rdi as i64, frame.rsi, frame.rdx, frame.r10)
        },
        SYS_EVENTFD => sys_eventfd(frame.rdi, 0),
        SYS_EVENTFD2 => sys_eventfd(frame.rdi, frame.rsi),
        SYS_TIMERFD_CREATE => sys_timerfd_create(frame.rdi as i32, frame.rsi),
        SYS_TIMERFD_SETTIME => unsafe {
            sys_timerfd_settime(frame.rdi, frame.rsi, frame.rdx, frame.r10)
        },
        SYS_TIMERFD_GETTIME => unsafe { sys_timerfd_gettime(frame.rdi, frame.rsi) },
        SYS_SENDFILE => unsafe { sys_sendfile(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
        SYS_STATFS => unsafe { sys_statfs(frame.rdi, frame.rsi) },
        SYS_FSTATFS => unsafe { sys_statfs(0, frame.rsi) },
        SYS_GETPRIORITY => 20,
        SYS_SETPRIORITY => 0,
        SYS_GETITIMER => unsafe {
            if frame.rsi != 0 {
                let zero = [0u8; 32];
                if !crate::mm::write_user_bytes(frame.rsi, &zero) {
                    -EFAULT
                } else {
                    0
                }
            } else {
                0
            }
        },
        SYS_SETITIMER => 0,
        SYS_SCHED_GETAFFINITY => unsafe { sys_getaffinity(frame.rsi, frame.rdx) },
        SYS_SCHED_SETAFFINITY => 0,
        SYS_MEMBARRIER => 0,
        SYS_PIPE | SYS_PIPE2 => unsafe { sys_pipe(frame.rdi, nr == SYS_PIPE2, frame.rsi) },
        SYS_SELECT => unsafe { sys_select(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8) },
        SYS_PSELECT6 => unsafe { sys_select(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8) },
        SYS_PPOLL => unsafe { sys_ppoll(frame.rdi, frame.rsi, frame.rdx) },
        SYS_INOTIFY_INIT => sys_inotify_init(0),
        SYS_INOTIFY_INIT1 => sys_inotify_init(frame.rdi),
        SYS_INOTIFY_ADD_WATCH => unsafe {
            sys_inotify_add_watch(frame.rdi, frame.rsi, frame.rdx as u32)
        },
        SYS_INOTIFY_RM_WATCH => sys_inotify_rm_watch(frame.rdi, frame.rsi as i32),
        SYS_CLOSE_RANGE => sys_close_range(frame.rdi, frame.rsi, frame.rdx),
        SYS_STATX => unsafe {
            sys_statx(frame.rdi as i64, frame.rsi, frame.rdx, frame.r10, frame.r8)
        },
        SYS_PRCTL => unsafe { sys_prctl(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
        SYS_UMASK => 0,
        SYS_CHMOD | SYS_FCHMOD | SYS_CHOWN | SYS_FCHOWN | SYS_LCHOWN => 0,
        SYS_GETRLIMIT => unsafe { sys_getrlimit(frame.rdi, frame.rsi) },
        SYS_PRLIMIT64 => unsafe { sys_prlimit64(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
        SYS_SYSINFO => unsafe { sys_sysinfo(frame.rdi) },
        SYS_GETRUSAGE => unsafe {
            let zero = [0u8; 144];
            if frame.rsi != 0 && !crate::mm::write_user_bytes(frame.rsi, &zero) {
                -EFAULT
            } else {
                0
            }
        },
        SYS_SETUID | SYS_SETGID | SYS_SETGROUPS | SYS_SETRESUID | SYS_SETRESGID => 0,
        SYS_GETGROUPS => 0,
        SYS_GETRESUID | SYS_GETRESGID => unsafe {
            if frame.rdi != 0
                && (!crate::mm::write_user_bytes(frame.rdi, &0u32.to_ne_bytes())
                    || !crate::mm::write_user_bytes(frame.rsi, &0u32.to_ne_bytes())
                    || !crate::mm::write_user_bytes(frame.rdx, &0u32.to_ne_bytes()))
            {
                -EFAULT
            } else {
                0
            }
        },
        SYS_SETSID => sys_setsid(crate::task::current_pid()),
        SYS_SETPGID => sys_setpgid(
            crate::task::current_pid(),
            frame.rdi as i64,
            frame.rsi as i64,
        ),
        SYS_GETPGID => sys_getpgid(crate::task::current_pid(), frame.rdi as i64),
        SYS_GETSID => sys_getsid(crate::task::current_pid(), frame.rdi as i64),
        SYS_CLOCK_GETRES => unsafe { sys_clock_getres(frame.rsi) },
        SYS_NANOSLEEP => unsafe { sys_nanosleep(frame.rdi, frame.rsi) },
        SYS_CLOCK_NANOSLEEP => unsafe { sys_nanosleep(frame.rdx, frame.r10) },
        SYS_GETTIMEOFDAY => unsafe { sys_gettimeofday(frame.rdi, frame.rsi) },
        SYS_MADVISE => 0,
        SYS_FUTEX => unsafe {
            sys_futex(
                frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9,
            )
        },
        SYS_DUP => {
            let fds = X86Fds {
                pid: crate::task::current_pid(),
            };
            match canq_common::syscall::dup_fd(&fds, frame.rdi as usize) {
                Ok(fd) => fd as i64,
                Err(error) => -(error as i64),
            }
        }
        SYS_DUP2 => {
            let fds = X86Fds {
                pid: crate::task::current_pid(),
            };
            match canq_common::syscall::dup2_fd(
                &fds,
                frame.rdi as usize,
                frame.rsi as usize,
            ) {
                Ok(fd) => fd as i64,
                Err(error) => -(error as i64),
            }
        }
        SYS_DUP3 => {
            let fds = X86Fds {
                pid: crate::task::current_pid(),
            };
            match canq_common::syscall::dup3_fd(&fds, frame.rdi, frame.rsi, frame.rdx) {
                Ok(fd) => fd as i64,
                Err(error) => -(error as i64),
            }
        }
        SYS_UNAME => unsafe { sys_uname(frame.rdi) },
        SYS_LINK => unsafe { sys_link(frame.rdi, frame.rsi) },
        SYS_SYMLINK => unsafe { sys_symlink(frame.rdi, frame.rsi) },
        SYS_FACCESSAT => unsafe { sys_access(frame.rsi) },
        SYS_FACCESSAT2 => unsafe { sys_access(frame.rsi) },
        SYS_FALLOCATE => 0,
        SYS_RENAME => unsafe { sys_rename(frame.rdi, frame.rsi) },
        SYS_MKDIR => unsafe { sys_mkdir(frame.rdi) },
        SYS_MKDIRAT => unsafe { sys_mkdir(frame.rsi) },
        SYS_RMDIR => unsafe { sys_unlink(frame.rdi, true) },
        SYS_UNLINK => unsafe { sys_unlink(frame.rdi, false) },
        SYS_UNLINKAT => unsafe { sys_unlink(frame.rsi, frame.rdx & 0x200 != 0) },
        SYS_FCNTL => sys_fcntl(frame.rdi, frame.rsi, frame.rdx),
        SYS_GETCWD => unsafe { sys_getcwd(frame.rdi, frame.rsi) },
        SYS_CHDIR => unsafe { sys_chdir(frame.rdi) },
        SYS_FCHDIR => unsafe { sys_fchdir(frame.rdi) },
        SYS_ACCESS => unsafe { sys_access(frame.rdi) },
        SYS_CLOCK_GETTIME => unsafe { sys_clock_gettime(frame.rdi, frame.rsi) },
        SYS_GETRANDOM => unsafe { sys_getrandom(frame.rdi, frame.rsi, frame.rdx) },
        SYS_CLONE => unsafe { sys_clone(frame) },
        SYS_FORK | SYS_VFORK => unsafe { sys_fork(frame) },
        SYS_EXECVE => unsafe { sys_execve(frame.rdi, frame.rsi, frame.rdx, frame) },
        SYS_WAIT4 => unsafe { sys_wait4(frame.rdi as i64, frame.rsi, frame.rdx, frame.r10) },
        SYS_EXIT => {
            let status = frame.rdi as i64;
            trace::record(trace::SYSCALL_EXIT, nr, status as u64, 0);
            USER_EXITS.fetch_add(1, Ordering::Release);
            crate::task::exit_current(status);
        }
        SYS_EXIT_GROUP => {
            let status = frame.rdi as i64;
            trace::record(trace::SYSCALL_EXIT, nr, status as u64, 0);
            USER_EXITS.fetch_add(1, Ordering::Release);
            crate::task::exit_other_threads(status);
            crate::task::exit_current(status);
        }
        SYS_CANQ_REMAP => {
            if unsafe { remap_data_page() } {
                0
            } else {
                -EAGAIN
            }
        }
        SYS_CANQ_TRACE_DUMP => {
            trace::dump();
            0
        }
        SYS_CANQ_PS => {
            crate::task::dump();
            crate::proc::dump();
            crate::net::dump();
            0
        }
        SYS_CANQ_TRACE => {
            TRACE_PID.store(frame.rdi, Ordering::Relaxed);
            TRACE_MASK.store(frame.rsi, Ordering::Relaxed);
            TRACE_TID.store(frame.rdx, Ordering::Relaxed);
            crate::println!(
                "canq-x86: tracing pid={} mask={:#x} tid={}",
                frame.rdi,
                frame.rsi,
                frame.rdx
            );
            0
        }
        _ => {
            crate::println!(
                "canq-x86: unimplemented syscall {nr} rip={:#x}",
                frame.user_rip
            );
            -ENOSYS
        }
    };

    if trace_this {
        TRACE_LAST.store(result as u64, Ordering::Relaxed);
    }
    canq_common::trap::apply(
        frame,
        canq_common::trap::SyscallAction::Return(result),
    );
    unsafe {
        deliver_pending(frame);
    }
    crate::task::poll_wakeups();
    crate::task::clear_current_syscall();
    trace::record(trace::SYSCALL_EXIT, nr, frame.rax, 0);
    if let Some(status) = crate::task::exit_requested() {
        crate::task::exit_current(status);
    }
}

struct TraceLine {
    data: [u8; 320],
    len: usize,
}

impl core::fmt::Write for TraceLine {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let n = core::cmp::min(bytes.len(), self.data.len() - self.len);
        self.data[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
        Ok(())
    }
}

fn trace_wanted(nr: u64) -> bool {
    let mask = TRACE_MASK.load(Ordering::Relaxed);
    mask == 0 || (nr < 64 && mask & (1u64 << nr) != 0)
}

fn trace_syscall(nr: u64, frame: &SyscallFrame) {
    use core::fmt::Write;
    let mut line = TraceLine {
        data: [0; 320],
        len: 0,
    };
    let _ = write!(
        line,
        "canq-x86: trace tid={} nr={nr} rip={:#x} prev={} a0={:#x} a1={:#x} a2={:#x} a3={:#x}",
        crate::task::current_tid(),
        frame.user_rip,
        TRACE_LAST.load(Ordering::Relaxed) as i64,
        frame.rdi,
        frame.rsi,
        frame.rdx,
        frame.r10
    );
    let path = match nr {
        2 | 59 | 80 | 82 | 83 | 86 | 87 | 88 | 89 => Some(frame.rdi),
        257 | 258 | 259 | 260 | 262 | 263 | 264 | 265 | 266 | 267 | 268 | 269 | 316 | 332 => {
            Some(frame.rsi)
        }
        _ => None,
    };
    if let Some(ptr) = path {
        let mut text = [0u8; 128];
        let mut used = 0;
        for index in 0..text.len() {
            if !unsafe {
                crate::mm::read_user_bytes(ptr + index as u64, &mut text[index..index + 1])
            } {
                break;
            }
            if text[index] == 0 {
                break;
            }
            used += 1;
        }
        let _ = write!(
            line,
            " path={:?}",
            core::str::from_utf8(&text[..used]).unwrap_or("?")
        );
    }
    if nr == 42 || nr == 49 {
        let mut raw = [0u8; 110];
        let len = core::cmp::min(frame.rdx as usize, 110);
        if len >= 2 && unsafe { crate::mm::read_user_bytes(frame.rsi, &mut raw[..len]) } {
            let family = u16::from_ne_bytes([raw[0], raw[1]]);
            let path = &raw[2..len];
            let _ = write!(
                line,
                " family={family} addr={:?}",
                core::str::from_utf8(path).unwrap_or("?")
            );
        }
    }
    if nr == 9 {
        let fd = frame.r8;
        let flags = frame.r10;
        let _ = write!(line, " fd={fd} flags={flags:#x}");
        if flags & 0x20 == 0 {
            if let Some(desc) = crate::proc::fd_get(crate::task::current_pid(), fd) {
                let path = crate::vfs::path_of(desc.index);
                let _ = write!(
                    line,
                    " file={:?}",
                    core::str::from_utf8(path).unwrap_or("?")
                );
            }
        }
    }
    if nr == 1 {
        let mut text = [0u8; 64];
        let mut used = 0;
        for index in 0..text.len() {
            if !unsafe {
                crate::mm::read_user_bytes(frame.rsi + index as u64, &mut text[index..index + 1])
            } {
                break;
            }
            used += 1;
        }
        let _ = write!(
            line,
            " data={:?}",
            core::str::from_utf8(&text[..used]).unwrap_or("?")
        );
    }
    if nr == 231 || nr == 1 {
        let mut stack = [0u8; 64];
        if unsafe { crate::mm::read_user_bytes(frame.user_rsp, &mut stack) } {
            let _ = write!(line, " stack=");
            for chunk in stack.chunks(8) {
                let value = u64::from_ne_bytes(chunk.try_into().unwrap());
                let _ = write!(line, " {value:#x}");
            }
        }
    }
    let _ = write!(line, "\n");
    crate::console::write_bytes(&line.data[..line.len]);
}

fn this_cpu() -> usize {
    let pc = unsafe { crate::percpu::current() };
    if pc.is_null() {
        0
    } else {
        unsafe { (*pc).cpu_index as usize }
    }
}

fn write_console(buf: u64, len: u64) -> i64 {
    if len > 1024 * 1024 {
        return -EINVAL;
    }
    let mut chunk = [0u8; 256];
    let mut done = 0u64;
    unsafe {
        while done < len {
            let n = core::cmp::min(chunk.len() as u64, len - done) as usize;
            if !crate::mm::read_user_bytes(buf.wrapping_add(done), &mut chunk[..n]) {
                return if done != 0 { done as i64 } else { -EFAULT };
            }
            console::write_bytes(&chunk[..n]);
            done += n as u64;
        }
    }
    done as i64
}

/// Read a NUL-terminated user path into a fixed buffer.
unsafe fn read_path(ptr: u64) -> Result<([u8; 256], usize), i64> {
    if ptr == 0 {
        return Err(-EFAULT);
    }
    let mut buf = [0u8; 256];
    for len in 0..buf.len() {
        if !crate::mm::read_user_bytes(ptr + len as u64, &mut buf[len..len + 1]) {
            return Err(-EFAULT);
        }
        if buf[len] == 0 {
            if len == 0 {
                return Err(-ENOENT);
            }
            return Ok((buf, len));
        }
    }
    Err(-ENAMETOOLONG)
}

/// Make a path absolute, collapse repeated slashes, and resolve `.`/`..`
/// components.  The VFS stores exact full paths, so ordinary directory-
/// relative operations such as `opendir(".")` depend on this.
fn normalize_path(path: &[u8], out: &mut [u8; 256]) -> Result<usize, i64> {
    if path.is_empty() {
        return Err(-ENAMETOOLONG);
    }
    canq_common::path::normalize(path, out).ok_or(-ENAMETOOLONG)
}

/// Check dot-component handling without needing a user process.
fn path_normalize_tests() {
    let cases: &[(&[u8], &[u8])] = &[
        (b"/", b"/"),
        (b"/.", b"/"),
        (b"/..", b"/"),
        (b"/a/../b", b"/b"),
        (b"/a/./b", b"/a/b"),
        (b"//tmp//./home/../Desktop/", b"/tmp/Desktop"),
    ];
    let mut out = [0u8; 256];
    for &(input, expected) in cases {
        let len = normalize_path(input, &mut out).expect("path normalization failed");
        assert_eq!(&out[..len], expected, "normalize {:?}", input);
    }
    crate::println!("canq-x86: path normalization ok");
}

unsafe fn resolve_path(ptr: u64, buf: &mut [u8; 256]) -> Result<usize, i64> {
    let (raw, len) = read_path(ptr)?;
    if raw[0] == b'/' {
        return normalize_path(&raw[..len], buf);
    }
    let pid = crate::task::current_pid();
    let mut cwd = [0u8; 256];
    let cwd_len = crate::proc::getcwd(pid, &mut cwd);
    let mut joined = [0u8; 512];
    if cwd_len >= joined.len() {
        return Err(-ENAMETOOLONG);
    }
    joined[..cwd_len].copy_from_slice(&cwd[..cwd_len]);
    let mut used = cwd_len;
    if used == 0 || joined[used - 1] != b'/' {
        joined[used] = b'/';
        used += 1;
    }
    if used + len > joined.len() {
        return Err(-ENAMETOOLONG);
    }
    joined[used..used + len].copy_from_slice(&raw[..len]);
    normalize_path(&joined[..used + len], buf)
}

fn resolve_errno(error: ResolveError) -> i64 {
    -(error.errno() as i64)
}

/// Resolve a user path to a VFS node and its canonical absolute path.
unsafe fn resolve_node(
    path_ptr: u64,
    follow: bool,
    path: &mut [u8; 256],
    canon: &mut [u8; 256],
) -> Result<(u16, usize), i64> {
    let len = resolve_path(path_ptr, path)?;
    let (index, canon_len) =
        crate::vfs::resolve(&path[..len], follow, canon).map_err(resolve_errno)?;
    Ok((index, canon_len))
}

/// `sendfile(out, in, offset, count)`: copy a regular file to a console,
/// writable file or socket.  The offset pointer updates in place when given.
unsafe fn sys_sendfile(out_fd: u64, in_fd: u64, offset_ptr: u64, count: u64) -> i64 {
    let pid = crate::task::current_pid();
    let Some(in_desc) = crate::proc::fd_get(pid, in_fd) else {
        return -EBADF;
    };
    let Some(out_desc) = crate::proc::fd_get(pid, out_fd) else {
        return -EBADF;
    };
    if in_desc.kind != crate::proc::KIND_VFS || crate::vfs::is_device(in_desc.index) {
        return -EINVAL;
    }
    let Some(data) = crate::vfs::data(in_desc.index) else {
        return -EBADF;
    };
    let mut pos = in_desc.offset;
    if offset_ptr != 0 {
        let mut raw = [0u8; 8];
        if !crate::mm::read_user_bytes(offset_ptr, &mut raw) {
            return -EFAULT;
        }
        pos = u64::from_ne_bytes(raw);
    }
    let out_start = out_desc.offset;
    let mut done = 0u64;
    let mut chunk = [0u8; 4096];
    while done < count && pos < data.len() as u64 {
        let n = core::cmp::min(
            core::cmp::min(chunk.len() as u64, count - done),
            data.len() as u64 - pos,
        ) as usize;
        chunk[..n].copy_from_slice(&data[pos as usize..pos as usize + n]);
        let written = if out_desc.console {
            crate::console::write_bytes(&chunk[..n]);
            n as i64
        } else if out_desc.kind == crate::proc::KIND_SOCKET {
            loop {
                let rc = crate::net::send(out_desc.index, &chunk[..n]);
                if rc == -crate::net::EAGAIN {
                    crate::task::yield_now();
                    continue;
                }
                break rc;
            }
        } else if crate::vfs::is_writable(out_desc.index) {
            crate::vfs::write(out_desc.index, out_start + done, &chunk[..n]) as i64
        } else {
            -EINVAL
        };
        if written <= 0 {
            return if done != 0 { done as i64 } else { written };
        }
        done += written as u64;
        pos += written as u64;
        if (written as usize) < n {
            break;
        }
    }
    if offset_ptr != 0 {
        if !crate::mm::write_user_bytes(offset_ptr, &pos.to_ne_bytes()) {
            return -EFAULT;
        }
    } else {
        crate::proc::fd_set_offset(pid, in_fd, pos);
    }
    if !out_desc.console {
        crate::proc::fd_set_offset(pid, out_fd, out_start + done);
    }
    done as i64
}

fn errno_from_i64(error: i64) -> Errno {
    (-error) as Errno
}

struct X86Fds {
    pid: u64,
}

impl UserMemory for X86Fds {
    fn copy_in(&self, addr: usize, dst: &mut [u8]) -> Result<(), Errno> {
        if unsafe { crate::mm::read_user_bytes(addr as u64, dst) } {
            Ok(())
        } else {
            Err(canq_common::syscall::EFAULT)
        }
    }

    fn copy_out(&self, addr: usize, src: &[u8]) -> Result<(), Errno> {
        if unsafe { crate::mm::write_user_bytes(addr as u64, src) } {
            Ok(())
        } else {
            Err(canq_common::syscall::EFAULT)
        }
    }
}

fn x86_socket_read_buf(index: u16, dst: &mut [u8], flags: u64) -> Result<usize, Errno> {
    if dst.is_empty() {
        return Ok(0);
    }
    loop {
        let epoch = crate::task::wait_epoch();
        let n = crate::net::recv(index, dst);
        if n == -crate::net::EAGAIN {
            if flags & O_NONBLOCK != 0 {
                return Err(canq_common::syscall::EAGAIN);
            }
            let pid = crate::task::current_pid();
            if crate::proc::has_interrupt(
                pid,
                crate::task::current_tid(),
                crate::task::current_blocked(),
            ) {
                return Err(canq_common::syscall::EINTR);
            }
            crate::task::block_current_wait(epoch, 0);
            continue;
        }
        if n < 0 {
            return Err(errno_from_i64(n));
        }
        return Ok(n as usize);
    }
}

fn x86_socket_write_buf(index: u16, src: &[u8], flags: u64) -> Result<usize, Errno> {
    if src.is_empty() {
        return Ok(0);
    }
    let mut done = 0usize;
    while done < src.len() {
        let want = src.len() - done;
        let n = crate::net::send(index, &src[done..]);
        if n == -crate::net::EAGAIN {
            if flags & O_NONBLOCK != 0 {
                return if done != 0 {
                    Ok(done)
                } else {
                    Err(canq_common::syscall::EAGAIN)
                };
            }
            let pid = crate::task::current_pid();
            if crate::proc::has_interrupt(
                pid,
                crate::task::current_tid(),
                crate::task::current_blocked(),
            ) {
                return if done != 0 {
                    Ok(done)
                } else {
                    Err(canq_common::syscall::EINTR)
                };
            }
            crate::task::yield_now();
            continue;
        }
        if n < 0 {
            return if done != 0 {
                Ok(done)
            } else {
                Err(errno_from_i64(n))
            };
        }
        let n = n as usize;
        done += n;
        if n < want {
            break;
        }
    }
    Ok(done)
}

fn x86_read_pty_buf(number: usize, master: bool, dst: &mut [u8]) -> Result<usize, Errno> {
    let n = core::cmp::min(dst.len(), 1024);
    if n == 0 {
        return Ok(0);
    }
    let result = if master {
        crate::pty::read_master(number, &mut dst[..n])
    } else {
        crate::pty::read_slave(number, &mut dst[..n])
    };
    result.map_err(|error| (-error) as Errno)
}

fn x86_write_pty_buf(number: usize, master: bool, src: &[u8]) -> Result<usize, Errno> {
    let n = core::cmp::min(src.len(), 1024);
    if n == 0 {
        return Ok(0);
    }
    let result = if master {
        crate::pty::write_master(number, &src[..n])
    } else {
        crate::pty::write_slave(number, &src[..n])
    };
    result.map_err(|error| (-error) as Errno)
}

fn x86_read_input_buf(index: usize, dst: &mut [u8]) -> Result<usize, Errno> {
    if dst.len() < 24 {
        return Err(canq_common::syscall::EINVAL);
    }
    let Some((kind, code, value)) = crate::ps2::read_event(index) else {
        return Err(canq_common::syscall::EAGAIN);
    };
    let ticks = crate::apic::pit_ticks();
    dst[0..8].copy_from_slice(&((ticks / 100) as i64).to_ne_bytes());
    dst[8..16].copy_from_slice(&(((ticks % 100) * 10_000) as i64).to_ne_bytes());
    dst[16..18].copy_from_slice(&kind.to_ne_bytes());
    dst[18..20].copy_from_slice(&code.to_ne_bytes());
    dst[20..24].copy_from_slice(&value.to_ne_bytes());
    Ok(24)
}

impl FdOps for X86Fds {
    fn read(&self, fd: usize, dst: &mut [u8]) -> Result<usize, Errno> {
        let pid = self.pid;
        let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
            return Err(canq_common::syscall::EBADF);
        };
        if desc.console {
            return Ok(0);
        }
        if desc.kind == crate::proc::KIND_SOCKET {
            return x86_socket_read_buf(desc.index, dst, desc.flags);
        }
        if desc.kind == crate::proc::KIND_SIGNALFD {
            const SIGNALFD_SIGINFO_SIZE: usize = canq_common::signal::SIGNALFD_SIGINFO_SIZE;
            if dst.len() < SIGNALFD_SIGINFO_SIZE {
                return Err(canq_common::syscall::EINVAL);
            }
            loop {
                let epoch = crate::task::wait_epoch();
                let mut info = [0u8; SIGNALFD_SIGINFO_SIZE];
                let rc = crate::event::signalfd_read(
                    desc.index,
                    pid,
                    crate::task::current_tid(),
                    &mut info,
                );
                if rc == -crate::event::EAGAIN {
                    if desc.flags & O_NONBLOCK != 0 {
                        return Err(canq_common::syscall::EAGAIN);
                    }
                    if crate::proc::has_interrupt(
                        pid,
                        crate::task::current_tid(),
                        crate::task::current_blocked(),
                    ) {
                        return Err(canq_common::syscall::EINTR);
                    }
                    crate::task::block_current_wait(epoch, 0);
                    continue;
                }
                if rc < 0 {
                    return Err(errno_from_i64(rc));
                }
                dst[..SIGNALFD_SIGINFO_SIZE].copy_from_slice(&info);
                return Ok(rc as usize);
            }
        }
        if desc.kind == crate::proc::KIND_EVENTFD {
            if dst.len() < 8 {
                return Err(canq_common::syscall::EINVAL);
            }
            loop {
                let epoch = crate::task::wait_epoch();
                let value = crate::event::eventfd_read(desc.index);
                if value == -crate::event::EAGAIN {
                    if desc.flags & O_NONBLOCK != 0 {
                        return Err(canq_common::syscall::EAGAIN);
                    }
                    if crate::proc::has_interrupt(
                        pid,
                        crate::task::current_tid(),
                        crate::task::current_blocked(),
                    ) {
                        return Err(canq_common::syscall::EINTR);
                    }
                    crate::task::block_current_wait(epoch, 0);
                    continue;
                }
                if value < 0 {
                    return Err(errno_from_i64(value));
                }
                dst[..8].copy_from_slice(&(value as u64).to_ne_bytes());
                return Ok(8);
            }
        }
        if desc.kind == crate::proc::KIND_TIMERFD {
            if dst.len() < 8 {
                return Err(canq_common::syscall::EINVAL);
            }
            loop {
                let epoch = crate::task::wait_epoch();
                let value = crate::event::timerfd_read(desc.index);
                if value == -crate::event::EAGAIN {
                    if desc.flags & O_NONBLOCK != 0 {
                        return Err(canq_common::syscall::EAGAIN);
                    }
                    if crate::proc::has_interrupt(
                        pid,
                        crate::task::current_tid(),
                        crate::task::current_blocked(),
                    ) {
                        return Err(canq_common::syscall::EINTR);
                    }
                    crate::task::block_current_wait(epoch, 0);
                    continue;
                }
                if value < 0 {
                    return Err(errno_from_i64(value));
                }
                dst[..8].copy_from_slice(&(value as u64).to_ne_bytes());
                return Ok(8);
            }
        }
        if desc.kind != crate::proc::KIND_VFS {
            return Err(canq_common::syscall::EBADF);
        }
        if crate::vfs::is_null(desc.index) {
            return Ok(0);
        }
        if crate::vfs::is_zero(desc.index) {
            dst.fill(0);
            return Ok(dst.len());
        }
        if crate::vfs::is_fb(desc.index) {
            return Err(canq_common::syscall::EINVAL);
        }
        if let Some(index) = crate::vfs::input_index(desc.index) {
            return x86_read_input_buf(index, dst);
        }
        if let Some(number) = crate::vfs::pty_master(desc.index) {
            return x86_read_pty_buf(number, true, dst);
        }
        if let Some(number) = crate::vfs::pty_slave(desc.index) {
            use canq_common::signal::{bit, SIGTTIN};
            let fg = crate::pty::fg_pgrp(number) as u64;
            let pgid = crate::proc::pgid(pid);
            if fg != 0 && pgid != fg {
                let ignored = crate::proc::sigaction(pid, SIGTTIN as u64).handler == SIG_IGN
                    || crate::task::current_blocked() & bit(SIGTTIN) != 0;
                if !ignored {
                    crate::proc::signal_pgrp(pgid, SIGTTIN as u64);
                    return Err(canq_common::syscall::EINTR);
                }
            }
            return x86_read_pty_buf(number, false, dst);
        }
        let Some(data) = crate::vfs::data(desc.index) else {
            return Err(canq_common::syscall::EBADF);
        };
        if desc.offset as usize >= data.len() {
            return Ok(0);
        }
        let n = core::cmp::min(dst.len(), data.len() - desc.offset as usize);
        dst[..n].copy_from_slice(&data[desc.offset as usize..desc.offset as usize + n]);
        crate::proc::fd_set_offset(pid, fd as u64, desc.offset + n as u64);
        Ok(n)
    }

    fn read_at(
        &self,
        fd: usize,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        let pid = self.pid;
        let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
            return Err(canq_common::syscall::EBADF);
        };
        if desc.console || desc.kind != crate::proc::KIND_VFS {
            return Err(canq_common::syscall::ESPIPE);
        }
        if crate::vfs::input_index(desc.index).is_some()
            || crate::vfs::pty_master(desc.index).is_some()
            || crate::vfs::pty_slave(desc.index).is_some()
        {
            return Err(canq_common::syscall::ESPIPE);
        }
        if crate::vfs::is_null(desc.index) {
            return Ok(0);
        }
        if crate::vfs::is_zero(desc.index) {
            dst.fill(0);
            return Ok(dst.len());
        }
        let Some(data) = crate::vfs::data(desc.index) else {
            return Err(canq_common::syscall::EBADF);
        };
        if offset >= data.len() as u64 {
            return Ok(0);
        }
        let offset = offset as usize;
        let n = core::cmp::min(dst.len(), data.len() - offset);
        dst[..n].copy_from_slice(&data[offset..offset + n]);
        Ok(n)
    }

    fn write(&self, fd: usize, src: &[u8]) -> Result<usize, Errno> {
        let pid = self.pid;
        let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
            return Err(canq_common::syscall::EBADF);
        };
        if desc.console {
            crate::console::write_bytes(src);
            return Ok(src.len());
        }
        if desc.kind == crate::proc::KIND_SOCKET {
            return x86_socket_write_buf(desc.index, src, desc.flags);
        }
        if desc.kind == crate::proc::KIND_EVENTFD {
            if src.len() < 8 {
                return Err(canq_common::syscall::EINVAL);
            }
            let value = u64::from_ne_bytes(src[..8].try_into().unwrap());
            let rc = crate::event::eventfd_write(desc.index, value);
            if rc < 0 {
                return Err(errno_from_i64(rc));
            }
            return Ok(rc as usize);
        }
        if desc.kind == crate::proc::KIND_TIMERFD {
            return Err(canq_common::syscall::EINVAL);
        }
        if desc.kind != crate::proc::KIND_VFS {
            return Err(canq_common::syscall::EINVAL);
        }
        if crate::vfs::is_null(desc.index) || crate::vfs::is_zero(desc.index) {
            return Ok(src.len());
        }
        if crate::vfs::is_fb(desc.index) || crate::vfs::input_index(desc.index).is_some() {
            return Err(canq_common::syscall::EINVAL);
        }
        if let Some(number) = crate::vfs::pty_master(desc.index) {
            return x86_write_pty_buf(number, true, src);
        }
        if let Some(number) = crate::vfs::pty_slave(desc.index) {
            use canq_common::signal::{bit, SIGTTOU};
            if crate::pty::termios(number).lflag & crate::tty::TOSTOP != 0 {
                let fg = crate::pty::fg_pgrp(number) as u64;
                let pgid = crate::proc::pgid(pid);
                if fg != 0 && pgid != fg {
                    let ignored = crate::proc::sigaction(pid, SIGTTOU as u64).handler == SIG_IGN
                        || crate::task::current_blocked() & bit(SIGTTOU) != 0;
                    if !ignored {
                        crate::proc::signal_pgrp(pgid, SIGTTOU as u64);
                        return Err(canq_common::syscall::EINTR);
                    }
                }
            }
            return x86_write_pty_buf(number, false, src);
        }
        if !crate::vfs::is_writable(desc.index) {
            return Err(canq_common::syscall::EROFS);
        }
        let written = crate::vfs::write(desc.index, desc.offset, src);
        if written != 0 {
            crate::proc::fd_set_offset(pid, fd as u64, desc.offset + written as u64);
        }
        Ok(written)
    }

    fn write_at(
        &self,
        fd: usize,
        offset: u64,
        src: &[u8],
    ) -> Result<usize, Errno> {
        let pid = self.pid;
        let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
            return Err(canq_common::syscall::EBADF);
        };
        if desc.console || desc.kind != crate::proc::KIND_VFS {
            return Err(canq_common::syscall::ESPIPE);
        }
        if !crate::vfs::is_writable(desc.index) {
            return Err(canq_common::syscall::EROFS);
        }
        Ok(crate::vfs::write(desc.index, offset, src))
    }

    fn seek(&self, fd: usize, offset: i64, whence: u64) -> Result<u64, Errno> {
        let pid = self.pid;
        let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
            return Err(canq_common::syscall::EBADF);
        };
        if desc.console || desc.kind != crate::proc::KIND_VFS {
            return Err(canq_common::syscall::ESPIPE);
        }
        if crate::vfs::input_index(desc.index).is_some()
            || crate::vfs::pty_master(desc.index).is_some()
            || crate::vfs::pty_slave(desc.index).is_some()
        {
            return Err(canq_common::syscall::ESPIPE);
        }
        let Some(data) = crate::vfs::data(desc.index) else {
            return Err(canq_common::syscall::EBADF);
        };
        let next = canq_common::syscall::seek_offset(
            whence,
            desc.offset,
            data.len() as u64,
            offset,
        )?;
        crate::proc::fd_set_offset(pid, fd as u64, next);
        Ok(next)
    }

    fn stat(&self, fd: usize) -> Result<NodeStat, Errno> {
        let pid = self.pid;
        let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
            return Err(canq_common::syscall::EBADF);
        };
        if desc.console {
            return Err(canq_common::syscall::EBADF);
        }
        Ok(node_stat(desc.index))
    }

    fn read_dir(&self, fd: usize) -> Result<Option<DirRecord>, Errno> {
        let pid = self.pid;
        let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
            return Err(canq_common::syscall::EBADF);
        };
        if desc.console
            || desc.kind != crate::proc::KIND_VFS
            || !crate::vfs::is_dir(desc.index)
        {
            return Err(canq_common::syscall::ENOTDIR);
        }
        let cursor = desc.offset as usize;
        let Some(entry) = crate::vfs::child(desc.index, cursor) else {
            return Ok(None);
        };
        let mut name = [0u8; DIRENT_NAME_MAX];
        let name_len = core::cmp::min(entry.name.len(), DIRENT_NAME_MAX);
        name[..name_len].copy_from_slice(&entry.name[..name_len]);
        crate::proc::fd_set_offset(pid, fd as u64, cursor as u64 + 1);
        Ok(Some(DirRecord {
            ino: entry.ino,
            off: (cursor + 1) as i64,
            file_type: entry.kind,
            name,
            name_len,
        }))
    }

    fn rewind_dir(&self, fd: usize) -> Result<(), Errno> {
        let pid = self.pid;
        let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
            return Err(canq_common::syscall::EBADF);
        };
        crate::proc::fd_set_offset(pid, fd as u64, desc.offset.saturating_sub(1));
        Ok(())
    }

    fn is_nonblock(&self, fd: usize) -> bool {
        crate::proc::fd_get(self.pid, fd as u64)
            .is_some_and(|desc| desc.flags & O_NONBLOCK != 0)
    }

    fn short_read(&self, fd: usize) -> bool {
        let Some(desc) = crate::proc::fd_get(self.pid, fd as u64) else {
            return false;
        };
        if desc.console {
            return false;
        }
        if desc.kind != crate::proc::KIND_VFS {
            return true;
        }
        if crate::vfs::is_null(desc.index) || crate::vfs::is_zero(desc.index) {
            return false;
        }
        crate::vfs::input_index(desc.index).is_some()
            || crate::vfs::pty_master(desc.index).is_some()
            || crate::vfs::pty_slave(desc.index).is_some()
    }

    fn wait_io(&self, _fd: usize, _write: bool) -> Result<(), Errno> {
        Err(canq_common::syscall::EAGAIN)
    }
}

impl canq_common::syscall::FdControlOps for X86Fds {
    fn dup_from(&self, fd: usize, min_fd: usize) -> Result<usize, Errno> {
        if min_fd >= self.max_fds() {
            return Err(canq_common::syscall::EINVAL);
        }
        let pid = self.pid;
        crate::proc::fd_get(pid, fd as u64).ok_or(canq_common::syscall::EBADF)?;
        crate::proc::fd_dup_from(pid, fd as u64, min_fd as u64)
            .map(|fd| fd as usize)
            .ok_or(canq_common::syscall::EMFILE)
    }

    fn dup_at(&self, old: usize, new: usize) -> Result<usize, Errno> {
        let pid = self.pid;
        crate::proc::fd_get(pid, old as u64).ok_or(canq_common::syscall::EBADF)?;
        if new >= self.max_fds() {
            return Err(canq_common::syscall::EBADF);
        }
        if old == new {
            return Ok(new);
        }
        let _ = crate::proc::fd_release(pid, new as u64);
        if crate::proc::fd_dup2(pid, old as u64, new as u64) {
            Ok(new)
        } else {
            Err(canq_common::syscall::EBADF)
        }
    }

    fn cloexec(&self, fd: usize) -> Result<bool, Errno> {
        let desc = crate::proc::fd_get(self.pid, fd as u64)
            .ok_or(canq_common::syscall::EBADF)?;
        Ok(desc.flags & O_CLOEXEC != 0)
    }

    fn set_cloexec(&self, fd: usize, cloexec: bool) -> Result<(), Errno> {
        let pid = self.pid;
        let desc = crate::proc::fd_get(pid, fd as u64)
            .ok_or(canq_common::syscall::EBADF)?;
        let flags = if cloexec {
            desc.flags | O_CLOEXEC
        } else {
            desc.flags & !O_CLOEXEC
        };
        if crate::proc::fd_set_flags(pid, fd as u64, flags) {
            Ok(())
        } else {
            Err(canq_common::syscall::EBADF)
        }
    }

    fn nonblock(&self, fd: usize) -> Result<bool, Errno> {
        let desc = crate::proc::fd_get(self.pid, fd as u64)
            .ok_or(canq_common::syscall::EBADF)?;
        Ok(desc.flags & O_NONBLOCK != 0)
    }

    fn set_nonblock(&self, fd: usize, nonblock: bool) -> Result<(), Errno> {
        let pid = self.pid;
        let desc = crate::proc::fd_get(pid, fd as u64)
            .ok_or(canq_common::syscall::EBADF)?;
        let flags = if nonblock {
            desc.flags | O_NONBLOCK
        } else {
            desc.flags & !O_NONBLOCK
        };
        if crate::proc::fd_set_flags(pid, fd as u64, flags) {
            Ok(())
        } else {
            Err(canq_common::syscall::EBADF)
        }
    }

    fn close(&self, fd: usize) -> Result<(), Errno> {
        if crate::proc::fd_release(self.pid, fd as u64) {
            Ok(())
        } else {
            Err(canq_common::syscall::EBADF)
        }
    }

    fn max_fds(&self) -> usize {
        crate::proc::MAX_FDS
    }

    fn fcntl_extra(
        &self,
        _fd: usize,
        cmd: canq_common::syscall::FcntlCmd,
        _arg: u64,
    ) -> Result<i64, Errno> {
        use canq_common::syscall::FcntlCmd;
        match cmd {
            FcntlCmd::GetLk
            | FcntlCmd::SetLk
            | FcntlCmd::SetLkW
            | FcntlCmd::SetOwn
            | FcntlCmd::GetOwn
            | FcntlCmd::GetSig => Ok(0),
            _ => Err(canq_common::syscall::EINVAL),
        }
    }
}

/// `write(fd, buf, len)`: console descriptors go to the serial port.
unsafe fn sys_write(fd: u64, buf: u64, len: u64) -> i64 {
    let pid = crate::task::current_pid();
    if pid == 0 {
        return if fd == 1 || fd == 2 {
            write_console(buf, len)
        } else {
            -EBADF
        };
    }
    if len > 1024 * 1024 {
        if let Some(desc) = crate::proc::fd_get(pid, fd) {
            if desc.console {
                return -EINVAL;
            }
        }
    }
    let fds = X86Fds { pid };
    match canq_common::syscall::write_fd(&fds, fd as usize, buf as usize, len as usize) {
        Ok(n) => n as i64,
        Err(error) => -(error as i64),
    }
}

/// `read(fd, buf, len)` from the read-only initramfs.
unsafe fn sys_read(fd: u64, buf: u64, len: u64) -> i64 {
    let fds = X86Fds {
        pid: crate::task::current_pid(),
    };
    match canq_common::syscall::read_fd(&fds, fd as usize, buf as usize, len as usize) {
        Ok(n) => n as i64,
        Err(error) => -(error as i64),
    }
}

/// `open/openat(path, flags, mode)`.
unsafe fn sys_openat(_dirfd: i64, path_ptr: u64, flags: u64, _mode: u64) -> i64 {
    const O_NOFOLLOW: u64 = canq_common::syscall::O_NOFOLLOW as u64;
    let pid = crate::task::current_pid();
    if pid == 0 {
        return -EBADF;
    }
    if !canq_common::syscall::open_flags_valid(flags) {
        return -EINVAL;
    }
    let mut path = [0u8; 256];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let follow = flags & O_NOFOLLOW == 0;
    let mut canon = [0u8; 256];
    let mut canon_len = 0usize;
    let mut created = false;
    let index = match crate::vfs::resolve(&path[..len], follow, &mut canon) {
        Ok((index, resolved_len)) => {
            if !follow && crate::vfs::symlink_target(index).is_some() {
                return -ELOOP;
            }
            canon_len = resolved_len;
            index
        }
        Err(ResolveError::NotFound) if flags & O_CREAT != 0 => {
            created = true;
            match crate::vfs::create(&path[..len]) {
                Some(index) => index,
                None => {
                    crate::println!(
                        "canq-x86: open create failed {:?}",
                        core::str::from_utf8(&path[..len]).unwrap_or("?")
                    );
                    return -EACCES;
                }
            }
        }
        Err(error) => return resolve_errno(error),
    };
    let path = if created {
        &path[..len]
    } else {
        &canon[..canon_len]
    };
    let index = if path == b"/dev/ptmx" {
        match crate::pty::create_master() {
            Ok(number) => crate::vfs::pty_master_index(number),
            Err(error) => return error as i64,
        }
    } else {
        index
    };
    let index = if index == crate::vfs::TTY_INDEX {
        let number = crate::proc::ctty(pid);
        if number < 0 {
            return -ENXIO;
        }
        crate::vfs::pty_slave_index(number as usize)
    } else {
        index
    };
    if let Some(number) = crate::vfs::pty_slave(index) {
        if let Err(error) = crate::pty::open_slave(number) {
            return error as i64;
        }
        // A session leader that opens a pty slave without O_NOCTTY acquires
        // it as the controlling terminal.  xterm relies on this and then
        // verifies it by opening /dev/tty.
        const O_NOCTTY: u64 = canq_common::syscall::O_NOCTTY as u64;
        if flags & O_NOCTTY == 0 && crate::proc::ctty(pid) < 0 {
            crate::proc::set_ctty(pid, number as i16);
            crate::pty::set_fg_pgrp(number, crate::proc::pgid(pid).max(pid) as u32);
        }
    }
    let is_dir = crate::vfs::is_dir(index);
    let is_device = crate::vfs::is_device(index);
    let is_writable = crate::vfs::is_writable(index);
    if let Err(error) =
        canq_common::vfs::validate_open_node(flags as u32, is_dir, is_device || is_writable)
    {
        return -(error as i64);
    }
    if !is_dir && !is_device && is_writable && flags & O_TRUNC != 0 {
        crate::vfs::truncate(index);
    }
    match crate::proc::fd_alloc(pid, index) {
        Some(fd) => {
            crate::proc::fd_set_flags(pid, fd, flags & (O_NONBLOCK | O_CLOEXEC));
            fd as i64
        }
        None => -EAGAIN,
    }
}

fn sys_close(fd: u64) -> i64 {
    let fds = X86Fds {
        pid: crate::task::current_pid(),
    };
    match canq_common::syscall::close_fd(&fds, fd as usize) {
        Ok(()) => 0,
        Err(error) => -(error as i64),
    }
}

unsafe fn sys_lseek(fd: u64, offset: i64, whence: u64) -> i64 {
    let fds = X86Fds {
        pid: crate::task::current_pid(),
    };
    match canq_common::syscall::lseek_fd(&fds, fd as usize, offset, whence) {
        Ok(pos) => pos as i64,
        Err(error) => -(error as i64),
    }
}

/// `pread64(fd, buf, len, offset)` reads without moving the file offset.
unsafe fn sys_pread64(fd: u64, buf: u64, len: u64, offset: i64) -> i64 {
    if offset < 0 {
        return -EINVAL;
    }
    let fds = X86Fds {
        pid: crate::task::current_pid(),
    };
    match canq_common::syscall::pread_fd(
        &fds,
        fd as usize,
        buf as usize,
        len as usize,
        offset as u64,
    ) {
        Ok(n) => n as i64,
        Err(error) => -(error as i64),
    }
}

/// `pwrite64(fd, buf, len, offset)` without moving the file offset.
unsafe fn sys_pwrite64(fd: u64, buf: u64, len: u64, offset: i64) -> i64 {
    if offset < 0 {
        return -EINVAL;
    }
    let fds = X86Fds {
        pid: crate::task::current_pid(),
    };
    match canq_common::syscall::pwrite_fd(
        &fds,
        fd as usize,
        buf as usize,
        len as usize,
        offset as u64,
    ) {
        Ok(n) => n as i64,
        Err(error) => -(error as i64),
    }
}

/// `sigaltstack(ss, old_ss)`.  Alternate signal stacks are not delivered
/// yet; report the disabled state instead of failing the musl probe.
unsafe fn sys_sigaltstack(_ss: u64, old_ss: u64) -> i64 {
    if old_ss != 0 {
        let mut stack = [0u8; 24];
        // stack_t.ss_flags = SS_DISABLE on the x86_64 layout.
        stack[8..12].copy_from_slice(&2u32.to_ne_bytes());
        if !crate::mm::write_user_bytes(old_ss, &stack) {
            return -EFAULT;
        }
    }
    0
}

/// `ftruncate(fd, len)` resizes a writable VFS file.
unsafe fn sys_ftruncate(fd: u64, len: i64) -> i64 {
    if len < 0 {
        return -EINVAL;
    }
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.console || desc.kind != crate::proc::KIND_VFS {
        return -EINVAL;
    }
    if !crate::vfs::is_writable(desc.index) {
        return -EINVAL;
    }
    if crate::vfs::set_len(desc.index, len as u64) {
        0
    } else {
        -ENOSPC
    }
}

fn put_u32(buf: &mut [u8; 144], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(buf: &mut [u8; 144], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn node_stat(index: u16) -> NodeStat {
    let (mode, size) = if crate::vfs::is_dir(index) {
        (0o040755u32, 0u64)
    } else if crate::vfs::input_index(index).is_some() {
        (0o020600u32, 0u64)
    } else if crate::vfs::pty_master(index).is_some()
        || crate::vfs::pty_slave(index).is_some()
        || index == crate::vfs::TTY_INDEX
    {
        (0o020620u32, 0u64)
    } else if crate::vfs::is_fb(index) || crate::vfs::is_null(index) || crate::vfs::is_zero(index) {
        (0o020666u32, 0u64)
    } else {
        let mode = if crate::vfs::is_executable(index) {
            0o100755u32
        } else {
            0o100644u32
        };
        (
            mode,
            crate::vfs::data(index).map_or(0, |data| data.len() as u64),
        )
    };
    let rdev = if crate::vfs::is_fb(index) {
        29u64 << 8
    } else if crate::vfs::is_null(index) {
        (1u64 << 8) | 3
    } else if crate::vfs::is_zero(index) {
        (1u64 << 8) | 5
    } else if let Some(input) = crate::vfs::input_index(index) {
        (13u64 << 8) | (64 + input as u64)
    } else if index == crate::vfs::TTY_INDEX {
        (5u64 << 8) | 0
    } else if crate::vfs::pty_master(index).is_some() {
        (5u64 << 8) | 2
    } else if let Some(number) = crate::vfs::pty_slave(index) {
        (136u64 << 8) | number as u64
    } else {
        0
    };
    let mut stat = NodeStat::new(mode, size, index as u64 + 1, 0);
    stat.rdev = rdev;
    stat
}

struct X86StatLayout;

impl StatLayout for X86StatLayout {
    const SIZE: usize = 144;

    fn encode(stat: &NodeStat, out: &mut [u8; STAT_BUFFER_SIZE]) {
        put_u64(out, 0, stat.dev);
        put_u64(out, 8, stat.ino);
        put_u64(out, 16, stat.nlink as u64);
        put_u32(out, 24, stat.mode);
        put_u32(out, 28, 0); // st_uid
        put_u32(out, 32, 0); // st_gid
        put_u64(out, 40, stat.rdev);
        put_u64(out, 48, stat.size);
        put_u64(out, 56, 4096); // st_blksize
        put_u64(out, 64, stat.blocks());
    }
}

fn fill_stat(index: u16) -> [u8; 144] {
    let stat = node_stat(index);
    let mut out = [0u8; STAT_BUFFER_SIZE];
    X86StatLayout::encode(&stat, &mut out);
    out
}

unsafe fn sys_fstat(fd: u64, stat_ptr: u64) -> i64 {
    let fds = X86Fds {
        pid: crate::task::current_pid(),
    };
    match canq_common::syscall::fstat_fd::<_, X86StatLayout>(&fds, fd as usize, stat_ptr as usize)
    {
        Ok(()) => 0,
        Err(error) => -(error as i64),
    }
}

unsafe fn sys_fstatat(_dirfd: i64, path_ptr: u64, stat_ptr: u64, flags: u64) -> i64 {
    const AT_SYMLINK_NOFOLLOW: u64 = canq_common::syscall::AT_SYMLINK_NOFOLLOW as u64;
    const AT_EMPTY_PATH: u64 = canq_common::syscall::AT_EMPTY_PATH as u64;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return -EINVAL;
    }
    let mut path = [0u8; 256];
    let mut canon = [0u8; 256];
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let (index, _) = match resolve_node(path_ptr, follow, &mut path, &mut canon) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let stat = node_stat(index);
    let fds = X86Fds {
        pid: crate::task::current_pid(),
    };
    match canq_common::syscall::write_stat::<_, X86StatLayout>(&fds, stat_ptr as usize, &stat) {
        Ok(()) => 0,
        Err(error) => -(error as i64),
    }
}

unsafe fn read_pty(number: usize, master: bool, buf: u64, len: u64) -> i64 {
    let mut chunk = [0u8; 1024];
    let n = core::cmp::min(len, chunk.len() as u64) as usize;
    if n == 0 {
        return 0;
    }
    let result = if master {
        crate::pty::read_master(number, &mut chunk[..n])
    } else {
        crate::pty::read_slave(number, &mut chunk[..n])
    };
    match result {
        Ok(0) => 0,
        Ok(n) => {
            if crate::mm::write_user_bytes(buf, &chunk[..n]) {
                n as i64
            } else {
                -EFAULT
            }
        }
        Err(error) => error as i64,
    }
}

unsafe fn write_pty(number: usize, master: bool, buf: u64, len: u64) -> i64 {
    let mut chunk = [0u8; 1024];
    let n = core::cmp::min(len, chunk.len() as u64) as usize;
    if n == 0 {
        return 0;
    }
    if !crate::mm::read_user_bytes(buf, &mut chunk[..n]) {
        return -EFAULT;
    }
    let result = if master {
        crate::pty::write_master(number, &chunk[..n])
    } else {
        crate::pty::write_slave(number, &chunk[..n])
    };
    match result {
        Ok(n) => n as i64,
        Err(error) => error as i64,
    }
}

fn termios_bytes(term: &crate::tty::Termios) -> [u8; 36] {
    let mut out = [0u8; 36];
    out[0..4].copy_from_slice(&term.iflag.to_ne_bytes());
    out[4..8].copy_from_slice(&term.oflag.to_ne_bytes());
    out[8..12].copy_from_slice(&term.cflag.to_ne_bytes());
    out[12..16].copy_from_slice(&term.lflag.to_ne_bytes());
    out[16] = term.c_line;
    out[17..17 + crate::tty::NCCS].copy_from_slice(&term.c_cc);
    out
}

fn termios_from_bytes(raw: &[u8; 36]) -> crate::tty::Termios {
    let mut term = crate::tty::DEFAULT;
    term.iflag = u32::from_ne_bytes(raw[0..4].try_into().unwrap());
    term.oflag = u32::from_ne_bytes(raw[4..8].try_into().unwrap());
    term.cflag = u32::from_ne_bytes(raw[8..12].try_into().unwrap());
    term.lflag = u32::from_ne_bytes(raw[12..16].try_into().unwrap());
    term.c_line = raw[16];
    term.c_cc.copy_from_slice(&raw[17..17 + crate::tty::NCCS]);
    term
}

unsafe fn pty_ioctl(number: usize, master: bool, request: u64, arg: u64) -> i64 {
    const TCGETS: u64 = 0x5401;
    const TCSETS: u64 = 0x5402;
    const TCSETSW: u64 = 0x5403;
    const TCSETSF: u64 = 0x5404;
    const TCFLSH: u64 = 0x540b;
    const TIOCSCTTY: u64 = 0x540e;
    const TIOCGPGRP: u64 = 0x540f;
    const TIOCSPGRP: u64 = 0x5410;
    const TIOCGWINSZ: u64 = 0x5413;
    const TIOCSWINSZ: u64 = 0x5414;
    const TIOCNOTTY: u64 = 0x5422;
    const TIOCGPTN: u64 = 0x8004_5430;
    const TIOCSPTLCK: u64 = 0x4004_5431;
    const TIOCPKT: u64 = 0x5420;

    match request {
        TCGETS => {
            if arg == 0 {
                return -EFAULT;
            }
            let raw = termios_bytes(&crate::pty::termios(number));
            if crate::mm::write_user_bytes(arg, &raw) {
                0
            } else {
                -EFAULT
            }
        }
        TCSETS | TCSETSW | TCSETSF => {
            if arg == 0 {
                return -EFAULT;
            }
            let mut raw = [0u8; 36];
            if !crate::mm::read_user_bytes(arg, &mut raw) {
                return -EFAULT;
            }
            crate::pty::set_termios(number, termios_from_bytes(&raw));
            0
        }
        TIOCGPGRP => {
            if arg == 0 {
                return -EFAULT;
            }
            let pgid = crate::pty::fg_pgrp(number);
            if crate::mm::write_user_bytes(arg, &pgid.to_ne_bytes()) {
                0
            } else {
                -EFAULT
            }
        }
        TIOCSPGRP => {
            if arg == 0 {
                return -EFAULT;
            }
            let mut raw = [0u8; 4];
            if !crate::mm::read_user_bytes(arg, &mut raw) {
                return -EFAULT;
            }
            crate::pty::set_fg_pgrp(number, u32::from_ne_bytes(raw));
            0
        }
        TIOCGWINSZ => {
            if arg == 0 {
                return -EFAULT;
            }
            let (rows, cols, xpix, ypix) = crate::pty::winsize(number);
            let mut raw = [0u8; 8];
            raw[0..2].copy_from_slice(&rows.to_ne_bytes());
            raw[2..4].copy_from_slice(&cols.to_ne_bytes());
            raw[4..6].copy_from_slice(&xpix.to_ne_bytes());
            raw[6..8].copy_from_slice(&ypix.to_ne_bytes());
            if crate::mm::write_user_bytes(arg, &raw) {
                0
            } else {
                -EFAULT
            }
        }
        TIOCSWINSZ => {
            if arg == 0 {
                return -EFAULT;
            }
            let mut raw = [0u8; 8];
            if !crate::mm::read_user_bytes(arg, &mut raw) {
                return -EFAULT;
            }
            crate::pty::set_winsize(
                number,
                u16::from_ne_bytes(raw[0..2].try_into().unwrap()),
                u16::from_ne_bytes(raw[2..4].try_into().unwrap()),
                u16::from_ne_bytes(raw[4..6].try_into().unwrap()),
                u16::from_ne_bytes(raw[6..8].try_into().unwrap()),
            );
            0
        }
        TIOCGPTN => {
            if arg == 0 {
                return -EFAULT;
            }
            if crate::mm::write_user_bytes(arg, &(number as u32).to_ne_bytes()) {
                0
            } else {
                -EFAULT
            }
        }
        TIOCSCTTY => {
            let pid = crate::task::current_pid();
            crate::pty::set_fg_pgrp(number, crate::proc::pgid(pid).max(pid) as u32);
            crate::proc::set_ctty(pid, if master { -1 } else { number as i16 });
            0
        }
        TIOCPKT if master => {
            if arg == 0 {
                return -EFAULT;
            }
            let mut raw = [0u8; 4];
            if !crate::mm::read_user_bytes(arg, &mut raw) {
                return -EFAULT;
            }
            match crate::pty::set_packet(number, u32::from_ne_bytes(raw) != 0) {
                Ok(()) => 0,
                Err(error) => error as i64,
            }
        }
        TIOCSPTLCK | TIOCNOTTY | TCFLSH => 0,
        _ => -ENOTTY,
    }
}

unsafe fn read_input(index: usize, buf: u64, len: u64) -> i64 {
    if len < 24 {
        return -EINVAL;
    }
    let Some((kind, code, value)) = crate::ps2::read_event(index) else {
        return -EAGAIN;
    };
    // evdev timestamps are only used for pointer velocity; PIT ticks give
    // enough resolution for the desktop.
    let ticks = crate::apic::pit_ticks();
    let mut raw = [0u8; 24];
    raw[0..8].copy_from_slice(&((ticks / 100) as i64).to_ne_bytes());
    raw[8..16].copy_from_slice(&(((ticks % 100) * 10_000) as i64).to_ne_bytes());
    raw[16..18].copy_from_slice(&kind.to_ne_bytes());
    raw[18..20].copy_from_slice(&code.to_ne_bytes());
    raw[20..24].copy_from_slice(&value.to_ne_bytes());
    if crate::mm::write_user_bytes(buf, &raw) {
        24
    } else {
        -EFAULT
    }
}

unsafe fn input_ioctl(index: usize, request: u64, arg: u64) -> i64 {
    const EVIOCGVERSION: u64 = 1;
    const EVIOCGID: u64 = 2;
    let size = ((request >> 16) & 0x3fff) as usize;
    let nr = (request & 0xff) as u64;
    if arg == 0 && size != 0 {
        return -EFAULT;
    }
    match nr {
        EVIOCGVERSION => {
            if crate::mm::write_user_bytes(arg, &0x0001_0001u32.to_ne_bytes()) {
                0
            } else {
                -EFAULT
            }
        }
        EVIOCGID => {
            let mut id = [0u8; 8];
            id[0..2].copy_from_slice(&6u16.to_ne_bytes());
            id[2..4].copy_from_slice(&0x0627u16.to_ne_bytes());
            id[4..6].copy_from_slice(&1u16.to_ne_bytes());
            id[6..8].copy_from_slice(&1u16.to_ne_bytes());
            if crate::mm::write_user_bytes(arg, &id) {
                0
            } else {
                -EFAULT
            }
        }
        0x06 => {
            let name = crate::ps2::name(index);
            let n = core::cmp::min(size, name.len());
            if crate::mm::write_user_bytes(arg, &name[..n]) {
                0
            } else {
                -EFAULT
            }
        }
        0x07 | 0x08 => 0,
        0x09 => {
            let bitmap = [0u8; 256];
            let n = core::cmp::min(size, bitmap.len());
            if crate::mm::write_user_bytes(arg, &bitmap[..n]) {
                0
            } else {
                -EFAULT
            }
        }
        0x18 | 0x19 | 0x1a | 0x1b => {
            let bitmap = [0u8; 256];
            let n = core::cmp::min(size, bitmap.len());
            if crate::mm::write_user_bytes(arg, &bitmap[..n]) {
                0
            } else {
                -EFAULT
            }
        }
        0x20..=0x3f => {
            let ev = nr - 0x20;
            let mut bitmap = [0u8; 256];
            let n = core::cmp::min(size, bitmap.len());
            if ev == 0 {
                bitmap[0] = (1 << crate::ps2::EV_SYN) | (1 << crate::ps2::EV_KEY);
                if index == 1 {
                    bitmap[0] |= 1 << crate::ps2::EV_ABS;
                }
            } else if ev as u16 == crate::ps2::EV_ABS {
                if index == 1 {
                    bitmap[0] = (1 << crate::ps2::ABS_X) | (1 << crate::ps2::ABS_Y);
                }
            } else if ev as u16 == crate::ps2::EV_KEY {
                if index == 0 {
                    let mut bit = 1usize;
                    while bit <= 0x9f {
                        bitmap[bit / 8] |= 1 << (bit % 8);
                        bit += 1;
                    }
                } else {
                    bitmap[crate::ps2::BTN_LEFT as usize / 8] |= 1 << (crate::ps2::BTN_LEFT % 8);
                    bitmap[crate::ps2::BTN_RIGHT as usize / 8] |= 1 << (crate::ps2::BTN_RIGHT % 8);
                    bitmap[crate::ps2::BTN_MIDDLE as usize / 8] |=
                        1 << (crate::ps2::BTN_MIDDLE % 8);
                }
            }
            if crate::mm::write_user_bytes(arg, &bitmap[..n]) {
                0
            } else {
                -EFAULT
            }
        }
        0x40..=0x7f => {
            let mut info = [0u8; 24];
            let axis = nr - 0x40;
            let max: i32 = if axis <= 1 { 32767 } else { 0 };
            info[8..12].copy_from_slice(&max.to_ne_bytes());
            let n = core::cmp::min(size, info.len());
            if crate::mm::write_user_bytes(arg, &info[..n]) {
                0
            } else {
                -EFAULT
            }
        }
        0x90 | 0xa0 => 0,
        _ => -ENOTTY,
    }
}

unsafe fn sys_ioctl(fd: u64, request: u64, arg: u64) -> i64 {
    // Some callers pass ioctl numbers through a signed int, which
    // sign-extends to 64 bits.  Linux compares the low 32 bits.
    let request = request & 0xffff_ffff;
    const FBIOGET_VSCREENINFO: u64 = 0x4600;
    const FBIOPUT_VSCREENINFO: u64 = 0x4601;
    const FBIOGET_FSCREENINFO: u64 = 0x4602;

    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if request == 0x5421 {
        // FIONBIO: toggle O_NONBLOCK on any descriptor type.
        let fds = X86Fds { pid };
        return match canq_common::syscall::fionbio_fd(&fds, fd as usize, arg as usize) {
            Ok(()) => 0,
            Err(error) => -(error as i64),
        };
    }
    if let Some(number) = crate::vfs::pty_master(desc.index) {
        return pty_ioctl(number, true, request, arg);
    }
    if let Some(number) = crate::vfs::pty_slave(desc.index) {
        return pty_ioctl(number, false, request, arg);
    }
    if request == 0x5413 {
        // TIOCGWINSZ: report a conventional terminal size.
        let mut winsize = [0u8; 8];
        winsize[0..2].copy_from_slice(&24u16.to_ne_bytes());
        winsize[2..4].copy_from_slice(&80u16.to_ne_bytes());
        if arg != 0 && !crate::mm::write_user_bytes(arg, &winsize) {
            return -EFAULT;
        }
        return 0;
    }
    if let Some(index) = crate::vfs::input_index(desc.index) {
        return input_ioctl(index, request, arg);
    }
    if !crate::vfs::is_fb(desc.index) {
        return -ENOTTY;
    }
    if arg == 0 {
        return -EFAULT;
    }

    match request {
        FBIOGET_VSCREENINFO => {
            let mut info = [0u8; 160];
            let (width, height) = (crate::fb::width() as u32, crate::fb::height() as u32);
            let (rsh, gsh, bsh) = crate::fb::rgb_shifts();
            let fields = [
                width, height, width, height, 0, 0, 32, 0, rsh as u32, 8, 0, gsh as u32, 8, 0,
                bsh as u32, 8, 0, 0, 0, 0, 0,
            ];
            for (index, value) in fields.iter().enumerate() {
                info[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
            }
            // height/width in millimetres at offsets 80 and 84.
            info[80..84].copy_from_slice(&(height).to_le_bytes());
            info[84..88].copy_from_slice(&(width).to_le_bytes());
            if crate::mm::write_user_bytes(arg, &info) {
                0
            } else {
                -EFAULT
            }
        }
        FBIOGET_FSCREENINFO => {
            let mut info = [0u8; 80];
            info[0..6].copy_from_slice(b"canqfb");
            info[16..24].copy_from_slice(&crate::fb::phys().to_le_bytes());
            info[24..28].copy_from_slice(&(crate::fb::byte_len() as u32).to_le_bytes());
            info[28..32].copy_from_slice(&0u32.to_le_bytes()); // packed pixels
            info[36..40].copy_from_slice(&2u32.to_le_bytes()); // truecolor
            info[48..52].copy_from_slice(&(crate::fb::pitch() as u32).to_le_bytes());
            if crate::mm::write_user_bytes(arg, &info) {
                0
            } else {
                -EFAULT
            }
        }
        FBIOPUT_VSCREENINFO => 0,
        0x4604 => 0, // FBIOGETCMAP (truecolor)
        0x4605 => 0, // FBIOPUTCMAP
        0x4606 => 0, // FBIOPAN_DISPLAY
        0x4611 => 0, // FBIOBLANK
        _ => -ENOTTY,
    }
}

unsafe fn sys_mkdir(path_ptr: u64) -> i64 {
    let mut path = [0u8; 256];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    if crate::vfs::lookup(&path[..len]).is_some() {
        return -EEXIST;
    }
    match crate::vfs::create_dir(&path[..len]) {
        Some(_) => 0,
        None => {
            crate::println!(
                "canq-x86: mkdir failed {:?}",
                core::str::from_utf8(&path[..len]).unwrap_or("?")
            );
            -ENOSPC
        }
    }
}

unsafe fn sys_rename(old_ptr: u64, new_ptr: u64) -> i64 {
    let mut old_path = [0u8; 256];
    let old_len = match resolve_path(old_ptr, &mut old_path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let mut new_path = [0u8; 256];
    let new_len = match resolve_path(new_ptr, &mut new_path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let Some(old_index) = crate::vfs::lookup(&old_path[..old_len]) else {
        return -ENOENT;
    };
    if crate::vfs::is_dir(old_index) {
        return -EISDIR;
    }
    if crate::vfs::rename_path(&old_path[..old_len], &new_path[..new_len]) {
        0
    } else {
        -EACCES
    }
}

unsafe fn sys_symlink(target_ptr: u64, link_ptr: u64) -> i64 {
    let (target, target_len) = match read_path(target_ptr) {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    let mut link = [0u8; 256];
    let link_len = match resolve_path(link_ptr, &mut link) {
        Ok(len) => len,
        Err(error) => return error,
    };
    if crate::vfs::lookup(&link[..link_len]).is_some() {
        return -EEXIST;
    }
    match crate::vfs::create_symlink(&link[..link_len], &target[..target_len]) {
        Some(_) => 0,
        None => -ENOSPC,
    }
}

unsafe fn sys_link(old_ptr: u64, new_ptr: u64) -> i64 {
    let mut old_path = [0u8; 256];
    let old_len = match resolve_path(old_ptr, &mut old_path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let mut new_path = [0u8; 256];
    let new_len = match resolve_path(new_ptr, &mut new_path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let Some(old_index) = crate::vfs::lookup(&old_path[..old_len]) else {
        return -ENOENT;
    };
    if crate::vfs::is_dir(old_index) {
        return -EPERM;
    }
    let Some(data) = crate::vfs::data(old_index) else {
        return -EPERM;
    };
    if data.len() > 128 * 1024 {
        return -ENOMEM;
    }
    let Some(new_index) = crate::vfs::create(&new_path[..new_len]) else {
        return -EEXIST;
    };
    let written = crate::vfs::write(new_index, 0, data);
    if written != data.len() {
        return -ENOSPC;
    }
    0
}

unsafe fn sys_unlink(path_ptr: u64, require_dir: bool) -> i64 {
    let mut path = [0u8; 256];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let Some(index) = crate::vfs::lookup(&path[..len]) else {
        return -ENOENT;
    };
    if require_dir && !crate::vfs::is_dir(index) {
        return -ENOTDIR;
    }
    if !require_dir && crate::vfs::is_dir(index) {
        return -EISDIR;
    }
    if crate::vfs::unlink(&path[..len]) {
        0
    } else {
        -EACCES
    }
}

unsafe fn sys_arch_prctl(code: u64, addr: u64) -> i64 {
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;
    const FS_BASE: u32 = 0xc000_0100;
    match code {
        ARCH_SET_FS => {
            cpu::wrmsr(FS_BASE, addr);
            crate::task::set_current_fs_base(addr);
            0
        }
        ARCH_GET_FS => {
            let value = cpu::rdmsr(FS_BASE);
            if crate::mm::write_user_bytes(addr, &value.to_ne_bytes()) {
                0
            } else {
                -EFAULT
            }
        }
        _ => -EINVAL,
    }
}

unsafe fn sys_uname(ptr: u64) -> i64 {
    if ptr == 0 {
        return -EFAULT;
    }
    let mut uts = [0u8; 65 * 6];
    let fields: [&[u8]; 6] = [b"Linux", b"canq", b"6.0.0-canq", b"#1", b"x86_64", b""];
    for (index, field) in fields.iter().enumerate() {
        let copy = core::cmp::min(field.len(), 64);
        uts[index * 65..index * 65 + copy].copy_from_slice(&field[..copy]);
    }
    if !crate::mm::write_user_bytes(ptr, &uts) {
        return -EFAULT;
    }
    0
}

fn sys_fcntl(fd: u64, cmd: u64, arg: u64) -> i64 {
    let pid = crate::task::current_pid();
    if crate::proc::fd_get(pid, fd).is_none() {
        return -EBADF;
    }
    let fds = X86Fds { pid };
    match canq_common::syscall::fcntl_fd(&fds, fd as usize, cmd, arg) {
        Ok(value) => value,
        Err(error) => -(error as i64),
    }
}

unsafe fn sys_readlink(path_ptr: u64, buf: u64, size: u64) -> i64 {
    let mut path = [0u8; 256];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let path = &path[..len];
    let target: &[u8] = if path == b"/sys/class/graphics/fb0/device/subsystem" {
        b"platform"
    } else if let Some(rest) = path.strip_prefix(b"/proc/self/fd/") {
        let mut fd = 0u64;
        if rest.is_empty() {
            return -ENOENT;
        }
        for &byte in rest {
            if !byte.is_ascii_digit() {
                return -ENOENT;
            }
            fd = fd.saturating_mul(10).saturating_add((byte - b'0') as u64);
        }
        let pid = crate::task::current_pid();
        let Some(desc) = crate::proc::fd_get(pid, fd) else {
            return -ENOENT;
        };
        if desc.console {
            b"/dev/console"
        } else if desc.kind == crate::proc::KIND_SOCKET {
            b"socket:[0]"
        } else if desc.kind == crate::proc::KIND_EPOLL {
            b"anon_inode:[eventpoll]"
        } else {
            crate::vfs::path_of(desc.index)
        }
    } else if path == b"/proc/self/exe" {
        b"/init"
    } else if let Some(index) = crate::vfs::lookup(path) {
        match crate::vfs::symlink_target(index) {
            Some(target) => target,
            None => return -EINVAL,
        }
    } else {
        return -EINVAL;
    };
    let n = core::cmp::min(target.len(), size as usize);
    if !crate::mm::write_user_bytes(buf, &target[..n]) {
        return -EFAULT;
    }
    n as i64
}

unsafe fn sys_getcwd(ptr: u64, size: u64) -> i64 {
    if ptr == 0 || size < 2 {
        return -EINVAL;
    }
    let pid = crate::task::current_pid();
    let mut cwd = [0u8; 256];
    let len = crate::proc::getcwd(pid, &mut cwd);
    if len + 1 > size as usize {
        return -ERANGE;
    }
    let mut out = [0u8; 257];
    out[..len].copy_from_slice(&cwd[..len]);
    if !crate::mm::write_user_bytes(ptr, &out[..len + 1]) {
        return -EFAULT;
    }
    (len + 1) as i64
}

unsafe fn sys_chdir(path_ptr: u64) -> i64 {
    let mut path = [0u8; 256];
    let mut canon = [0u8; 256];
    let (index, canon_len) = match resolve_node(path_ptr, true, &mut path, &mut canon) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if !crate::vfs::is_dir(index) {
        return -ENOTDIR;
    }
    if crate::proc::setcwd(crate::task::current_pid(), &canon[..canon_len]) {
        0
    } else {
        -ENAMETOOLONG
    }
}

unsafe fn sys_fchdir(fd: u64) -> i64 {
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.console || desc.kind != crate::proc::KIND_VFS || !crate::vfs::is_dir(desc.index) {
        return -ENOTDIR;
    }
    let path = crate::vfs::path_of(desc.index);
    if path.is_empty() {
        return -ENOENT;
    }
    if crate::proc::setcwd(pid, path) {
        0
    } else {
        -ENAMETOOLONG
    }
}

unsafe fn sys_access(path_ptr: u64) -> i64 {
    let mut path = [0u8; 256];
    let mut canon = [0u8; 256];
    match resolve_node(path_ptr, true, &mut path, &mut canon) {
        Ok(_) => 0,
        Err(error) => error,
    }
}

unsafe fn sys_ppoll(fds: u64, nfds: u64, timeout: u64) -> i64 {
    if nfds > 64 {
        return -EINVAL;
    }
    let mut ms = -1i32;
    if timeout != 0 {
        let mut raw = [0u8; 16];
        if !crate::mm::read_user_bytes(timeout, &mut raw) {
            return -EFAULT;
        }
        let sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
        let nsec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
        let total = sec.saturating_mul(1000) + (nsec + 999_999) / 1_000_000;
        ms = if total > i32::MAX as i64 {
            i32::MAX
        } else {
            total as i32
        };
    }
    sys_poll(fds, nfds as u32, ms)
}

unsafe fn sys_prctl(option: u64, arg2: u64, _arg3: u64, _arg4: u64) -> i64 {
    match option {
        2 => {
            if arg2 != 0 {
                if !crate::mm::write_user_bytes(arg2, &0u32.to_ne_bytes()) {
                    return -EFAULT;
                }
            }
            0
        }
        3 | 4 => 0,
        15 => {
            if arg2 != 0 {
                let mut name = [0u8; 16];
                if crate::mm::read_user_bytes(arg2, &mut name) {
                    // Keep the name in the task's syscall scratch area only;
                    // PR_GET_NAME returns the default below.
                }
            }
            0
        }
        16 => {
            if arg2 != 0 && !crate::mm::write_user_bytes(arg2, b"canq\0\0\0\0\0\0\0\0\0\0\0\0") {
                return -EFAULT;
            }
            0
        }
        _ => 0,
    }
}

unsafe fn sys_statx(_dirfd: i64, path_ptr: u64, flags: u64, _mask: u64, buf: u64) -> i64 {
    const AT_SYMLINK_NOFOLLOW: u64 = canq_common::syscall::AT_SYMLINK_NOFOLLOW as u64;
    let mut path = [0u8; 256];
    let mut canon = [0u8; 256];
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let (index, _) = match resolve_node(path_ptr, follow, &mut path, &mut canon) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let stat = fill_stat(index);
    let get64 =
        |offset: usize| -> u64 { u64::from_ne_bytes(stat[offset..offset + 8].try_into().unwrap()) };
    let get32 =
        |offset: usize| -> u32 { u32::from_ne_bytes(stat[offset..offset + 4].try_into().unwrap()) };
    let mut out = [0u8; 256];
    out[0..4].copy_from_slice(&0x7ffu32.to_ne_bytes());
    out[4..8].copy_from_slice(&4096u32.to_ne_bytes());
    out[16..20].copy_from_slice(&1u32.to_ne_bytes());
    out[20..24].copy_from_slice(&0u32.to_ne_bytes());
    out[24..28].copy_from_slice(&0u32.to_ne_bytes());
    out[28..30].copy_from_slice(&(get32(24) as u16).to_ne_bytes());
    out[32..40].copy_from_slice(&get64(8).to_ne_bytes());
    out[40..48].copy_from_slice(&get64(48).to_ne_bytes());
    out[48..56].copy_from_slice(&get64(64).to_ne_bytes());
    let rdev = get64(40);
    out[128..132].copy_from_slice(&(((rdev >> 8) & 0xfff) as u32).to_ne_bytes());
    out[132..136]
        .copy_from_slice(&(((rdev & 0xff) | ((rdev >> 12) & 0xfff00)) as u32).to_ne_bytes());
    if !crate::mm::write_user_bytes(buf, &out) {
        return -EFAULT;
    }
    0
}

unsafe fn sys_getrlimit(resource: u64, ptr: u64) -> i64 {
    if ptr == 0 {
        return -EFAULT;
    }
    let value = match resource {
        7 => 1024u64,         // RLIMIT_NOFILE: fdwalk must stay bounded
        3 => 8 * 1024 * 1024, // RLIMIT_STACK
        9 => 1 << 30,         // RLIMIT_AS
        _ => 8 * 1024 * 1024,
    };
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&value.to_ne_bytes());
    raw[8..16].copy_from_slice(&value.to_ne_bytes());
    if !crate::mm::write_user_bytes(ptr, &raw) {
        return -EFAULT;
    }
    0
}

unsafe fn sys_prlimit64(_pid: u64, _resource: u64, _new: u64, old: u64) -> i64 {
    if old != 0 {
        return sys_getrlimit(0, old);
    }
    0
}

unsafe fn sys_clock_getres(ptr: u64) -> i64 {
    if ptr == 0 {
        return 0;
    }
    let mut raw = [0u8; 16];
    raw[8..16].copy_from_slice(&1i64.to_ne_bytes());
    if !crate::mm::write_user_bytes(ptr, &raw) {
        return -EFAULT;
    }
    0
}

unsafe fn sys_clock_gettime(_clock: u64, ts_ptr: u64) -> i64 {
    let ticks = crate::apic::pit_ticks();
    let sec = (ticks / 100) as i64;
    let nsec = ((ticks % 100) * 10_000_000) as i64;
    let mut ts = [0u8; 16];
    ts[0..8].copy_from_slice(&sec.to_ne_bytes());
    ts[8..16].copy_from_slice(&nsec.to_ne_bytes());
    if !crate::mm::write_user_bytes(ts_ptr, &ts) {
        return -EFAULT;
    }
    0
}

unsafe fn sys_getrandom(ptr: u64, len: u64, _flags: u64) -> i64 {
    static STATE: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let mut chunk = [0u8; 256];
    let mut done = 0u64;
    while done < len {
        let n = core::cmp::min(chunk.len() as u64, len - done) as usize;
        for byte in chunk.iter_mut().take(n) {
            let mut state = STATE.load(Ordering::Relaxed);
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            STATE.store(state, Ordering::Relaxed);
            *byte = state as u8;
        }
        if !crate::mm::write_user_bytes(ptr + done, &chunk[..n]) {
            return -EFAULT;
        }
        done += n as u64;
    }
    len as i64
}

unsafe fn read_iovec(iov_ptr: u64, index: u64) -> Result<(u64, u64), i64> {
    let mut raw = [0u8; 16];
    if !crate::mm::read_user_bytes(iov_ptr + index * 16, &mut raw) {
        return Err(-EFAULT);
    }
    let base = u64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let len = u64::from_ne_bytes(raw[8..16].try_into().unwrap());
    Ok((base, len))
}

unsafe fn sys_writev(fd: u64, iov_ptr: u64, count: u64) -> i64 {
    if count > 64 {
        return -EINVAL;
    }
    let pid = crate::task::current_pid();
    let desc = if pid == 0 {
        if fd != 1 && fd != 2 {
            return -EBADF;
        }
        crate::proc::FileDesc::CONSOLE
    } else {
        match crate::proc::fd_get(pid, fd) {
            Some(desc) => desc,
            None => return -EBADF,
        }
    };

    let mut total = 0i64;
    for index in 0..count {
        let (base, len) = match read_iovec(iov_ptr, index) {
            Ok(pair) => pair,
            Err(error) => return if total != 0 { total } else { error },
        };
        if len == 0 {
            continue;
        }
        let written = if desc.console {
            write_console(base, len)
        } else if desc.kind == crate::proc::KIND_SOCKET {
            socket_write(desc.index, base, len, desc.flags)
        } else if let Some(number) = crate::vfs::pty_master(desc.index) {
            write_pty(number, true, base, len)
        } else if let Some(number) = crate::vfs::pty_slave(desc.index) {
            write_pty(number, false, base, len)
        } else if desc.kind == crate::proc::KIND_VFS && crate::vfs::is_writable(desc.index) {
            sys_write(fd, base, len)
        } else {
            -EROFS
        };
        if written < 0 {
            return if total != 0 { total } else { written };
        }
        total += written;
        if (written as u64) < len {
            break;
        }
    }
    total
}

unsafe fn sys_readv(fd: u64, iov_ptr: u64, count: u64) -> i64 {
    if count > 64 {
        return -EINVAL;
    }
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.console {
        return 0;
    }
    if desc.kind == crate::proc::KIND_SOCKET {
        let mut total = 0i64;
        for index in 0..count {
            let (base, len) = match read_iovec(iov_ptr, index) {
                Ok(pair) => pair,
                Err(error) => return if total != 0 { total } else { error },
            };
            if len == 0 {
                continue;
            }
            let read = socket_read(desc.index, base, len, desc.flags);
            if read < 0 {
                return if total != 0 { total } else { read };
            }
            total += read;
            if (read as u64) < len {
                break;
            }
        }
        return total;
    }
    if crate::vfs::is_null(desc.index) {
        return 0;
    }
    if crate::vfs::is_fb(desc.index) {
        return -EINVAL;
    }
    if let Some(index) = crate::vfs::input_index(desc.index) {
        if count == 0 {
            return 0;
        }
        let (base, len) = match unsafe { read_iovec(iov_ptr, 0) } {
            Ok(pair) => pair,
            Err(error) => return error,
        };
        return read_input(index, base, len);
    }
    if crate::vfs::pty_master(desc.index).is_some() || crate::vfs::pty_slave(desc.index).is_some() {
        if count == 0 {
            return 0;
        }
        let (base, len) = match unsafe { read_iovec(iov_ptr, 0) } {
            Ok(pair) => pair,
            Err(error) => return error,
        };
        if let Some(number) = crate::vfs::pty_master(desc.index) {
            return read_pty(number, true, base, len);
        }
        if let Some(number) = crate::vfs::pty_slave(desc.index) {
            return read_pty(number, false, base, len);
        }
    }
    let Some(data) = crate::vfs::data(desc.index) else {
        return -EBADF;
    };
    let mut offset = desc.offset as usize;
    let mut total = 0i64;
    for index in 0..count {
        let (base, len) = match read_iovec(iov_ptr, index) {
            Ok(pair) => pair,
            Err(error) => return if total != 0 { total } else { error },
        };
        if offset >= data.len() {
            break;
        }
        let n = core::cmp::min(len, (data.len() - offset) as u64) as usize;
        if n == 0 {
            continue;
        }
        if !crate::mm::write_user_bytes(base, &data[offset..offset + n]) {
            return if total != 0 { total } else { -EFAULT };
        }
        offset += n;
        total += n as i64;
    }
    crate::proc::fd_set_offset(pid, fd, offset as u64);
    total
}

const POLLIN: u32 = canq_common::poll::POLLIN as u32;
const POLLOUT: u32 = canq_common::poll::POLLOUT as u32;
const POLLNVAL: u32 = canq_common::poll::POLLNVAL as u32;

unsafe fn socket_read(index: u16, buf: u64, len: u64, flags: u64) -> i64 {
    if len == 0 {
        return 0;
    }
    let mut chunk = [0u8; 4096];
    loop {
        let epoch = crate::task::wait_epoch();
        let want = core::cmp::min(chunk.len() as u64, len) as usize;
        let n = crate::net::recv(index, &mut chunk[..want]);
        if n == -crate::net::EAGAIN {
            if flags & O_NONBLOCK != 0 {
                return -EAGAIN;
            }
            let read_pid = crate::task::current_pid();
            if crate::proc::has_interrupt(
                read_pid,
                crate::task::current_tid(),
                crate::task::current_blocked(),
            ) {
                return -EINTR;
            }
            crate::task::block_current_wait(epoch, 0);
            continue;
        }
        if n <= 0 {
            return n;
        }
        if !crate::mm::write_user_bytes(buf, &chunk[..n as usize]) {
            return -EFAULT;
        }
        return n;
    }
}

unsafe fn socket_write(index: u16, buf: u64, len: u64, flags: u64) -> i64 {
    if len == 0 {
        return 0;
    }
    let mut chunk = [0u8; 4096];
    let mut done = 0u64;
    while done < len {
        let want = core::cmp::min(chunk.len() as u64, len - done) as usize;
        if !crate::mm::read_user_bytes(buf + done, &mut chunk[..want]) {
            return if done != 0 { done as i64 } else { -EFAULT };
        }
        let n = crate::net::send(index, &chunk[..want]);
        if n == -crate::net::EAGAIN {
            if flags & O_NONBLOCK != 0 {
                return if done != 0 { done as i64 } else { -EAGAIN };
            }
            if crate::proc::has_interrupt(
                crate::task::current_pid(),
                crate::task::current_tid(),
                crate::task::current_blocked(),
            ) {
                return if done != 0 { done as i64 } else { -EINTR };
            }
            crate::task::yield_now();
            continue;
        }
        if n < 0 {
            return if done != 0 { done as i64 } else { n };
        }
        done += n as u64;
        if (n as usize) < want {
            break;
        }
    }
    done as i64
}

unsafe fn read_sockaddr(ptr: u64, len: u64) -> Result<([u8; 108], usize), i64> {
    if ptr == 0 || len < 2 {
        return Err(-EINVAL);
    }
    let mut raw = [0u8; 110];
    let read = core::cmp::min(len, 110) as usize;
    if !crate::mm::read_user_bytes(ptr, &mut raw[..read]) {
        return Err(-EFAULT);
    }
    let family = u16::from_ne_bytes([raw[0], raw[1]]);
    if family != crate::net::AF_UNIX {
        return Err(-crate::net::EAFNOSUPPORT);
    }
    let mut path = [0u8; 108];
    let path_len = core::cmp::min(read.saturating_sub(2), 108);
    path[..path_len].copy_from_slice(&raw[2..2 + path_len]);
    let used = if path_len > 0 && path[0] == 0 {
        path_len
    } else {
        path[..path_len]
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(path_len)
    };
    Ok((path, used))
}

fn socket_fd(pid: u64, fd: u64) -> Result<crate::proc::FileDesc, i64> {
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return Err(-EBADF);
    };
    if desc.kind != crate::proc::KIND_SOCKET {
        return Err(-crate::net::ENOTSOCK);
    }
    Ok(desc)
}

fn sys_socket(domain: u64, kind: u64) -> i64 {
    let pid = crate::task::current_pid();
    let index = crate::net::socket(domain as u16, kind as u16);
    if index < 0 {
        return index;
    }
    match crate::proc::fd_alloc_kind(pid, index as u16, crate::proc::KIND_SOCKET) {
        Some(fd) => fd as i64,
        None => -ENOMEM,
    }
}

unsafe fn sys_connect(fd: u64, addr: u64, len: u64) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    let (path, path_len) = match read_sockaddr(addr, len) {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    crate::net::connect(desc.index, &path[..path_len])
}

unsafe fn sys_accept(fd: u64, addr: u64, addrlen_ptr: u64, flags: u64, _accept4: bool) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    let nonblock = desc.flags & O_NONBLOCK != 0 || flags & O_NONBLOCK != 0;
    loop {
        let epoch = crate::task::wait_epoch();
        let index = crate::net::accept(desc.index);
        if index >= 0 {
            let Some(new_fd) =
                crate::proc::fd_alloc_kind(pid, index as u16, crate::proc::KIND_SOCKET)
            else {
                return -ENOMEM;
            };
            let keep = (O_NONBLOCK | O_CLOEXEC) & flags;
            if keep != 0 {
                crate::proc::fd_set_flags(pid, new_fd, keep);
            }
            if addr != 0 {
                if !crate::mm::write_user_bytes(addr, &crate::net::AF_UNIX.to_ne_bytes()) {
                    return -EFAULT;
                }
                if addrlen_ptr != 0 {
                    let used = 2u32;
                    if !crate::mm::write_user_bytes(addrlen_ptr, &used.to_ne_bytes()) {
                        return -EFAULT;
                    }
                }
            }
            return new_fd as i64;
        }
        if index != -EAGAIN {
            return index;
        }
        if nonblock {
            return -EAGAIN;
        }
        crate::task::block_current_wait(epoch, 0);
    }
}

unsafe fn sys_sendmsg(fd: u64, msg: u64, _flags: u64) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    let mut header = [0u8; 56];
    if !crate::mm::read_user_bytes(msg, &mut header) {
        return -EFAULT;
    }
    let iov_ptr = u64::from_ne_bytes(header[16..24].try_into().unwrap());
    let iov_len = u64::from_ne_bytes(header[24..32].try_into().unwrap());
    let mut total = 0i64;
    for index in 0..iov_len {
        let (base, len) = match read_iovec(iov_ptr, index) {
            Ok(pair) => pair,
            Err(error) => return if total != 0 { total } else { error },
        };
        if len == 0 {
            continue;
        }
        let written = socket_write(desc.index, base, len, desc.flags);
        if written < 0 {
            return if total != 0 { total } else { written };
        }
        total += written;
        if (written as u64) < len {
            break;
        }
    }
    total
}

unsafe fn sys_recvmsg(fd: u64, msg: u64, _flags: u64) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    let mut header = [0u8; 56];
    if !crate::mm::read_user_bytes(msg, &mut header) {
        return -EFAULT;
    }
    let iov_ptr = u64::from_ne_bytes(header[16..24].try_into().unwrap());
    let iov_len = u64::from_ne_bytes(header[24..32].try_into().unwrap());
    let mut total = 0i64;
    for index in 0..iov_len {
        let (base, len) = match read_iovec(iov_ptr, index) {
            Ok(pair) => pair,
            Err(error) => return if total != 0 { total } else { error },
        };
        if len == 0 {
            continue;
        }
        let read = socket_read(desc.index, base, len, desc.flags);
        if read < 0 {
            return if total != 0 { total } else { read };
        }
        total += read;
        if (read as u64) < len {
            break;
        }
    }
    let control_ptr = u64::from_ne_bytes(header[32..40].try_into().unwrap());
    let control_len = u64::from_ne_bytes(header[40..48].try_into().unwrap());
    let mut control_used = 0u64;
    if control_ptr != 0 && control_len >= 28 && crate::net::wants_cred(desc.index) {
        let mut cmsg = [0u8; 32];
        cmsg[0..8].copy_from_slice(&28u64.to_ne_bytes());
        cmsg[8..12].copy_from_slice(&1i32.to_ne_bytes()); // SOL_SOCKET
        cmsg[12..16].copy_from_slice(&2i32.to_ne_bytes()); // SCM_CREDENTIALS
        cmsg[16..20].copy_from_slice(&(pid as i32).to_ne_bytes());
        cmsg[20..24].copy_from_slice(&0u32.to_ne_bytes());
        cmsg[24..28].copy_from_slice(&0u32.to_ne_bytes());
        if !crate::mm::write_user_bytes(control_ptr, &cmsg[..28]) {
            return -EFAULT;
        }
        control_used = 28;
    }
    header[40..48].copy_from_slice(&control_used.to_ne_bytes());
    header[48..52].copy_from_slice(&0i32.to_ne_bytes());
    if !crate::mm::write_user_bytes(msg, &header) {
        return -EFAULT;
    }
    total
}

unsafe fn sys_getaffinity(ptr: u64, len: u64) -> i64 {
    if ptr == 0 || len < 8 {
        return -EINVAL;
    }
    let mut mask = [0u8; 8];
    mask[0] = 0x0f;
    let n = core::cmp::min(len as usize, 8);
    if !crate::mm::write_user_bytes(ptr, &mask[..n]) {
        return -EFAULT;
    }
    n as i64
}

unsafe fn sys_sendto(fd: u64, buf: u64, len: u64, _flags: u64) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    socket_write(desc.index, buf, len, desc.flags)
}

unsafe fn sys_recvfrom(fd: u64, buf: u64, len: u64, _flags: u64) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    socket_read(desc.index, buf, len, desc.flags)
}

unsafe fn sys_bind(fd: u64, addr: u64, len: u64) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    let (path, path_len) = match read_sockaddr(addr, len) {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    crate::net::bind(desc.index, &path[..path_len])
}

fn sys_listen(fd: u64, backlog: u64) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    crate::net::listen(desc.index, backlog as u8)
}

unsafe fn sys_sockname(fd: u64, addr: u64, addrlen_ptr: u64, peer: bool) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    if addr == 0 || addrlen_ptr == 0 {
        return 0;
    }
    let mut requested = [0u8; 4];
    if !crate::mm::read_user_bytes(addrlen_ptr, &mut requested) {
        return -EFAULT;
    }
    let capacity = u32::from_ne_bytes(requested) as usize;
    let mut name = [0u8; 108];
    let path_len = if peer {
        0
    } else {
        crate::net::bound_path(desc.index, &mut name).unwrap_or(0)
    };
    let mut out = [0u8; 110];
    out[0..2].copy_from_slice(&crate::net::AF_UNIX.to_ne_bytes());
    let copy = core::cmp::min(path_len, capacity.saturating_sub(2).min(108));
    out[2..2 + copy].copy_from_slice(&name[..copy]);
    let used = (2 + copy) as u32;
    if !crate::mm::write_user_bytes(addr, &out[..2 + copy])
        || !crate::mm::write_user_bytes(addrlen_ptr, &used.to_ne_bytes())
    {
        return -EFAULT;
    }
    0
}

unsafe fn sys_socketpair(domain: u64, kind: u64, _protocol: u64, sv: u64) -> i64 {
    let Some((first, second)) = crate::net::socketpair(domain as u16, (kind & 0xf) as u16) else {
        return -EAFNOSUPPORT;
    };
    let pid = crate::task::current_pid();
    let Some(fd0) = crate::proc::fd_alloc_kind(pid, first, crate::proc::KIND_SOCKET) else {
        return -ENOMEM;
    };
    let Some(fd1) = crate::proc::fd_alloc_kind(pid, second, crate::proc::KIND_SOCKET) else {
        return -ENOMEM;
    };
    let keep = (O_NONBLOCK | O_CLOEXEC) & kind;
    if keep != 0 {
        crate::proc::fd_set_flags(pid, fd0, keep);
        crate::proc::fd_set_flags(pid, fd1, keep);
    }
    let mut pair = [0u8; 8];
    pair[0..4].copy_from_slice(&(fd0 as i32).to_ne_bytes());
    pair[4..8].copy_from_slice(&(fd1 as i32).to_ne_bytes());
    if !crate::mm::write_user_bytes(sv, &pair) {
        return -EFAULT;
    }
    0
}

fn sys_shutdown(fd: u64, how: u64) -> i64 {
    if how > u32::MAX as u64 {
        return -EINVAL;
    }
    let pid = crate::task::current_pid();
    match socket_fd(pid, fd) {
        Ok(desc) => crate::net::shutdown(desc.index, how as u32),
        Err(error) => error,
    }
}

unsafe fn sys_setsockopt(fd: u64, level: u64, name: u64, value: u64, len: u64) -> i64 {
    let pid = crate::task::current_pid();
    let desc = match socket_fd(pid, fd) {
        Ok(desc) => desc,
        Err(error) => return error,
    };
    if level == 1 && name == 16 {
        // SO_PASSCRED
        let mut raw = [0u8; 4];
        if value == 0 || len < 4 || !crate::mm::read_user_bytes(value, &mut raw) {
            return -EFAULT;
        }
        crate::net::set_passcred(desc.index, i32::from_ne_bytes(raw) != 0);
        return 0;
    }
    0
}

unsafe fn sys_getsockopt(fd: u64, _level: u64, name: u64, value: u64, len_ptr: u64) -> i64 {
    let pid = crate::task::current_pid();
    if let Err(error) = socket_fd(pid, fd) {
        return error;
    }
    if value == 0 || len_ptr == 0 {
        return -EINVAL;
    }
    let mut len_raw = [0u8; 4];
    if !crate::mm::read_user_bytes(len_ptr, &mut len_raw) {
        return -EFAULT;
    }
    let len = u32::from_ne_bytes(len_raw) as usize;
    if len < 4 {
        return -EINVAL;
    }
    if name == 17 {
        // SO_PEERCRED: struct ucred { pid, uid, gid }.
        let mut cred = [0u8; 12];
        cred[0..4].copy_from_slice(&(pid as i32).to_ne_bytes());
        if !crate::mm::write_user_bytes(value, &cred)
            || !crate::mm::write_user_bytes(len_ptr, &12u32.to_ne_bytes())
        {
            return -EFAULT;
        }
        return 0;
    }
    let answer: u32 = match name {
        3 => 1,                               // SO_TYPE
        4 => 0,                               // SO_ERROR
        7 | 8 => crate::net::BUF_SIZE as u32, // SO_SNDBUF/SO_RCVBUF
        30 => 0,                              // SO_ACCEPTCONN
        _ => 0,
    };
    if !crate::mm::write_user_bytes(value, &answer.to_ne_bytes())
        || !crate::mm::write_user_bytes(len_ptr, &4u32.to_ne_bytes())
    {
        return -EFAULT;
    }
    0
}

unsafe fn sys_statfs(_path: u64, buf: u64) -> i64 {
    let mut out = [0u8; 120];
    out[0..8].copy_from_slice(&0x0102_1994u64.to_ne_bytes()); // TMPFS_MAGIC
    out[8..16].copy_from_slice(&4096u64.to_ne_bytes());
    out[16..24].copy_from_slice(&2048u64.to_ne_bytes());
    out[24..32].copy_from_slice(&1024u64.to_ne_bytes());
    out[32..40].copy_from_slice(&1024u64.to_ne_bytes());
    out[40..48].copy_from_slice(&(crate::vfs::MAX_FILES as u64).to_ne_bytes());
    out[48..56].copy_from_slice(&(crate::vfs::MAX_FILES as u64 / 2).to_ne_bytes());
    out[64..72].copy_from_slice(&255u64.to_ne_bytes());
    out[72..80].copy_from_slice(&4096u64.to_ne_bytes());
    if !crate::mm::write_user_bytes(buf, &out) {
        return -EFAULT;
    }
    0
}

fn sys_inotify_init(flags: u64) -> i64 {
    let pid = crate::task::current_pid();
    let id = crate::event::inotify_create(flags as u32);
    if id < 0 {
        return id;
    }
    let Some(fd) = crate::proc::fd_alloc_kind(pid, id as u16, crate::proc::KIND_INOTIFY) else {
        return -ENOMEM;
    };
    crate::proc::fd_set_flags(pid, fd, flags & (O_NONBLOCK | O_CLOEXEC));
    fd as i64
}

unsafe fn sys_inotify_add_watch(fd: u64, path_ptr: u64, mask: u32) -> i64 {
    let mut path = [0u8; 256];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let Some(node) = crate::vfs::lookup(&path[..len]) else {
        return -ENOENT;
    };
    let _ = node;
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.kind != crate::proc::KIND_INOTIFY {
        return -EINVAL;
    }
    crate::event::inotify_add_watch(desc.index, &path[..len], mask)
}

fn sys_inotify_rm_watch(fd: u64, wd: i32) -> i64 {
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.kind != crate::proc::KIND_INOTIFY {
        return -EINVAL;
    }
    crate::event::inotify_rm_watch(desc.index, wd)
}

fn sys_close_range(first: u64, last: u64, flags: u64) -> i64 {
    let fds = X86Fds {
        pid: crate::task::current_pid(),
    };
    match canq_common::syscall::close_range_fd(&fds, first, last, flags) {
        Ok(()) => 0,
        Err(error) => -(error as i64),
    }
}

fn sys_eventfd(initval: u64, flags: u64) -> i64 {
    const EFD_NONBLOCK: u64 = 0x800;
    const EFD_CLOEXEC: u64 = 0x80000;
    if flags & !(1 | EFD_NONBLOCK | EFD_CLOEXEC) != 0 || initval > u32::MAX as u64 {
        return -EINVAL;
    }
    let pid = crate::task::current_pid();
    let id = crate::event::eventfd_create(initval as u32, flags as u32);
    if id < 0 {
        return id;
    }
    let Some(fd) = crate::proc::fd_alloc_kind(pid, id as u16, crate::proc::KIND_EVENTFD) else {
        return -ENOMEM;
    };
    crate::proc::fd_set_flags(pid, fd, flags & (O_NONBLOCK | O_CLOEXEC));
    fd as i64
}

unsafe fn sys_signalfd4(fd: i64, mask_ptr: u64, sizemask: u64, flags: u64) -> i64 {
    const SFD_NONBLOCK: u64 = O_NONBLOCK;
    const SFD_CLOEXEC: u64 = O_CLOEXEC;
    if sizemask != 8 || flags & !(SFD_NONBLOCK | SFD_CLOEXEC) != 0 {
        return -EINVAL;
    }
    let mut raw = [0u8; 8];
    if !crate::mm::read_user_bytes(mask_ptr, &mut raw) {
        return -EFAULT;
    }
    let mask = u64::from_ne_bytes(raw);
    let pid = crate::task::current_pid();
    if fd == -1 {
        let id = crate::event::signalfd_create(mask);
        if id < 0 {
            return id;
        }
        let Some(new_fd) =
            crate::proc::fd_alloc_kind(pid, id as u16, crate::proc::KIND_SIGNALFD)
        else {
            crate::event::signalfd_close(id as u16);
            return -ENOMEM;
        };
        crate::proc::fd_set_flags(pid, new_fd, flags & (SFD_NONBLOCK | SFD_CLOEXEC));
        return new_fd as i64;
    }
    let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
        return -EBADF;
    };
    if desc.kind != crate::proc::KIND_SIGNALFD {
        return -EINVAL;
    }
    match crate::event::signalfd_set_mask(desc.index, mask) {
        0 => fd,
        error => error,
    }
}

fn sys_timerfd_create(clock: i32, flags: u64) -> i64 {
    const TFD_NONBLOCK: u64 = 0x800;
    const TFD_CLOEXEC: u64 = 0x80000;
    if flags & !(TFD_NONBLOCK | TFD_CLOEXEC) != 0 {
        return -EINVAL;
    }
    let pid = crate::task::current_pid();
    let id = crate::event::timerfd_create(clock, flags as u32);
    if id < 0 {
        return id;
    }
    let Some(fd) = crate::proc::fd_alloc_kind(pid, id as u16, crate::proc::KIND_TIMERFD) else {
        return -ENOMEM;
    };
    crate::proc::fd_set_flags(pid, fd, flags & (O_NONBLOCK | O_CLOEXEC));
    fd as i64
}

unsafe fn sys_timerfd_settime(fd: u64, flags: u64, new_ptr: u64, old_ptr: u64) -> i64 {
    use canq_common::timerfd::{
        decode_itimerspec, encode_itimerspec, TFD_TIMER_ALLOWED_FLAGS,
    };
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.kind != crate::proc::KIND_TIMERFD || new_ptr == 0 {
        return -EINVAL;
    }
    if flags & !(TFD_TIMER_ALLOWED_FLAGS as u64) != 0 {
        return -EINVAL;
    }
    let mut raw = [0u8; 32];
    if !crate::mm::read_user_bytes(new_ptr, &mut raw) {
        return -EFAULT;
    }
    let (interval, value) = match decode_itimerspec(&raw) {
        Ok(pair) => pair,
        Err(error) => return -(error as i64),
    };
    let old = match crate::event::timerfd_settime(desc.index, flags, interval, value) {
        Ok(old) => old,
        Err(error) => return error,
    };
    if old_ptr != 0 {
        let encoded = encode_itimerspec(old.0, old.1);
        if !crate::mm::write_user_bytes(old_ptr, &encoded) {
            return -EFAULT;
        }
    }
    0
}

unsafe fn sys_timerfd_gettime(fd: u64, out: u64) -> i64 {
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.kind != crate::proc::KIND_TIMERFD {
        return -EINVAL;
    }
    let mut raw = [0u8; 32];
    let rc = crate::event::timerfd_gettime(desc.index, &mut raw);
    if rc < 0 {
        return rc;
    }
    if !crate::mm::write_user_bytes(out, &raw) {
        return -EFAULT;
    }
    0
}

fn sys_epoll_create1(flags: u64) -> i64 {
    let pid = crate::task::current_pid();
    let index = crate::net::epoll_create(pid);
    if index < 0 {
        return index;
    }
    match crate::proc::fd_alloc_kind(pid, index as u16, crate::proc::KIND_EPOLL) {
        Some(fd) => {
            if flags & O_CLOEXEC != 0 {
                crate::proc::fd_set_flags(pid, fd, O_CLOEXEC);
            }
            fd as i64
        }
        None => -ENOMEM,
    }
}

unsafe fn sys_epoll_ctl(epfd: u64, op: u64, fd: u64, event_ptr: u64) -> i64 {
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, epfd) else {
        return -EBADF;
    };
    if desc.kind != crate::proc::KIND_EPOLL {
        return -EINVAL;
    }
    let mut events = 0u32;
    let mut data = 0u64;
    if event_ptr != 0 {
        let mut raw = [0u8; 12];
        if !crate::mm::read_user_bytes(event_ptr, &mut raw) {
            return -EFAULT;
        }
        events = u32::from_ne_bytes(raw[0..4].try_into().unwrap());
        data = u64::from_ne_bytes(raw[4..12].try_into().unwrap());
    }
    crate::net::epoll_ctl(desc.index, op, fd as i32, events, data)
}

fn ready_mask(pid: u64, fd: i64, events: u32) -> u32 {
    if fd < 0 {
        return 0;
    }
    let Some(desc) = crate::proc::fd_get(pid, fd as u64) else {
        return POLLNVAL;
    };
    if desc.kind == crate::proc::KIND_SOCKET {
        return crate::net::events(desc.index, events);
    }
    if desc.kind == crate::proc::KIND_EVENTFD {
        return crate::event::eventfd_events(desc.index, events);
    }
    if desc.kind == crate::proc::KIND_TIMERFD {
        return crate::event::timerfd_events(desc.index, events);
    }
    if desc.kind == crate::proc::KIND_SIGNALFD {
        return crate::event::signalfd_events(
            desc.index,
            pid,
            crate::task::current_tid(),
            events,
        );
    }
    if desc.kind == crate::proc::KIND_INOTIFY {
        return 0;
    }
    if let Some(index) = crate::vfs::input_index(desc.index) {
        let mut ready = 0;
        if events & POLLIN != 0 && crate::ps2::has_event(index) {
            ready |= POLLIN;
        }
        return ready;
    }
    if let Some(number) = crate::vfs::pty_master(desc.index) {
        return crate::pty::poll_master(number, events as u16) as u32;
    }
    if let Some(number) = crate::vfs::pty_slave(desc.index) {
        return crate::pty::poll_slave(number, events as u16) as u32;
    }
    let mut ready = 0;
    if events & POLLIN != 0 {
        ready |= POLLIN;
    }
    if events & POLLOUT != 0 {
        ready |= POLLOUT;
    }
    ready
}

struct ReadyMaskProbe {
    pid: u64,
}

impl canq_common::poll::PollReady for ReadyMaskProbe {
    fn poll_ready(&self, fd: usize, events: u16) -> u16 {
        ready_mask(self.pid, fd as i64, events as u32) as u16
    }
}

unsafe fn poll_wait(fds: &mut [PollFd], timeout_ms: i32) -> i32 {
    let pid = crate::task::current_pid();
    let probe = ReadyMaskProbe { pid };
    let deadline = if timeout_ms < 0 {
        None
    } else {
        let ticks = crate::apic::pit_ticks();
        Some(ticks + (timeout_ms as u64 + 9) / 10)
    };
    loop {
        let epoch = crate::task::wait_epoch();
        let count = canq_common::poll::poll_scan(&probe, fds);
        if count != 0 {
            return count as i32;
        }
        if crate::proc::has_interrupt(pid, crate::task::current_tid(), crate::task::current_blocked()) {
            return -(EINTR as i32);
        }
        if let Some(deadline) = deadline {
            if crate::apic::pit_ticks() >= deadline {
                return 0;
            }
        }
        crate::task::block_current_wait(epoch, deadline.unwrap_or(0));
    }
}

unsafe fn sys_poll(fds_ptr: u64, nfds: u32, timeout_ms: i32) -> i64 {
    if nfds > 64 {
        return -EINVAL;
    }
    let mut fds = [PollFd {
        fd: -1,
        events: 0,
        revents: 0,
    }; 64];
    for index in 0..nfds as usize {
        let mut raw = [0u8; 8];
        if !crate::mm::read_user_bytes(fds_ptr + index as u64 * 8, &mut raw) {
            return -EFAULT;
        }
        fds[index] = PollFd::from_ne_bytes(raw);
    }
    if nfds == 0 {
        let pid = crate::task::current_pid();
        let deadline = if timeout_ms < 0 {
            None
        } else {
            Some(crate::apic::pit_ticks() + (timeout_ms as u64 + 9) / 10)
        };
        loop {
            if crate::proc::has_interrupt(pid, crate::task::current_tid(), crate::task::current_blocked()) {
                return -EINTR;
            }
            if let Some(deadline) = deadline {
                if crate::apic::pit_ticks() >= deadline {
                    return 0;
                }
            }
            let epoch = crate::task::wait_epoch();
            crate::task::block_current_wait(epoch, deadline.unwrap_or(0));
        }
    }
    let ready = poll_wait(&mut fds[..nfds as usize], timeout_ms);
    if ready < 0 {
        return ready as i64;
    }
    for index in 0..nfds as usize {
        if !crate::mm::write_user_bytes(fds_ptr + index as u64 * 8, &fds[index].to_ne_bytes()) {
            return -EFAULT;
        }
    }
    ready as i64
}

fn tid() -> u64 {
    crate::task::current_tid()
}

unsafe fn sys_epoll_pwait2(
    epfd: u64,
    events_ptr: u64,
    maxevents: u64,
    timeout_ptr: u64,
) -> i64 {
    let timeout_ms = if timeout_ptr == 0 {
        -1
    } else {
        let mut raw = [0u8; 16];
        if !crate::mm::read_user_bytes(timeout_ptr, &mut raw) {
            return -EFAULT;
        }
        let sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
        let nsec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
        if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
            return -EINVAL;
        }
        let ms = sec
            .saturating_mul(1000)
            .saturating_add((nsec + 999_999) / 1_000_000);
        if ms > i32::MAX as i64 {
            i32::MAX
        } else {
            ms as i32
        }
    };
    sys_epoll_wait(epfd, events_ptr, maxevents, timeout_ms)
}

unsafe fn sys_epoll_wait(epfd: u64, events_ptr: u64, maxevents: u64, timeout_ms: i32) -> i64 {
    let _ = tid();
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, epfd) else {
        return -EBADF;
    };
    if desc.kind != crate::proc::KIND_EPOLL {
        return -EINVAL;
    }
    let limit = core::cmp::min(maxevents as usize, crate::net::MAX_EPOLL_ENTRIES);
    if limit == 0 {
        return -EINVAL;
    }
    let deadline = if timeout_ms < 0 {
        None
    } else {
        let ticks = crate::apic::pit_ticks();
        Some(ticks + (timeout_ms as u64 + 9) / 10)
    };
    let mut raw_entries = [(0i32, 0u32, 0u64); crate::net::MAX_EPOLL_ENTRIES];
    loop {
        let epoch = crate::task::wait_epoch();
        let count = crate::net::epoll_entries(desc.index, &mut raw_entries[..limit]);
        let mut ready = 0usize;
        for &(fd, events, data) in raw_entries[..count].iter() {
            let mask = ready_mask(pid, fd as i64, events);
            if mask == 0 {
                continue;
            }
            let mut raw = [0u8; 12];
            raw[0..4].copy_from_slice(&mask.to_ne_bytes());
            raw[4..12].copy_from_slice(&data.to_ne_bytes());
            if !crate::mm::write_user_bytes(events_ptr + ready as u64 * 12, &raw) {
                return -EFAULT;
            }
            ready += 1;
        }
        if ready != 0 {
            return ready as i64;
        }
        if crate::proc::has_interrupt(pid, crate::task::current_tid(), crate::task::current_blocked()) {
            return -EINTR;
        }
        if let Some(deadline) = deadline {
            if crate::apic::pit_ticks() >= deadline {
                return 0;
            }
        }
        crate::task::block_current_wait(epoch, deadline.unwrap_or(0));
    }
}

unsafe fn sys_pipe(fds_ptr: u64, pipe2: bool, flags: u64) -> i64 {
    let (first, second) = match crate::net::socketpair(crate::net::AF_UNIX, crate::net::SOCK_STREAM)
    {
        Some(pair) => pair,
        None => return -ENOMEM,
    };
    let pid = crate::task::current_pid();
    let Some(fd0) = crate::proc::fd_alloc_kind(pid, first, crate::proc::KIND_SOCKET) else {
        return -ENOMEM;
    };
    let Some(fd1) = crate::proc::fd_alloc_kind(pid, second, crate::proc::KIND_SOCKET) else {
        return -ENOMEM;
    };
    let keep = (O_NONBLOCK | O_CLOEXEC) & if pipe2 { flags } else { 0 };
    if keep != 0 {
        crate::proc::fd_set_flags(pid, fd0, keep);
        crate::proc::fd_set_flags(pid, fd1, keep);
    }
    let mut pair = [0u8; 8];
    pair[0..4].copy_from_slice(&(fd0 as i32).to_ne_bytes());
    pair[4..8].copy_from_slice(&(fd1 as i32).to_ne_bytes());
    if !crate::mm::write_user_bytes(fds_ptr, &pair) {
        return -EFAULT;
    }
    0
}

unsafe fn sys_select(
    nfds: u64,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    timeout_ptr: u64,
) -> i64 {
    let nfds = core::cmp::min(nfds, 64) as usize;
    let words = (nfds + 63) / 64;
    let mut sets = [FdSet::new(); 3];
    for (index, ptr) in [readfds, writefds, exceptfds].iter().enumerate() {
        if *ptr != 0 {
            let mut raw = [0u8; FD_SET_WORDS * 8];
            if !crate::mm::read_user_bytes(*ptr, &mut raw[..words * 8]) {
                return -EFAULT;
            }
            sets[index] = FdSet::from_ne_bytes(&raw[..words * 8]).unwrap_or_default();
        }
    }
    let mut timeout_ms = -1i32;
    if timeout_ptr != 0 {
        let mut raw = [0u8; 16];
        if !crate::mm::read_user_bytes(timeout_ptr, &mut raw) {
            return -EFAULT;
        }
        let sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
        let usec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
        let ms = sec.saturating_mul(1000) + (usec + 999) / 1000;
        timeout_ms = if ms > i32::MAX as i64 {
            i32::MAX
        } else {
            ms as i32
        };
    }

    let mut fds = [PollFd::new(-1, 0); 128];
    let count = canq_common::poll::select_pollfds(&sets, nfds, &mut fds);
    if count == 0 {
        let pid = crate::task::current_pid();
        let deadline = if timeout_ms < 0 {
            None
        } else {
            Some(crate::apic::pit_ticks() + (timeout_ms as u64 + 9) / 10)
        };
        loop {
            if crate::proc::has_interrupt(
                pid,
                crate::task::current_tid(),
                crate::task::current_blocked(),
            ) {
                return -EINTR;
            }
            if let Some(deadline) = deadline {
                if crate::apic::pit_ticks() >= deadline {
                    return 0;
                }
            }
            let epoch = crate::task::wait_epoch();
            crate::task::block_current_wait(epoch, deadline.unwrap_or(0));
        }
    }
    let ready = poll_wait(&mut fds[..count], timeout_ms);
    let mut result_sets = [FdSet::new(); 3];
    canq_common::poll::collect_select_results(&fds[..count], &mut result_sets);
    for (index, ptr) in [readfds, writefds, exceptfds].iter().enumerate() {
        if *ptr != 0 {
            let mut raw = [0u8; FD_SET_WORDS * 8];
            if !result_sets[index].write_ne_bytes(&mut raw[..words * 8])
                || !crate::mm::write_user_bytes(*ptr, &raw[..words * 8])
            {
                return -EFAULT;
            }
        }
    }
    ready as i64
}

unsafe fn sys_nanosleep(req: u64, _rem: u64) -> i64 {
    if req == 0 {
        return -EFAULT;
    }
    let mut raw = [0u8; 16];
    if !crate::mm::read_user_bytes(req, &mut raw) {
        return -EFAULT;
    }
    let sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let nsec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
    let ms = sec.saturating_mul(1000) + (nsec + 999_999) / 1_000_000;
    let start = crate::apic::pit_ticks();
    let deadline = start + (ms.max(0) as u64 + 9) / 10;
    while crate::apic::pit_ticks() < deadline {
        let epoch = crate::task::wait_epoch();
        crate::task::block_current_wait(epoch, deadline);
    }
    0
}

unsafe fn sys_gettimeofday(tv: u64, _tz: u64) -> i64 {
    if tv == 0 {
        return 0;
    }
    let ticks = crate::apic::pit_ticks();
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&((ticks / 100) as i64).to_ne_bytes());
    raw[8..16].copy_from_slice(&(((ticks % 100) * 10_000) as i64).to_ne_bytes());
    if !crate::mm::write_user_bytes(tv, &raw) {
        return -EFAULT;
    }
    0
}

unsafe fn sys_sysinfo(ptr: u64) -> i64 {
    if ptr == 0 {
        return -EFAULT;
    }
    let mut out = [0u8; 112];
    let (free, _, _) = crate::frames::stats();
    let total = crate::frames::N_FRAMES as u64 * crate::page_table::PAGE_SIZE as u64;
    let freeram = free as u64 * crate::page_table::PAGE_SIZE as u64;
    out[32..40].copy_from_slice(&total.to_ne_bytes());
    out[40..48].copy_from_slice(&freeram.to_ne_bytes());
    out[80..82].copy_from_slice(&(crate::proc::live_count() as u16).to_ne_bytes());
    out[104..108].copy_from_slice(&(crate::page_table::PAGE_SIZE as u32).to_ne_bytes());
    if !crate::mm::write_user_bytes(ptr, &out) {
        return -EFAULT;
    }
    0
}

unsafe fn sys_mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, offset: u64) -> i64 {
    const MAP_SHARED: u64 = 1;
    const MAP_PRIVATE: u64 = 2;
    const MAP_FIXED: u64 = 0x10;
    const MAP_ANONYMOUS: u64 = 0x20;
    let fixed = flags & MAP_FIXED != 0;
    if !fixed && addr != 0 {
        return -EINVAL;
    }
    if fixed && addr % PAGE_SIZE != 0 {
        return -EINVAL;
    }
    if flags & (MAP_SHARED | MAP_PRIVATE) == 0 {
        return -EINVAL;
    }
    if prot & !((PROT_READ | PROT_WRITE | PROT_EXEC) as u64) != 0 {
        return -EINVAL;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return -ENOMEM;
    }

    if flags & MAP_ANONYMOUS != 0 {
        if fixed {
            return if (*aspace).mmap_anon_at(addr, len, prot as u32) {
                addr as i64
            } else {
                -ENOMEM
            };
        }
        return match (*aspace).mmap_anon(len, prot as u32) {
            Some(va) => va as i64,
            None => -ENOMEM,
        };
    }

    if offset % PAGE_SIZE != 0 {
        return -EINVAL;
    }
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.console {
        return -ENODEV;
    }
    if crate::vfs::is_fb(desc.index) {
        return match (*aspace).mmap_phys(len, prot as u32, crate::fb::phys()) {
            Some(va) => va as i64,
            None => -ENOMEM,
        };
    }
    const MAP_SHARED_FLAG: u64 = 1;
    if flags & MAP_SHARED_FLAG != 0
        && prot & PROT_WRITE as u64 != 0
        && crate::vfs::is_writable(desc.index)
    {
        if fixed {
            return -EINVAL;
        }
        let Some(phys) = crate::vfs::backing_phys(desc.index, offset) else {
            return -EINVAL;
        };
        return match (*aspace).mmap_phys(len, prot as u32, phys) {
            Some(va) => va as i64,
            None => -ENOMEM,
        };
    }
    let Some(data) = crate::vfs::data(desc.index) else {
        return -ENODEV;
    };
    if fixed {
        return if (*aspace).mmap_file_at(addr, len, prot as u32, data, offset) {
            addr as i64
        } else {
            -ENOMEM
        };
    }
    match (*aspace).mmap_file(len, prot as u32, data, offset) {
        Some(va) => va as i64,
        None => -ENOMEM,
    }
}

unsafe fn sys_mremap(old: u64, old_len: u64, new_len: u64, flags: u64, new_addr: u64) -> i64 {
    const MREMAP_MAYMOVE: u64 = 1;
    const MREMAP_FIXED: u64 = 2;
    let aspace = crate::mm::current();
    if aspace.is_null() || old % 4096 != 0 || new_len == 0 {
        return -EINVAL;
    }
    let old_len = core::cmp::max((old_len + 4095) & !4095, 4096);
    let new_size = (new_len + 4095) & !4095;
    if new_size <= old_len {
        if new_size < old_len {
            (*aspace).unmap_range(old + new_size, old + old_len);
        }
        return old as i64;
    }
    if flags & MREMAP_FIXED != 0 {
        if new_addr % 4096 != 0 {
            return -EINVAL;
        }
    } else if flags & MREMAP_MAYMOVE == 0 {
        return -ENOMEM;
    }
    let Some(vma) = (*aspace).find(old) else {
        return -EFAULT;
    };
    let prot = vma.prot;
    let dst = if flags & MREMAP_FIXED != 0 {
        if !(*aspace).mmap_anon_at(new_addr, new_size, prot) {
            return -ENOMEM;
        }
        new_addr
    } else {
        match (*aspace).mmap_anon(new_size, prot) {
            Some(va) => va,
            None => return -ENOMEM,
        }
    };
    let mut copied = 0u64;
    let mut chunk = [0u8; 4096];
    while copied < old_len {
        let n = core::cmp::min(chunk.len() as u64, old_len - copied) as usize;
        if !crate::mm::read_user_bytes(old + copied, &mut chunk[..n]) {
            break;
        }
        if !crate::mm::write_user_bytes(dst + copied, &chunk[..n]) {
            break;
        }
        copied += n as u64;
    }
    if flags & MREMAP_FIXED != 0 {
        (*aspace).unmap_range(old, old + old_len);
    } else {
        (*aspace).unmap_range(old, old + old_len);
    }
    dst as i64
}

unsafe fn sys_munmap(addr: u64, len: u64) -> i64 {
    let aspace = crate::mm::current();
    if aspace.is_null() || !(*aspace).unmap_range(addr, addr.wrapping_add(len)) {
        return -EINVAL;
    }
    0
}

unsafe fn sys_mprotect(addr: u64, len: u64, prot: u64) -> i64 {
    if prot & !((PROT_READ | PROT_WRITE | PROT_EXEC) as u64) != 0 {
        return -EINVAL;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() || !(*aspace).protect_range(addr, addr.wrapping_add(len), prot as u32) {
        return -EINVAL;
    }
    0
}

unsafe fn sys_brk(addr: u64) -> i64 {
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return -ENOMEM;
    }
    let current = (*aspace).brk;
    if current == 0 {
        return 0;
    }
    if addr == 0 {
        return current as i64;
    }
    if addr < crate::addr::USER_BRK_BASE || addr > crate::addr::USER_BRK_LIMIT {
        return current as i64;
    }
    (*aspace).brk = addr;
    addr as i64
}

unsafe fn sys_getdents64(fd: u64, buf: u64, count: u64) -> i64 {
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.console || desc.kind != crate::proc::KIND_VFS || !crate::vfs::is_dir(desc.index) {
        return -ENOTDIR;
    }
    if count > 4096 {
        return -EINVAL;
    }
    let fds = X86Fds { pid };
    match canq_common::syscall::getdents64(&fds, fd as usize, buf as usize, count as usize) {
        Ok(used) => used as i64,
        Err(error) => -(error as i64),
    }
}

/// `fork`: copy the current address space and resume in a new process with
/// `rax = 0` in the child.
const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

const UC_MCONTEXT: u64 = 40;
const UC_SIGMASK: u64 = 296;
const SC_RSP: u64 = 120;
const SC_RIP: u64 = 128;
const SC_EFLAGS: u64 = 136;
const SC_RAX: u64 = 104;

unsafe fn sys_rt_sigaction(sig: u64, act: u64, oldact: u64, sigsetsize: u64) -> i64 {
    if sig == 0 || sig > 64 || sigsetsize != 8 {
        return -EINVAL;
    }
    let pid = crate::task::current_pid();
    if pid == 0 {
        return -EINVAL;
    }
    let old = if oldact != 0 {
        Some(crate::proc::sigaction(pid, sig))
    } else {
        None
    };
    if act != 0 {
        let mut bytes = [0u8; 32];
        if !crate::mm::read_user_bytes(act, &mut bytes) {
            return -EFAULT;
        }
        let action = crate::proc::SigAction {
            handler: u64::from_ne_bytes(bytes[0..8].try_into().unwrap()),
            flags: u64::from_ne_bytes(bytes[8..16].try_into().unwrap()),
            restorer: u64::from_ne_bytes(bytes[16..24].try_into().unwrap()),
            mask: u64::from_ne_bytes(bytes[24..32].try_into().unwrap()),
        };
        if crate::proc::set_sigaction(pid, sig, action).is_none() {
            return -EINVAL;
        }
    }
    if let Some(old) = old {
        let mut bytes = [0u8; 32];
        bytes[0..8].copy_from_slice(&old.handler.to_ne_bytes());
        bytes[8..16].copy_from_slice(&old.flags.to_ne_bytes());
        bytes[16..24].copy_from_slice(&old.restorer.to_ne_bytes());
        bytes[24..32].copy_from_slice(&old.mask.to_ne_bytes());
        if !crate::mm::write_user_bytes(oldact, &bytes) {
            return -EFAULT;
        }
    }
    0
}

unsafe fn sys_rt_sigprocmask(how: u64, set: u64, oldset: u64, sigsetsize: u64) -> i64 {
    if sigsetsize != 8 || how > 2 {
        return -EINVAL;
    }
    let current = crate::task::current_blocked();
    if oldset != 0 && !crate::mm::write_user_bytes(oldset, &current.to_ne_bytes()) {
        return -EFAULT;
    }
    if set != 0 {
        let mut bytes = [0u8; 8];
        if !crate::mm::read_user_bytes(set, &mut bytes) {
            return -EFAULT;
        }
        let value = u64::from_ne_bytes(bytes);
        let next = match how {
            0 => current | value,
            1 => current & !value,
            _ => value,
        };
        crate::task::set_current_blocked(canq_common::signal::sanitize_block_mask(next));
    }
    0
}

unsafe fn sys_rt_sigreturn(frame: &mut SyscallFrame) -> i64 {
    let base = frame.user_rsp;
    let mut context = [0u8; 256];
    if !crate::mm::read_user_bytes(base + UC_MCONTEXT, &mut context) {
        return -EFAULT;
    }
    let get = |offset: u64| -> u64 {
        u64::from_ne_bytes(
            context[offset as usize..offset as usize + 8]
                .try_into()
                .unwrap(),
        )
    };
    frame.r8 = get(0);
    frame.r9 = get(8);
    frame.r10 = get(16);
    frame.r11 = get(24);
    frame.r12 = get(32);
    frame.r13 = get(40);
    frame.r14 = get(48);
    frame.r15 = get(56);
    frame.rdi = get(64);
    frame.rsi = get(72);
    frame.rbp = get(80);
    frame.rbx = get(88);
    frame.rdx = get(96);
    let saved_rax = get(SC_RAX);
    frame.rax = saved_rax;
    frame.rcx = get(112);
    frame.user_rsp = get(SC_RSP);
    frame.user_rip = get(SC_RIP);
    frame.user_rflags = get(SC_EFLAGS);

    let mut mask = [0u8; 8];
    if crate::mm::read_user_bytes(base + UC_SIGMASK, &mut mask) {
        crate::task::set_current_blocked(u64::from_ne_bytes(mask));
    }
    saved_rax as i64
}

unsafe fn sys_kill(pid: i64, sig: u64) -> i64 {
    if sig > 64 {
        return -EINVAL;
    }
    let caller = crate::task::current_pid();
    if pid == 0 || pid < 0 {
        let pgid = if pid == 0 {
            crate::proc::pgid(caller)
        } else {
            (-pid) as u64
        };
        if sig == 0 {
            return if crate::proc::pgrp_exists(pgid) {
                0
            } else {
                -ESRCH
            };
        }
        return if crate::proc::signal_pgrp(pgid, sig) {
            0
        } else {
            -ESRCH
        };
    }
    let target = pid as u64;
    if target == 0 {
        return -EPERM;
    }
    if sig == 0 {
        return if crate::proc::exists(target) {
            0
        } else {
            -ESRCH
        };
    }
    if crate::proc::signal(target, sig) {
        0
    } else {
        -ESRCH
    }
}

fn sys_setpgid(caller: u64, pid: i64, pgid: i64) -> i64 {
    if pgid < 0 {
        return -EINVAL;
    }
    let target = if pid == 0 {
        caller
    } else if pid > 0 {
        pid as u64
    } else {
        return -EINVAL;
    };
    match crate::proc::set_pgid(caller, target, pgid as u64) {
        Ok(()) => 0,
        Err(crate::proc::PgrpError::NoProcess) => -ESRCH,
        Err(crate::proc::PgrpError::Perm | crate::proc::PgrpError::NoGroup) => -EPERM,
    }
}

fn target_pid(caller: u64, pid: i64) -> Option<u64> {
    if pid == 0 {
        Some(caller)
    } else if pid > 0 {
        Some(pid as u64)
    } else {
        None
    }
}

fn sys_getpgid(caller: u64, pid: i64) -> i64 {
    let Some(target) = target_pid(caller, pid) else {
        return -EINVAL;
    };
    let pgid = crate::proc::pgid(target);
    if pgid == 0 {
        -ESRCH
    } else {
        pgid as i64
    }
}

fn sys_getsid(caller: u64, pid: i64) -> i64 {
    let Some(target) = target_pid(caller, pid) else {
        return -EINVAL;
    };
    let sid = crate::proc::sid(target);
    if sid == 0 {
        -ESRCH
    } else {
        sid as i64
    }
}

fn sys_setsid(caller: u64) -> i64 {
    match crate::proc::setsid(caller) {
        Some(pid) => pid as i64,
        None => -EPERM,
    }
}

unsafe fn sys_tkill(tid: u64, sig: u64) -> i64 {
    signal_thread(None, tid, sig)
}

unsafe fn sys_tgkill(tgid: u64, tid: u64, sig: u64) -> i64 {
    signal_thread(Some(tgid), tid, sig)
}

/// Deliver a thread-directed signal.  Signals with a fatal or stop default
/// disposition, SIGKILL/SIGSTOP and SIGCONT affect the whole thread group,
/// as on Linux; handled or ignored signals stay pending on the target task.
unsafe fn signal_thread(tgid: Option<u64>, tid: u64, sig: u64) -> i64 {
    use canq_common::signal::{default_action, DefaultAction, SIGCONT, SIGKILL, SIGSTOP};
    if sig > 64 {
        return -EINVAL;
    }
    if tid == 0 {
        return -EINVAL;
    }
    let Some(pid) = crate::task::pid_for_tid(tid) else {
        return -ESRCH;
    };
    if let Some(tgid) = tgid {
        if pid != tgid {
            return -ESRCH;
        }
    }
    if sig == 0 {
        return 0;
    }
    let action = crate::proc::sigaction(pid, sig);
    let process_wide = sig as u32 == SIGKILL
        || sig as u32 == SIGSTOP
        || sig as u32 == SIGCONT
        || (action.handler == SIG_DFL
            && matches!(
                default_action(sig as u32),
                DefaultAction::Terminate | DefaultAction::Stop
            ));
    if process_wide {
        return if crate::proc::signal(pid, sig) {
            0
        } else {
            -ESRCH
        };
    }
    if crate::task::queue_thread_signal(tid, sig) {
        0
    } else {
        -ESRCH
    }
}

fn write_frame_u64(base: u64, offset: u64, value: u64) -> bool {
    unsafe { crate::mm::write_user_bytes(base + offset, &value.to_ne_bytes()) }
}

/// Park the current task until SIGCONT (or terminate it on SIGKILL).
unsafe fn park_until_continued(pid: u64) {
    use canq_common::signal::SIGKILL;
    loop {
        if !crate::proc::is_stopped(pid) {
            return;
        }
        if crate::proc::pending_contains(pid, SIGKILL as u64) {
            crate::task::exit_current_signal(SIGKILL as u64);
        }
        let epoch = crate::task::wait_epoch();
        crate::task::block_current_wait(epoch, 0);
    }
}

fn context_from_syscall(frame: &SyscallFrame) -> UserContext {
    UserContext {
        r15: frame.r15,
        r14: frame.r14,
        r13: frame.r13,
        r12: frame.r12,
        r11: frame.r11,
        r10: frame.r10,
        r9: frame.r9,
        r8: frame.r8,
        rbx: frame.rbx,
        rbp: frame.rbp,
        rdi: frame.rdi,
        rsi: frame.rsi,
        rdx: frame.rdx,
        rcx: frame.rcx,
        rax: frame.rax,
        rip: frame.user_rip,
        rflags: frame.user_rflags,
        rsp: frame.user_rsp,
    }
}

fn apply_syscall_context(frame: &mut SyscallFrame, ctx: &UserContext) {
    frame.r15 = ctx.r15;
    frame.r14 = ctx.r14;
    frame.r13 = ctx.r13;
    frame.r12 = ctx.r12;
    frame.r11 = ctx.r11;
    frame.r10 = ctx.r10;
    frame.r9 = ctx.r9;
    frame.r8 = ctx.r8;
    frame.rbx = ctx.rbx;
    frame.rbp = ctx.rbp;
    frame.rdi = ctx.rdi;
    frame.rsi = ctx.rsi;
    frame.rdx = ctx.rdx;
    frame.rcx = ctx.rcx;
    frame.rax = ctx.rax;
    frame.user_rip = ctx.rip;
    frame.user_rflags = ctx.rflags;
    frame.user_rsp = ctx.rsp;
}

/// Build a register snapshot from the ISR stack.  `base` points at the
/// saved `r15` slot; the iret frame follows the vector/error words.
unsafe fn context_from_interrupt(base: *mut u64) -> UserContext {
    let get = |slot: usize| unsafe { *base.add(slot) };
    UserContext {
        r15: get(0),
        r14: get(1),
        r13: get(2),
        r12: get(3),
        r11: get(4),
        r10: get(5),
        r9: get(6),
        r8: get(7),
        rbx: get(13),
        rbp: get(8),
        rdi: get(9),
        rsi: get(10),
        rdx: get(11),
        rcx: get(12),
        rax: get(14),
        rip: get(17),
        rflags: get(19),
        rsp: get(20),
    }
}

unsafe fn apply_interrupt_context(base: *mut u64, ctx: &UserContext) {
    let put = |slot: usize, value: u64| unsafe {
        *base.add(slot) = value;
    };
    put(0, ctx.r15);
    put(1, ctx.r14);
    put(2, ctx.r13);
    put(3, ctx.r12);
    put(4, ctx.r11);
    put(5, ctx.r10);
    put(6, ctx.r9);
    put(7, ctx.r8);
    put(13, ctx.rbx);
    put(8, ctx.rbp);
    put(9, ctx.rdi);
    put(10, ctx.rsi);
    put(11, ctx.rdx);
    put(12, ctx.rcx);
    put(14, ctx.rax);
    put(17, ctx.rip);
    put(19, ctx.rflags);
    put(20, ctx.rsp);
}

/// Install one signal handler frame below the interrupted user stack.
unsafe fn setup_signal_frame(
    ctx: &mut UserContext,
    sig: u64,
    action: crate::proc::SigAction,
    blocked: u64,
    siginfo: &[u8; 128],
) {
    // The x86-64 ABI promises signal handlers leave the 128-byte red
    // zone below the interrupted RSP intact, so start the frame below it.
    let stack = ctx.rsp.wrapping_sub(128);
    let frame_base = (stack.wrapping_sub(560) & !15).wrapping_sub(8);
    let context = frame_base + 8;
    let info = context + 424;

    let mut ucontext = [0u8; 424];
    let m = UC_MCONTEXT as usize;
    let mut put = |offset: u64, value: u64| {
        ucontext[m + offset as usize..m + offset as usize + 8]
            .copy_from_slice(&value.to_ne_bytes());
    };
    put(0, ctx.r8);
    put(8, ctx.r9);
    put(16, ctx.r10);
    put(24, ctx.r11);
    put(32, ctx.r12);
    put(40, ctx.r13);
    put(48, ctx.r14);
    put(56, ctx.r15);
    put(64, ctx.rdi);
    put(72, ctx.rsi);
    put(80, ctx.rbp);
    put(88, ctx.rbx);
    put(96, ctx.rdx);
    put(104, ctx.rax);
    put(112, ctx.rcx);
    put(120, ctx.rsp);
    put(128, ctx.rip);
    put(136, ctx.rflags);
    ucontext[UC_SIGMASK as usize..UC_SIGMASK as usize + 8]
        .copy_from_slice(&(blocked | action.mask | (1u64 << (sig - 1))).to_ne_bytes());

    if !write_frame_u64(frame_base, 0, action.restorer)
        || !crate::mm::write_user_bytes(context, &ucontext)
        || !crate::mm::write_user_bytes(info, siginfo)
    {
        crate::task::exit_current_signal(sig);
    }

    ctx.rip = action.handler;
    ctx.rsp = frame_base;
    ctx.rdi = sig;
    ctx.rsi = info;
    ctx.rdx = context;
    ctx.rax = 0;
    crate::task::set_current_blocked(blocked | action.mask | (1u64 << (sig - 1)));
}

pub unsafe fn deliver_pending_context(ctx: &mut UserContext) -> bool {
    use canq_common::signal::{default_action, DefaultAction, SIGKILL, SIGSTOP};

    let pid = crate::task::current_pid();
    if pid == 0 {
        return false;
    }
    for _ in 0..8 {
        if crate::proc::is_stopped(pid) {
            park_until_continued(pid);
        }
        let blocked = crate::task::current_blocked();
        let Some(sig) =
            crate::proc::take_pending(pid, crate::task::current_tid(), blocked)
        else {
            return false;
        };
        if sig as u32 == SIGKILL {
            crate::task::exit_current_signal(SIGKILL as u64);
        }
        let action = crate::proc::sigaction(pid, sig);
        // SIGSTOP cannot be caught or ignored; every other stop signal only
        // stops the process under its default disposition.
        if sig as u32 == SIGSTOP {
            crate::proc::stop_process(pid, sig);
            park_until_continued(pid);
            continue;
        }
        if action.handler == SIG_IGN {
            continue;
        }
        if action.handler == SIG_DFL {
            match default_action(sig as u32) {
                DefaultAction::Ignore | DefaultAction::Continue => continue,
                DefaultAction::Stop => {
                    crate::proc::stop_process(pid, sig);
                    park_until_continued(pid);
                    continue;
                }
                DefaultAction::Terminate => crate::task::exit_current_signal(sig),
            }
        }

        let mut siginfo = [0u8; 128];
        siginfo[0..4].copy_from_slice(&(sig as i32).to_ne_bytes());
        siginfo[8..12].copy_from_slice(&0i32.to_ne_bytes());
        setup_signal_frame(ctx, sig, action, blocked, &siginfo);
        return true;
    }
    false
}

unsafe fn deliver_pending(frame: &mut SyscallFrame) {
    let mut ctx = context_from_syscall(frame);
    if deliver_pending_context(&mut ctx) {
        apply_syscall_context(frame, &ctx);
    }
}

/// Deliver pending signals when returning from an interrupt to user mode.
pub unsafe fn deliver_interrupt_pending(base: *mut u64) {
    let mut ctx = context_from_interrupt(base);
    if deliver_pending_context(&mut ctx) {
        apply_interrupt_context(base, &ctx);
    }
}

/// Deliver SIGSEGV/SIGBUS to an installed user handler.  Returns false when
/// the disposition is default/ignored and the caller should terminate.
pub unsafe fn deliver_fault_signal(
    base: *mut u64,
    sig: u64,
    addr: u64,
    code: i32,
) -> bool {
    let pid = crate::task::current_pid();
    if pid == 0 {
        return false;
    }
    let action = crate::proc::sigaction(pid, sig);
    if action.handler <= SIG_IGN {
        return false;
    }
    let mut siginfo = [0u8; 128];
    siginfo[0..4].copy_from_slice(&(sig as i32).to_ne_bytes());
    siginfo[8..12].copy_from_slice(&code.to_ne_bytes());
    siginfo[16..24].copy_from_slice(&addr.to_ne_bytes());
    let blocked = crate::task::current_blocked();
    let mut ctx = context_from_interrupt(base);
    setup_signal_frame(&mut ctx, sig, action, blocked, &siginfo);
    apply_interrupt_context(base, &ctx);
    true
}

static DESKTOP_MODE: AtomicBool = AtomicBool::new(false);

static NEXT_TID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0x10000);

#[derive(Clone, Copy)]
struct FutexWaiter {
    used: bool,
    root: u64,
    va: u64,
    task: u64,
    bitset: u32,
}

impl FutexWaiter {
    const EMPTY: Self = Self {
        used: false,
        root: 0,
        va: 0,
        task: 0,
        bitset: 0,
    };
}

const MAX_FUTEX_WAITERS: usize = 64;
static FUTEX_WAITERS: crate::sync::SyncUnsafeCell<[FutexWaiter; MAX_FUTEX_WAITERS]> =
    crate::sync::SyncUnsafeCell::new([FutexWaiter::EMPTY; MAX_FUTEX_WAITERS]);
static FUTEX_LOCK: crate::sync::IrqSpinLock<()> = crate::sync::IrqSpinLock::new(());

pub unsafe fn futex_task_exit(task: u64) {
    if task == 0 {
        return;
    }
    let _guard = FUTEX_LOCK.lock();
    let waiters = unsafe { &mut *FUTEX_WAITERS.get() };
    for waiter in waiters.iter_mut() {
        if waiter.used && waiter.task == task {
            waiter.used = false;
        }
    }
}

/// Remove this task's entry for `(root, va)`, reporting whether it was still
/// present.  A missing entry means a waker claimed the wake first.
unsafe fn futex_take(task: u64, root: u64, va: u64) -> bool {
    let _guard = FUTEX_LOCK.lock();
    let waiters = unsafe { &mut *FUTEX_WAITERS.get() };
    for waiter in waiters.iter_mut() {
        if waiter.used && waiter.task == task && waiter.root == root && waiter.va == va {
            waiter.used = false;
            return true;
        }
    }
    false
}

/// Remove the current task's futex entry after the post-registration value
/// recheck.  The futex table is the only state touched here; in particular
/// this must not take `MM_LOCK` (see `specs/MmFutexTlb.tla`).
unsafe fn futex_deregister(task: u64, root: u64, va: u64) {
    let _ = futex_take(task, root, va);
}

unsafe fn futex_registered(task: u64, root: u64, va: u64) -> bool {
    let _guard = FUTEX_LOCK.lock();
    let waiters = unsafe { &*FUTEX_WAITERS.get() };
    waiters
        .iter()
        .any(|waiter| waiter.used && waiter.task == task && waiter.root == root && waiter.va == va)
}

unsafe fn sys_clone(frame: &SyscallFrame) -> i64 {
    let flags = frame.rdi;
    let child_stack = frame.rsi;
    let parent_tid = frame.rdx;
    let child_tid = frame.r10;
    let tls = frame.r8;

    let pid = crate::task::current_pid();
    if pid == 0 {
        return -EINVAL;
    }
    if flags & CLONE_THREAD == 0 {
        // musl's posix_spawn uses clone(CLONE_VM|CLONE_VFORK|SIGCHLD).
        // The child immediately execs, so a plain address-space fork
        // provides the required semantics without a vfork fast path.
        let base = flags & !0x11;
        if base == 0 {
            return sys_fork(frame);
        }
        if base == CLONE_VM | CLONE_VFORK && child_stack != 0 {
            return fork_common(frame, child_stack);
        }
        return -EINVAL;
    }
    if flags & (CLONE_VM | CLONE_SIGHAND) != (CLONE_VM | CLONE_SIGHAND) {
        crate::println!("canq-x86: clone flags pid={pid} {flags:#x}");
        return -EINVAL;
    }
    if child_stack == 0 {
        return -EINVAL;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return -EINVAL;
    }
    if !crate::proc::thread_create(pid) {
        crate::println!("canq-x86: clone thread_create failed pid={pid}");
        return -EAGAIN;
    }

    let tid = NEXT_TID.fetch_add(1, Ordering::Relaxed);
    let context = frame.clone_context(child_stack);
    let fs_base = if flags & CLONE_SETTLS != 0 {
        tls
    } else {
        crate::task::current_fs_base()
    };
    let clear = if flags & CLONE_CHILD_CLEARTID != 0 {
        child_tid
    } else {
        0
    };
    crate::task::save_current_fpu();
    crate::task::spawn_thread_user_on(
        this_cpu(),
        context,
        (*aspace).root,
        aspace,
        pid,
        tid,
        fs_base,
        clear,
    );

    if flags & CLONE_PARENT_SETTID != 0 && parent_tid != 0 {
        if !crate::mm::write_user_bytes(parent_tid, &(tid as u32).to_ne_bytes()) {
            return -EFAULT;
        }
    }
    if flags & CLONE_CHILD_SETTID != 0 && child_tid != 0 {
        if !crate::mm::write_user_bytes(child_tid, &(tid as u32).to_ne_bytes()) {
            return -EFAULT;
        }
    }
    tid as i64
}

fn pi_key_private(root: u64, va: u64) -> PiKey {
    PiKey::private(root, va)
}

fn pi_key_shared(root: u64, va: u64, page: u64, off: u64) -> PiKey {
    PiKey::shared(root, va, page, off)
}

/// One futex key plus its turnstile.  The table maps user-visible futexes to
/// turnstiles; owner and waiter state live in the turnstile itself, not in a
/// separate waiter pool.
type PiTableX = PiTable<crate::turnstile::Turnstile, MAX_PI_FUTEX>;

static PI_FUTEX: crate::sync::SyncUnsafeCell<PiTableX> =
    crate::sync::SyncUnsafeCell::new(PiTable::new());
static PI_LOCK: crate::sync::IrqSpinLock<()> = crate::sync::IrqSpinLock::new(());
static PI_TICKET: AtomicU64 = AtomicU64::new(1);

unsafe fn pi_find_key_locked(key: PiKey) -> Option<usize> {
    (*PI_FUTEX.get()).find(key)
}

unsafe fn pi_find_locked(root: u64, va: u64) -> Option<usize> {
    pi_find_key_locked(pi_key_private(root, va))
}

unsafe fn pi_waiter_count(entry: &PiEntry<crate::turnstile::Turnstile>) -> usize {
    entry.turnstile.count()
}

unsafe fn pi_find_waiter_task_locked(
    entry: &PiEntry<crate::turnstile::Turnstile>,
    task: u64,
) -> Option<u16> {
    let index = crate::task::index_for_tid(task)?;
    entry.turnstile.contains(index).then_some(index as u16)
}

/// Highest-priority waiter, FIFO on equal priority.  The turnstile holds the
/// intrusive task list; this wrapper keeps the PI code readable.
unsafe fn pi_best_waiter(entry: &PiEntry<crate::turnstile::Turnstile>) -> Option<u16> {
    entry.turnstile.best().map(|index| index as u16)
}

/// Recompute one task's effective priority and propagate a boost through an
/// owner that is itself waiting on another PI turnstile.
unsafe fn pi_recompute_chain_locked(tid: u32) {
    let mut seen = canq_common::futex::Visited::<u32, { crate::task::MAX_TASKS }>::new();
    let mut current = tid;
    loop {
        if current == 0 || !seen.insert(current) {
            break;
        }
        let index = crate::task::index_for_tid(current as u64);
        let mut best = 0u8;
        if let Some(index) = index {
            let table = &*PI_FUTEX.get();
            for entry in table.iter() {
                if entry.used && entry.turnstile.owner() == Some(index) {
                    let prio = entry.turnstile.max_priority();
                    if prio > best {
                        best = prio;
                    }
                }
            }
        }
        let base = crate::task::base_priority(current as u64).unwrap_or(crate::task::PRIO_LOW);
        crate::task::set_effective_priority(current as u64, core::cmp::max(base, best));

        let Some(index) = index else {
            break;
        };
        let turnstile = crate::task::pi_waiting(index);
        if turnstile.is_null() {
            break;
        }
        // A task clears `pi_waiting` when it leaves a turnstile, but validate
        // the pointer before dereferencing it: a stale link must never take
        // down a scheduling path.
        let base = PI_FUTEX.get() as usize;
        let end = base + core::mem::size_of::<PiTableX>();
        let ptr = turnstile as usize;
        if ptr < base || ptr >= end {
            break;
        }
        let Some(owner) = (*turnstile).owner() else {
            break;
        };
        let Some(owner_tid) = crate::task::tid_for_index(owner) else {
            break;
        };
        if owner_tid as u32 == current {
            break;
        }
        current = owner_tid as u32;
    }
}

/// Move the owner's effective priority to the highest waiter priority on any
/// PI turnstile it owns, clamped to its base priority, and propagate through a
/// chain of blocked owners.  Lock order is PI_LOCK -> SCHED_LOCK; no
/// scheduler path takes PI_LOCK.
unsafe fn pi_recompute_locked(tid: u32) {
    pi_recompute_chain_locked(tid);
}

unsafe fn pi_recompute(tid: u32) {
    let _guard = PI_LOCK.lock();
    pi_recompute_locked(tid);
}

/// Clean up a task that is exiting: remove it from every PI turnstile and
/// transfer or mark dead every PI futex it owned.  User memory is touched
/// only after PI_LOCK is dropped, preserving the MM-lock ordering.
///
/// Drop every private PI entry belonging to a page-table root.  Called
/// before exec replaces the root; waiters cannot survive a single-threaded
/// exec, so their entries are freed without touching user memory.
pub unsafe fn pi_forget_root(root: u64) {
    let _guard = PI_LOCK.lock();
    (*PI_FUTEX.get()).forget_private_root(root);
}

pub unsafe fn pi_task_exit(tid: u32) {
    if tid == 0 {
        return;
    }
    let mut handoffs = [(0u64, 0u32, 0u64); MAX_PI_FUTEX]; // (va, new_word, task)
    let mut handoff_count = 0usize;
    let mut owners = [0u32; MAX_PI_FUTEX * 2];
    let mut owner_count = 0usize;
    let task_index = crate::task::index_for_tid(tid as u64);

    {
        let _guard = PI_LOCK.lock();
        let table = &mut *PI_FUTEX.get();
        for index in 0..MAX_PI_FUTEX {
            if !table[index].used {
                continue;
            }
            let removed = match task_index {
                Some(task) => table[index].turnstile.remove(task),
                None => false,
            };
            if removed {
                let owner = table[index].owner_tid;
                if owner != 0 && !owners[..owner_count].contains(&owner) {
                    if owner_count < owners.len() {
                        owners[owner_count] = owner;
                        owner_count += 1;
                    }
                }
            }
            if table[index].owner_tid == tid {
                let uaddr = table[index].va;
                let next_index = pi_best_waiter(&table[index]);
                if let Some(next_index) = next_index {
                    let next_tid = crate::task::tid_for_index(next_index as usize)
                        .unwrap_or(0) as u32;
                    let next_task = crate::task::id_for_index(next_index as usize).unwrap_or(0);
                    let _ = table[index].turnstile.remove(next_index as usize);
                    table[index].owner_tid = next_tid;
                    table[index].turnstile.set_owner(Some(next_index as usize));
                    let remaining = pi_waiter_count(&table[index]);
                    let new_word = (next_tid & FUTEX_TID_MASK)
                        | FUTEX_OWNER_DIED
                        | if remaining != 0 { FUTEX_WAITERS_BIT } else { 0 };
                    if handoff_count < handoffs.len() {
                        handoffs[handoff_count] = (uaddr, new_word, next_task);
                        handoff_count += 1;
                    }
                    if !owners[..owner_count].contains(&next_tid) {
                        if owner_count < owners.len() {
                            owners[owner_count] = next_tid;
                            owner_count += 1;
                        }
                    }
                } else {
                    table[index].owner_tid = 0;
                    table[index].turnstile.set_owner(None);
                    if handoff_count < handoffs.len() {
                        handoffs[handoff_count] = (uaddr, FUTEX_OWNER_DIED, 0);
                        handoff_count += 1;
                    }
                    if pi_waiter_count(&table[index]) == 0 {
                        table[index].used = false;
                    }
                }
            }
        }
    }

    // The old owner is gone.  Mark the user word before waking the next
    // owner so its LOCK_PI retry observes OWNER_DIED rather than a stale tid.
    let mut bytes = [0u8; 4];
    for &(uaddr, new_word, next_task) in &handoffs[..handoff_count] {
        if uaddr != 0 && crate::mm::read_user_bytes(uaddr, &mut bytes) {
            let word = u32::from_ne_bytes(bytes);
            if word & FUTEX_TID_MASK == tid {
                let _ = crate::mm::user_cmpxchg_u32(uaddr, word, new_word);
            }
        }
        if next_task != 0 {
            crate::task::wake_task(next_task);
        }
    }
    for &owner in &owners[..owner_count] {
        pi_recompute(owner);
    }
}

unsafe fn pi_deregister(key: PiKey, task: u64) -> bool {
    let _guard = PI_LOCK.lock();
    let table = &mut *PI_FUTEX.get();
    let Some(index) = pi_find_key_locked(key) else {
        return false;
    };
    let owner = table[index].owner_tid;
    let waiter_index = pi_find_waiter_task_locked(&table[index], task);
    let removed = waiter_index
        .map(|waiter_index| table[index].turnstile.remove(waiter_index as usize))
        .unwrap_or(false);
    if removed && owner != 0 {
        pi_recompute_locked(owner);
    }
    if removed && owner == 0 && pi_waiter_count(&table[index]) == 0 {
        table[index].used = false;
    }
    removed
}

/// Linux `FUTEX_LOCK_PI` / `FUTEX_TRYLOCK_PI`.  The user word is accessed
/// outside PI_LOCK so a TLB shootdown can never wait on a PI-lock holder.
/// `deadline` is an absolute PIT tick for LOCK_PI2; `None` waits forever.
unsafe fn futex_lock_pi(
    uaddr: u64,
    try_only: bool,
    shared: bool,
    deadline: Option<u64>,
) -> i64 {
    let aspace = crate::mm::current();
    if aspace.is_null() || uaddr & 3 != 0 {
        return -EINVAL;
    }
    let root = (*aspace).root;
    let key = if shared {
        let Some((page, off)) = crate::mm::user_page_identity(uaddr) else {
            return -EFAULT;
        };
        pi_key_shared(root, uaddr, page, off)
    } else {
        pi_key_private(root, uaddr)
    };
    let tid = crate::task::current_tid() as u32;
    if tid == 0 {
        return -EINVAL;
    }
    let task = crate::task::current_task_id();
    let task_index = crate::task::current_task_index();

    'retry: loop {
        let mut bytes = [0u8; 4];
        if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
            return -EFAULT;
        }
        let word = u32::from_ne_bytes(bytes);
        let owner = word & FUTEX_TID_MASK;
        let owner_died = word & FUTEX_OWNER_DIED != 0;

        if owner == tid {
            return -EDEADLK;
        }

        // Unlocked (or owner-dead) word.  The table may still hold waiters
        // from the previous owner, so preserve/set FUTEX_WAITERS_BIT and repair
        // the table owner after the word CAS succeeds.
        if owner == 0 {
            let mut waiters = 0usize;
            {
                let _guard = PI_LOCK.lock();
                let table = &*PI_FUTEX.get();
                if let Some(index) = pi_find_key_locked(key) {
                    waiters = pi_waiter_count(&table[index]);
                }
            }
            let new_word =
                tid | if waiters != 0 { FUTEX_WAITERS_BIT } else { 0 };
            match crate::mm::user_cmpxchg_u32(uaddr, word, new_word) {
                Ok(old) if old == word => {
                    {
                        let _guard = PI_LOCK.lock();
                        let table = &mut *PI_FUTEX.get();
                        if let Some(index) = pi_find_key_locked(key) {
                            table[index].owner_tid = tid;
                            table[index].va = uaddr;
                            table[index].turnstile.set_owner(Some(task_index));
                            pi_recompute_locked(tid);
                        }
                    }
                    return if owner_died { -EOWNERDEAD } else { 0 };
                }
                Ok(_) => {
                    if try_only {
                        return -EAGAIN;
                    }
                    continue 'retry;
                }
                Err(_) => return -EFAULT,
            }
        }

        // The owner tid is not a live task.  Repair the table before taking
        // the word so later waiters see the same owner, and report the death
        // to the caller as EOWNERDEAD.
        if crate::task::base_priority(owner as u64).is_none() {
            let mut waiters = 0usize;
            {
                let _guard = PI_LOCK.lock();
                let table = &mut *PI_FUTEX.get();
                if let Some(index) = pi_find_key_locked(key) {
                    waiters = pi_waiter_count(&table[index]);
                    table[index].owner_tid = tid;
                    table[index].va = uaddr;
                    table[index].turnstile.set_owner(Some(task_index));
                    pi_recompute_locked(tid);
                }
            }
            let new_word = tid
                | FUTEX_OWNER_DIED
                | if waiters != 0 { FUTEX_WAITERS_BIT } else { 0 };
            match crate::mm::user_cmpxchg_u32(uaddr, word, new_word) {
                Ok(old) if old == word => return -EOWNERDEAD,
                Ok(_) => {
                    if try_only {
                        return -EAGAIN;
                    }
                    continue 'retry;
                }
                Err(_) => return -EFAULT,
            }
        }

        if try_only {
            return -EAGAIN;
        }
        if let Some(deadline) = deadline {
            if crate::apic::pit_ticks() >= deadline {
                return -ETIMEDOUT;
            }
        }

        let seq = crate::task::current_wake_seq();
        let ticket = PI_TICKET.fetch_add(1, Ordering::AcqRel);
        {
            let _guard = PI_LOCK.lock();
            let table = &mut *PI_FUTEX.get();
            // The user word is authoritative; refresh the table owner in case
            // a failed dead-owner repair or handoff left it stale.
            let index = match table.get_or_create(
                key,
                uaddr,
                crate::task::index_for_tid(owner as u64),
                owner,
                false,
            ) {
                Some(index) => index,
                None => return -ENOMEM,
            };
            crate::task::set_pi_ticket(task_index, ticket);
            table[index].turnstile.enqueue(task_index);
            pi_recompute_locked(owner);
        }

        // Publish contention.  The owner's userspace fast path only enters
        // the kernel when FUTEX_WAITERS_BIT is set.  If the owner changes before
        // the bit is set, drop the waiter and retry from the word.
        let mut retry = false;
        loop {
            if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
                pi_deregister(key, task);
                return -EFAULT;
            }
            let current = u32::from_ne_bytes(bytes);
            let current_owner = current & FUTEX_TID_MASK;
            if current_owner == tid {
                pi_deregister(key, task);
                return if current & FUTEX_OWNER_DIED != 0 {
                    -EOWNERDEAD
                } else {
                    0
                };
            }
            if current_owner != owner {
                pi_deregister(key, task);
                retry = true;
                break;
            }
            if current & FUTEX_WAITERS_BIT != 0 {
                break;
            }
            match crate::mm::user_cmpxchg_u32(uaddr, current, current | FUTEX_WAITERS_BIT) {
                Ok(old) if old == current => break,
                Ok(_) => continue,
                Err(_) => {
                    pi_deregister(key, task);
                    return -EFAULT;
                }
            }
        }
        if retry {
            continue 'retry;
        }

        // Revalidate before blocking.  UNLOCK_PI may have handed ownership to
        // us, or to somebody else, after the waiter was registered.
        if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
            pi_deregister(key, task);
            return -EFAULT;
        }
        let before = u32::from_ne_bytes(bytes);
        if before & FUTEX_TID_MASK == tid {
            pi_deregister(key, task);
            return if before & FUTEX_OWNER_DIED != 0 {
                -EOWNERDEAD
            } else {
                0
            };
        }
        if before & FUTEX_TID_MASK != owner {
            pi_deregister(key, task);
            continue 'retry;
        }

        match deadline {
            None => crate::task::block_current_wake_seq(seq),
            Some(deadline) => {
                let _ = crate::task::block_current_futex(seq, deadline);
            }
        }

        if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
            pi_deregister(key, task);
            return -EFAULT;
        }
        let after = u32::from_ne_bytes(bytes);
        if after & FUTEX_TID_MASK == tid {
            pi_deregister(key, task);
            return if after & FUTEX_OWNER_DIED != 0 {
                -EOWNERDEAD
            } else {
                0
            };
        }
        if let Some(deadline) = deadline {
            if crate::apic::pit_ticks() >= deadline {
                return pi_timeout_abort(key, task_index, tid, uaddr);
            }
        }
        pi_deregister(key, task);
        // Spurious wake, or another waiter was handed the futex.
    }
}

/// Wait briefly for a completed handoff to publish our TID.  Returns
/// `Some(0/-EOWNERDEAD)` once the word names us, or `None` when the caller
/// should re-check from the top.
unsafe fn pi_wait_owned(uaddr: u64, tid: u32) -> Option<i64> {
    for _ in 0..1024 {
        let mut bytes = [0u8; 4];
        if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
            return Some(-EFAULT);
        }
        let word = u32::from_ne_bytes(bytes);
        if word & FUTEX_TID_MASK == tid {
            return Some(if word & FUTEX_OWNER_DIED != 0 {
                -EOWNERDEAD
            } else {
                0
            });
        }
        crate::task::yield_now();
    }
    None
}

/// A reserved waiter owns the mutex even if the unlocker has not written the
/// word yet.  Claim it ourselves so the unlocker observes that the handoff
/// completed instead of assigning the lock to a task that timed out.
unsafe fn pi_claim_handoff(uaddr: u64, tid: u32) -> i64 {
    for _ in 0..1024 {
        let mut bytes = [0u8; 4];
        if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
            return -EFAULT;
        }
        let word = u32::from_ne_bytes(bytes);
        if word & FUTEX_TID_MASK == tid {
            return if word & FUTEX_OWNER_DIED != 0 {
                -EOWNERDEAD
            } else {
                0
            };
        }
        let new_word = tid | (word & FUTEX_WAITERS_BIT);
        match crate::mm::user_cmpxchg_u32(uaddr, word, new_word) {
            Ok(old) if old == word => return 0,
            Ok(_) => continue,
            Err(_) => return -EFAULT,
        }
    }
    // The unlocker's CAS is in flight; ownership is already ours.
    0
}

/// End a timed-out PI wait, returning the syscall result.
unsafe fn pi_timeout_abort(
    key: PiKey,
    task_index: usize,
    tid: u32,
    uaddr: u64,
) -> i64 {
    {
        let _guard = PI_LOCK.lock();
        let table = &mut *PI_FUTEX.get();
        let Some(index) = pi_find_key_locked(key) else {
            return -ETIMEDOUT;
        };
        if table[index].handoff_tid == tid {
            table[index].handoff_tid = 0;
            table[index].owner_tid = tid;
            let _ = table[index].turnstile.remove(task_index);
            table[index].turnstile.set_owner(Some(task_index));
            pi_recompute_locked(tid);
        } else if table[index].turnstile.remove(task_index) {
            let owner = table[index].owner_tid;
            if owner != 0 {
                pi_recompute_locked(owner);
            }
            return -ETIMEDOUT;
        }
        // Otherwise UNLOCK_PI already popped us; the word follows.
    }
    match pi_wait_owned(uaddr, tid) {
        Some(result) => result,
        None => pi_claim_handoff(uaddr, tid),
    }
}

/// Linux `FUTEX_UNLOCK_PI`: hand ownership to the highest-priority waiter
/// and transfer the remaining donations to it.  The user word is written
/// outside PI_LOCK for the same MM-lock ordering reason as LOCK_PI.
unsafe fn futex_unlock_pi(uaddr: u64, shared: bool) -> i64 {
    let aspace = crate::mm::current();
    if aspace.is_null() || uaddr & 3 != 0 {
        return -EINVAL;
    }
    let root = (*aspace).root;
    let key = if shared {
        let Some((page, off)) = crate::mm::user_page_identity(uaddr) else {
            return -EFAULT;
        };
        pi_key_shared(root, uaddr, page, off)
    } else {
        pi_key_private(root, uaddr)
    };
    let tid = crate::task::current_tid() as u32;
    if tid == 0 {
        return -EINVAL;
    }

    loop {
        let mut bytes = [0u8; 4];
        if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
            return -EFAULT;
        }
        let word = u32::from_ne_bytes(bytes);
        if word & FUTEX_TID_MASK != tid {
            return -EPERM;
        }

        let mut target_tid = 0u32;
        let mut target_task = 0u64;
        let mut target_index = None;
        let mut remaining = 0usize;
        {
            let _guard = PI_LOCK.lock();
            let table = &mut *PI_FUTEX.get();
            if let Some(index) = pi_find_key_locked(key) {
                let count = pi_waiter_count(&table[index]);
                if let Some(waiter_index) = pi_best_waiter(&table[index]) {
                    let waiter_index = waiter_index as usize;
                    target_tid = crate::task::tid_for_index(waiter_index)
                        .unwrap_or(0) as u32;
                    target_task = crate::task::id_for_index(waiter_index).unwrap_or(0);
                    target_index = Some(waiter_index);
                    remaining = count.saturating_sub(1);
                }
                // Reserve the target before the word write.  A timed-out
                // waiter observes this after taking PI_LOCK and claims the
                // word instead of returning ETIMEDOUT; see PiTimeout.tla.
                table[index].handoff_tid = target_tid;
            }
        }
        let new_word = if target_tid != 0 {
            target_tid | if remaining != 0 { FUTEX_WAITERS_BIT } else { 0 }
        } else {
            0
        };

        match crate::mm::user_cmpxchg_u32(uaddr, word, new_word) {
            Ok(old) if old == word => {
                {
                    let _guard = PI_LOCK.lock();
                    let table = &mut *PI_FUTEX.get();
                    if let Some(index) = pi_find_key_locked(key) {
                        if let Some(waiter_index) = target_index {
                            let _ = table[index].turnstile.remove(waiter_index);
                            table[index].owner_tid = target_tid;
                            table[index].turnstile.set_owner(Some(waiter_index));
                            table[index].va = uaddr;
                        } else {
                            table[index].owner_tid = 0;
                            table[index].turnstile.set_owner(None);
                            if pi_waiter_count(&table[index]) == 0 {
                                table[index].used = false;
                            }
                        }
                        table[index].handoff_tid = 0;
                    }
                }
                pi_recompute(tid);
                if target_tid != 0 {
                    pi_recompute(target_tid);
                    crate::task::wake_task(target_task);
                    crate::task::preempt_if_higher();
                }
                return 0;
            }
            Ok(current) => {
                // A reserved waiter may have claimed the word itself while
                // the unlocker was outside PI_LOCK.  Its TID in the word
                // completes the handoff; treat it as success.
                if target_tid != 0 && current & FUTEX_TID_MASK == target_tid {
                    {
                        let _guard = PI_LOCK.lock();
                        let table = &mut *PI_FUTEX.get();
                        if let Some(index) = pi_find_key_locked(key) {
                            if let Some(waiter_index) = target_index {
                                let _ = table[index].turnstile.remove(waiter_index);
                                table[index].owner_tid = target_tid;
                                table[index].turnstile.set_owner(Some(waiter_index));
                            }
                            table[index].handoff_tid = 0;
                        }
                    }
                    pi_recompute(tid);
                    pi_recompute(target_tid);
                    crate::task::wake_task(target_task);
                    crate::task::preempt_if_higher();
                    return 0;
                }
                let _guard = PI_LOCK.lock();
                let table = &mut *PI_FUTEX.get();
                if let Some(index) = pi_find_key_locked(key) {
                    table[index].handoff_tid = 0;
                }
                continue;
            }
            Err(_) => {
                let _guard = PI_LOCK.lock();
                let table = &mut *PI_FUTEX.get();
                if let Some(index) = pi_find_key_locked(key) {
                    table[index].handoff_tid = 0;
                }
                return -EFAULT;
            }
        }
    }
}

/// Simplified `FUTEX_CMP_REQUEUE_PI`: move one normal-futex waiter onto a PI
/// mutex.  The waiter performs the actual PI lock after it runs, so the
/// kernel never has to build a second queue under FUTEX_LOCK.
unsafe fn futex_cmp_requeue_pi(
    uaddr: u64,
    _val: u64,
    nr_requeue: u64,
    uaddr2: u64,
    val3: u64,
) -> i64 {
    if uaddr2 & 3 != 0 || nr_requeue == 0 {
        return -EINVAL;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return -EINVAL;
    }
    let root = (*aspace).root;
    let mut bytes = [0u8; 4];
    if !crate::mm::read_user_bytes(uaddr2, &mut bytes) {
        return -EFAULT;
    }
    if u32::from_ne_bytes(bytes) != val3 as u32 {
        return -EAGAIN;
    }

    let mut task = 0u64;
    {
        let _guard = FUTEX_LOCK.lock();
        let waiters = unsafe { &mut *FUTEX_WAITERS.get() };
        for waiter in waiters.iter_mut() {
            if waiter.used && waiter.root == root && waiter.va == uaddr {
                waiter.used = false;
                task = waiter.task;
                break;
            }
        }
    }
    if task == 0 || !crate::task::set_futex_requeue(task, uaddr2) {
        return 0;
    }
    crate::task::wake_task(task);
    1
}

/// Simplified `FUTEX_WAIT_REQUEUE_PI`: sleep on the condition futex, then
/// acquire the PI mutex named by CMP_REQUEUE_PI when the signal arrives.
unsafe fn futex_wait_requeue_pi(uaddr: u64, val: u64, timeout: u64, uaddr2: u64) -> i64 {
    if uaddr2 & 3 != 0 {
        return -EINVAL;
    }
    if timeout != 0 {
        return -ETIMEDOUT;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return -EINVAL;
    }
    let root = (*aspace).root;
    let mut bytes = [0u8; 4];
    if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
        return -EFAULT;
    }
    if u32::from_ne_bytes(bytes) != val as u32 {
        return -EAGAIN;
    }

    let task = crate::task::current_task_id();
    let seq = crate::task::current_wake_seq();
    let mut full = false;
    {
        let _guard = FUTEX_LOCK.lock();
        let waiters = unsafe { &mut *FUTEX_WAITERS.get() };
        let mut slot = None;
        for (index, waiter) in waiters.iter().enumerate() {
            if !waiter.used {
                slot = Some(index);
                break;
            }
        }
        match slot {
            Some(index) => {
                waiters[index] = FutexWaiter {
                    used: true,
                    root,
                    va: uaddr,
                    task,
                    bitset: FUTEX_BITSET_MATCH_ANY,
                };
            }
            None => full = true,
        }
    }
    if full {
        return -EAGAIN;
    }

    if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
        futex_deregister(task, root, uaddr);
        return -EFAULT;
    }
    if u32::from_ne_bytes(bytes) != val as u32 {
        futex_deregister(task, root, uaddr);
        return -EAGAIN;
    }
    let expected = val as u32;
    if expected & FUTEX_WAITERS_BIT == 0 {
        match crate::mm::user_cmpxchg_u32(
            uaddr,
            expected,
            expected | FUTEX_WAITERS_BIT,
        ) {
            Ok(old) if old == expected => {}
            Ok(_) => {
                futex_deregister(task, root, uaddr);
                return -EAGAIN;
            }
            Err(_) => {
                futex_deregister(task, root, uaddr);
                return -EFAULT;
            }
        }
    }
    crate::task::block_current_wake_seq(seq);

    futex_deregister(task, root, uaddr);
    if let Some(target) = crate::task::take_futex_requeue() {
        return futex_lock_pi(target, false, false, None);
    }
    0
}

/// Move normal-futex waiters from `uaddr` to `uaddr2`, waking up to
/// `wake_max` first.  Matches Linux `FUTEX_REQUEUE` / `FUTEX_CMP_REQUEUE`.
unsafe fn futex_requeue(
    root: u64,
    uaddr: u64,
    uaddr2: u64,
    wake_max: usize,
    requeue_max: usize,
) -> i64 {
    if uaddr2 & 3 != 0 {
        return -EINVAL;
    }
    let mut wake = [0u64; MAX_FUTEX_WAITERS];
    let mut wake_count = 0usize;
    let mut moved = 0usize;
    {
        let _guard = FUTEX_LOCK.lock();
        let waiters = unsafe { &mut *FUTEX_WAITERS.get() };
        for waiter in waiters.iter_mut() {
            if !waiter.used || waiter.root != root || waiter.va != uaddr {
                continue;
            }
            if wake_count < wake_max {
                waiter.used = false;
                wake[wake_count] = waiter.task;
                wake_count += 1;
            } else if moved < requeue_max {
                waiter.va = uaddr2;
                moved += 1;
            } else {
                break;
            }
        }
    }
    for task in &wake[..wake_count] {
        crate::task::wake_task(*task);
    }
    if moved != 0 {
        // Userspace only enters the kernel when WAITERS is visible on the
        // target word.  Do this outside FUTEX_LOCK to preserve the MM-lock
        // ordering documented above.
        for _ in 0..4 {
            let mut bytes = [0u8; 4];
            if !crate::mm::read_user_bytes(uaddr2, &mut bytes) {
                break;
            }
            let word = u32::from_ne_bytes(bytes);
            if word & FUTEX_WAITERS_BIT != 0 {
                break;
            }
            match crate::mm::user_cmpxchg_u32(
                uaddr2,
                word,
                word | FUTEX_WAITERS_BIT,
            ) {
                Ok(old) if old == word => break,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    }
    (wake_count + moved) as i64
}

/// Convert a futex timeout to a PIT deadline.  `FUTEX_WAIT` takes a relative
/// timespec and `FUTEX_WAIT_BITSET` an absolute one.  `None` means no limit.
unsafe fn futex_deadline(timeout: u64, absolute: bool) -> Result<Option<u64>, i64> {
    if timeout == 0 {
        return Ok(None);
    }
    let mut raw = [0u8; 16];
    if !crate::mm::read_user_bytes(timeout, &mut raw) {
        return Err(-EFAULT);
    }
    let sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let nsec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(-EINVAL);
    }
    let ns = (sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64);
    let ticks = ns.saturating_add(9_999_999) / 10_000_000;
    Ok(Some(if absolute {
        ticks
    } else {
        crate::apic::pit_ticks().saturating_add(ticks)
    }))
}

unsafe fn sys_futex(uaddr: u64, op: u64, val: u64, timeout: u64, uaddr2: u64, val3: u64) -> i64 {
    let aspace = crate::mm::current();
    if aspace.is_null() || uaddr % 4 != 0 {
        return -EINVAL;
    }
    let root = (*aspace).root;
    let cmd = canq_common::futex::cmd(op as u32);

    match cmd {
        // LOCK_PI ignores its timeout argument (Linux ABI); only LOCK_PI2
        // interprets it, so callers that leave r10 uninitialized still work.
        FUTEX_LOCK_PI => {
            return futex_lock_pi(
                uaddr,
                false,
                !canq_common::futex::private(op as u32),
                None,
            )
        }
        FUTEX_LOCK_PI2 => {
            let deadline = match futex_deadline(timeout, false) {
                Ok(deadline) => deadline,
                Err(error) => return error,
            };
            return futex_lock_pi(
                uaddr,
                false,
                !canq_common::futex::private(op as u32),
                deadline,
            );
        }
        FUTEX_TRYLOCK_PI => {
            return futex_lock_pi(
                uaddr,
                true,
                !canq_common::futex::private(op as u32),
                None,
            )
        }
        FUTEX_UNLOCK_PI => {
            return futex_unlock_pi(uaddr, !canq_common::futex::private(op as u32))
        }
        FUTEX_REQUEUE => {
            return futex_requeue(root, uaddr, uaddr2, val as usize, timeout as usize)
        }
        FUTEX_CMP_REQUEUE => {
            let mut bytes = [0u8; 4];
            if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
                return -EFAULT;
            }
            if u32::from_ne_bytes(bytes) != val3 as u32 {
                return -EAGAIN;
            }
            return futex_requeue(root, uaddr, uaddr2, val as usize, timeout as usize);
        }
        FUTEX_CMP_REQUEUE_PI => {
            return futex_cmp_requeue_pi(uaddr, val, timeout, uaddr2, val3)
        }
        FUTEX_WAIT_REQUEUE_PI => {
            return futex_wait_requeue_pi(uaddr, val, timeout, uaddr2)
        }
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let deadline = match futex_deadline(timeout, cmd == FUTEX_WAIT_BITSET) {
                Ok(deadline) => deadline,
                Err(error) => return error,
            };
            let bitset = if cmd == FUTEX_WAIT_BITSET {
                val3 as u32
            } else {
                FUTEX_BITSET_MATCH_ANY
            };

            // Read the user word before taking FUTEX_LOCK.  Taking MM_LOCK
            // (inside read_user_bytes) while owning FUTEX_LOCK would let a
            // TLB shootdown wait for a CPU that spins on FUTEX_LOCK with
            // interrupts disabled; see specs/MmFutexTlb.tla.
            let mut bytes = [0u8; 4];
            if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
                return -EFAULT;
            }
            if u32::from_ne_bytes(bytes) != val as u32 {
                return -EAGAIN;
            }

            let task = crate::task::current_task_id();
            let wake_seq = crate::task::current_wake_seq();
            let mut full = false;
            {
                let _guard = FUTEX_LOCK.lock();
                let waiters = unsafe { &mut *FUTEX_WAITERS.get() };
                let mut slot = None;
                for (index, waiter) in waiters.iter().enumerate() {
                    if !waiter.used {
                        slot = Some(index);
                        break;
                    }
                }
                if let Some(index) = slot {
                    waiters[index] = FutexWaiter {
                        used: true,
                        root,
                        va: uaddr,
                        task,
                        bitset,
                    };
                } else {
                    full = true;
                }
            }
            if full {
                return -EAGAIN;
            }

            // Re-check after registration without FUTEX_LOCK.  A waker that
            // races with registration either sees the entry and bumps
            // wake_seq, or changes the value before this read.  If the value
            // changed, drop the entry and let userspace retry.
            if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
                futex_deregister(task, root, uaddr);
                return -EFAULT;
            }
            if u32::from_ne_bytes(bytes) != val as u32 {
                futex_deregister(task, root, uaddr);
                return -EAGAIN;
            }
            // Publish contention so the owner's userspace fast-path unlock
            // enters FUTEX_WAKE instead of silently returning.  Do not touch
            // musl's value 2: it is the regular-mutex contention marker and
            // the per-waiter protocol word of its condvar, and Linux never
            // modifies those from FUTEX_WAIT.
            let expected = val as u32;
            if expected != 2 && expected & FUTEX_WAITERS_BIT == 0 {
                match crate::mm::user_cmpxchg_u32(
                    uaddr,
                    expected,
                    expected | FUTEX_WAITERS_BIT,
                ) {
                    Ok(old) if old == expected => {}
                    Ok(_) => {
                        futex_deregister(task, root, uaddr);
                        return -EAGAIN;
                    }
                    Err(_) => {
                        futex_deregister(task, root, uaddr);
                        return -EFAULT;
                    }
                }
            }
            match deadline {
                None => {
                    crate::task::block_current_wake_seq(wake_seq);
                    0
                }
                Some(deadline) => {
                    // Snapshot the wake sequence before checking the table:
                    // a waker removes the entry before calling wake_task, so
                    // either this order sees the removal or the sequence
                    // check in block_current_futex sees the wake.
                    let seq = crate::task::current_wake_seq();
                    if !futex_registered(task, root, uaddr) {
                        return 0;
                    }
                    if crate::apic::pit_ticks() >= deadline {
                        return if futex_take(task, root, uaddr) {
                            -ETIMEDOUT
                        } else {
                            0
                        };
                    }
                    let _ = crate::task::block_current_futex(seq, deadline);
                    if !futex_registered(task, root, uaddr) {
                        return 0;
                    }
                    if crate::apic::pit_ticks() >= deadline {
                        return if futex_take(task, root, uaddr) {
                            -ETIMEDOUT
                        } else {
                            0
                        };
                    }
                    // A poll notification or signal woke the task before the
                    // deadline.  Drop the entry and return a spurious wake so
                    // the syscall exit path can deliver the signal and
                    // userland can re-check its condition.
                    let _ = futex_take(task, root, uaddr);
                    0
                }
            }
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => {
            let bitset = if cmd == FUTEX_WAKE_BITSET {
                val3 as u32
            } else {
                FUTEX_BITSET_MATCH_ANY
            };
            let limit = core::cmp::min(val as usize, MAX_FUTEX_WAITERS);
            let mut wake = [0u64; MAX_FUTEX_WAITERS];
            let mut count = 0usize;
            {
                let _guard = FUTEX_LOCK.lock();
                let waiters = unsafe { &mut *FUTEX_WAITERS.get() };
                for waiter in waiters.iter_mut() {
                    if count == limit {
                        break;
                    }
                    if waiter.used
                        && waiter.root == root
                        && waiter.va == uaddr
                        && waiter.bitset & bitset != 0
                    {
                        waiter.used = false;
                        wake[count] = waiter.task;
                        count += 1;
                    }
                }
            }
            for task in &wake[..count] {
                crate::task::wake_task(*task);
            }
            count as i64
        }
        _ => -ENOSYS,
    }
}

/// Clear a thread's `CLONE_CHILD_CLEARTID` word and wake joiners.
///
/// # Safety
/// The current address space must still be active.
const ROBUST_LIST_HEAD_SIZE: u64 = 24;

unsafe fn sys_set_robust_list(head: u64, len: u64) -> i64 {
    if head == 0 {
        if len != 0 {
            return -EINVAL;
        }
        crate::task::set_current_robust_list(0, 0);
        return 0;
    }
    if len != ROBUST_LIST_HEAD_SIZE || head & 7 != 0 {
        return -EINVAL;
    }
    crate::task::set_current_robust_list(head, len);
    0
}

unsafe fn sys_get_robust_list(pid: u64, head_ptr: u64, len_ptr: u64) -> i64 {
    let tid = if pid == 0 { crate::task::current_tid() } else { pid };
    let Some((head, len)) = crate::task::robust_list_for_tid(tid) else {
        return -ESRCH;
    };
    if head_ptr == 0 || len_ptr == 0 {
        return -EFAULT;
    }
    if !crate::mm::write_user_bytes(head_ptr, &head.to_ne_bytes())
        || !crate::mm::write_user_bytes(len_ptr, &len.to_ne_bytes())
    {
        return -EFAULT;
    }
    0
}

unsafe fn pi_has_futex(root: u64, va: u64) -> bool {
    let _guard = PI_LOCK.lock();
    pi_find_locked(root, va).is_some()
}

unsafe fn futex_wake_one(root: u64, va: u64) -> bool {
    let mut task = 0u64;
    {
        let _guard = FUTEX_LOCK.lock();
        let waiters = unsafe { &mut *FUTEX_WAITERS.get() };
        for waiter in waiters.iter_mut() {
            if waiter.used && waiter.root == root && waiter.va == va {
                waiter.used = false;
                task = waiter.task;
                break;
            }
        }
    }
    if task != 0 {
        crate::task::wake_task(task);
        true
    } else {
        false
    }
}

unsafe fn robust_futex_death(tid: u32, uaddr: u64) {
    if uaddr == 0 || uaddr & 3 != 0 {
        return;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return;
    }
    let root = (*aspace).root;
    // PI entries are handed off by pi_task_exit; handling them here as a
    // normal futex would race with that handoff and lose the next waiter.
    if pi_has_futex(root, uaddr) {
        return;
    }
    let mut bytes = [0u8; 4];
    for _ in 0..4 {
        if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
            return;
        }
        let word = u32::from_ne_bytes(bytes);
        if word & FUTEX_TID_MASK != tid {
            return;
        }
        let new_word = (word & FUTEX_WAITERS_BIT) | FUTEX_OWNER_DIED;
        match crate::mm::user_cmpxchg_u32(uaddr, word, new_word) {
            Ok(old) if old == word => {
                futex_wake_one(root, uaddr);
                return;
            }
            Ok(_) => continue,
            Err(_) => return,
        }
    }
}

/// Walk a thread's robust list on exit.  `entry - futex_offset` is the user
/// futex word; entries owned by another thread are skipped.
pub unsafe fn robust_list_exit(tid: u32, head: u64) {
    if head == 0 {
        return;
    }
    let mut raw = [0u8; ROBUST_LIST_HEAD_SIZE as usize];
    if !crate::mm::read_user_bytes(head, &mut raw) {
        return;
    }
    let next = u64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let futex_offset = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
    let pending = u64::from_ne_bytes(raw[16..24].try_into().unwrap());
    if pending != 0 {
        robust_futex_death(tid, pending.wrapping_sub(futex_offset as u64));
    }
    let mut entry = next;
    let mut count = 0usize;
    while entry != 0 && entry != head && count < 2048 {
        robust_futex_death(tid, entry.wrapping_sub(futex_offset as u64));
        let mut link = [0u8; 8];
        if !crate::mm::read_user_bytes(entry, &mut link) {
            break;
        }
        entry = u64::from_ne_bytes(link);
        count += 1;
    }
}

pub unsafe fn clear_child_tid(addr: u64) {
    let _ = crate::mm::write_user_bytes(addr, &0u32.to_ne_bytes());
    let Some(aspace) = crate::mm::current().as_ref() else {
        return;
    };
    let root = aspace.root;
    let mut wake = [0u64; MAX_FUTEX_WAITERS];
    let mut count = 0usize;
    {
        let _guard = FUTEX_LOCK.lock();
        let waiters = unsafe { &mut *FUTEX_WAITERS.get() };
        for waiter in waiters.iter_mut() {
            if waiter.used && waiter.root == root && waiter.va == addr {
                waiter.used = false;
                wake[count] = waiter.task;
                count += 1;
            }
        }
    }
    for task in &wake[..count] {
        crate::task::wake_task(*task);
    }
}

unsafe fn sys_fork(frame: &SyscallFrame) -> i64 {
    fork_common(frame, 0)
}

/// Fork the current process.  A non-zero `child_rsp` makes the child return
/// on the stack supplied to `clone`, matching the kernel side of musl's
/// `__clone` wrapper (used by `posix_spawn`).
unsafe fn fork_common(frame: &SyscallFrame, child_rsp: u64) -> i64 {
    let pid = crate::task::current_pid();
    if pid == 0 {
        return -EAGAIN;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return -EAGAIN;
    }
    // fork_copy holds the address-space lock for the whole PTE walk.  Other
    // threads of this process may keep running on other CPUs; their page
    // faults and mmap/unmap calls wait for the lock.  A stale writable TLB
    // entry can only affect fork-visible data, not frame reference counts
    // (see the fork_copy comment), so requiring the address space to be idle
    // here made multi-threaded desktop apps fail with EAGAIN.
    let mut source = crate::frames::PageSource;
    let Some((child_pid, child)) = crate::proc::fork_child(pid, aspace, &mut source) else {
        crate::println!(
            "canq-x86: fork_child failed pid={pid} procs={:?} frames={:?}",
            crate::proc::counts(),
            crate::frames::stats()
        );
        crate::proc::dump();
        return -EAGAIN;
    };

    // The parent's writable pages are now read-only COW entries.
    cpu::write_cr3((*aspace).root);

    let mut context = frame.fork_context();
    if child_rsp != 0 {
        context.rsp = child_rsp;
    }
    crate::task::save_current_fpu();
    crate::task::spawn_forked_user_on(this_cpu(), context, (*child).root, child, child_pid);
    child_pid as i64
}

/// `wait4(pid, status, options, rusage)`.
unsafe fn sys_wait4(want: i64, status_ptr: u64, options: u64, rusage: u64) -> i64 {
    // Interactive shells pass WUNTRACED when job control is enabled.  The
    // kernel does not generate stop/continue events yet, but Linux still
    // accepts these flags, so report unknown bits rather than rejecting a
    // valid wait.
    const WNOHANG: u64 = 1;
    const WUNTRACED: u64 = 2;
    const WCONTINUED: u64 = 8;
    if options & !(WNOHANG | WUNTRACED | WCONTINUED) != 0 {
        return -EINVAL;
    }
    let parent = crate::task::current_pid();
    if parent == 0 {
        return -ECHILD;
    }

    loop {
        let epoch = crate::task::wait_epoch();
        match crate::proc::try_wait(parent, want, options) {
            crate::proc::WaitOutcome::Reaped {
                pid,
                status,
                term_signal,
                aspace,
            } => {
                let mut ok = true;
                if status_ptr != 0 {
                    let wait_status = canq_common::process::wait_status(status, term_signal);
                    ok = crate::mm::write_user_bytes(status_ptr, &wait_status.to_ne_bytes());
                }
                if ok && rusage != 0 {
                    let zero = [0u8; 144];
                    ok = crate::mm::write_user_bytes(rusage, &zero);
                }
                if !aspace.is_null() {
                    (*aspace).destroy();
                }
                return if ok { pid as i64 } else { -EFAULT };
            }
            crate::proc::WaitOutcome::Stopped { pid, signal } => {
                let ok = if status_ptr != 0 {
                    let wait_status =
                        canq_common::signal::stopped_status(signal as u32);
                    crate::mm::write_user_bytes(status_ptr, &wait_status.to_ne_bytes())
                } else {
                    true
                };
                return if ok { pid as i64 } else { -EFAULT };
            }
            crate::proc::WaitOutcome::Continued { pid } => {
                let ok = if status_ptr != 0 {
                    crate::mm::write_user_bytes(
                        status_ptr,
                        &canq_common::signal::WAIT_CONTINUED.to_ne_bytes(),
                    )
                } else {
                    true
                };
                return if ok { pid as i64 } else { -EFAULT };
            }
            crate::proc::WaitOutcome::Running => {
                if options & WNOHANG != 0 {
                    return 0;
                }
                if crate::proc::has_interrupt(
                    parent,
                    crate::task::current_tid(),
                    crate::task::current_blocked(),
                ) {
                    return -EINTR;
                }
                crate::task::block_current_wait(epoch, 0);
            }
            crate::proc::WaitOutcome::NoChild => return -ECHILD,
        }
    }
}

/// `execve(path, argv, envp)`: until a VFS exists, resolve the path against
/// the embedded image registry.
struct ExecArgs {
    argv: crate::elf::StringTable,
    envp: crate::elf::StringTable,
}

// Exec arguments can exceed a kernel stack frame (clang's link command has
// dozens of entries), so keep the parse buffers off the syscall stack.
static EXEC_ARGS: crate::sync::IrqSpinLock<ExecArgs> = crate::sync::IrqSpinLock::new(ExecArgs {
    argv: crate::elf::StringTable::EMPTY,
    envp: crate::elf::StringTable::EMPTY,
});

unsafe fn sys_execve(path_ptr: u64, argv_ptr: u64, envp_ptr: u64, frame: &mut SyscallFrame) -> i64 {
    let mut path = [0u8; 256];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let path = &path[..len];
    let mut args = EXEC_ARGS.lock();
    args.argv.reset();
    args.envp.reset();
    if let Err(error) = args.argv.read_into(argv_ptr) {
        crate::println!(
            "canq-x86: execve argv fault pid={} ptr={argv_ptr:#x} error={error}",
            crate::task::current_pid()
        );
        return -EFAULT;
    }
    if let Err(error) = args.envp.read_into(envp_ptr) {
        crate::println!(
            "canq-x86: execve envp fault pid={} ptr={envp_ptr:#x} error={error}",
            crate::task::current_pid()
        );
        return -E2BIG;
    }
    let argv = &args.argv;
    let envp = &args.envp;

    if let Some(index) = crate::vfs::lookup(path) {
        if crate::vfs::is_dir(index) {
            return -EISDIR;
        }
        let Some(data) = crate::vfs::data(index) else {
            return -ENOENT;
        };
        let rc = sys_exec_elf(data, path, argv, envp, frame);
        if rc < 0 {
            crate::println!(
                "canq-x86: exec {:?} failed rc={rc} size={}",
                core::str::from_utf8(path).unwrap_or("?"),
                data.len()
            );
        }
        return rc;
    }
    crate::println!(
        "canq-x86: exec missing {:?}",
        core::str::from_utf8(path).unwrap_or("?")
    );

    let Some(image_id) = image_id_for_path(path) else {
        return -ENOENT;
    };
    sys_exec_image(image_id, 0, frame)
}

/// Replace the current image with an ELF64 file from the initramfs.
unsafe fn sys_exec_elf(
    elf: &[u8],
    path: &[u8],
    argv: &crate::elf::StringTable,
    envp: &crate::elf::StringTable,
    frame: &mut SyscallFrame,
) -> i64 {
    let pid = crate::task::current_pid();
    if pid == 0 || !crate::proc::can_exec(pid) {
        return -EAGAIN;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() || (*aspace).active_elsewhere() {
        return -EAGAIN;
    }

    let loaded = match crate::elf::load(
        &mut crate::frames::PageSource,
        crate::page_table::kernel_root(),
        elf,
        path,
        argv,
        envp,
    ) {
        Ok(loaded) => loaded,
        Err(error) => {
            crate::println!("canq-x86: execve {path:?} failed: {error}");
            return -ENOEXEC;
        }
    };

    let new_root = loaded.aspace.root;
    let entry = loaded.entry;
    let stack = loaded.stack;
    let old_root = (*aspace).root;
    cpu::write_cr3(new_root);
    let fresh = loaded.aspace;
    fresh.mark_cpu(this_cpu());
    *aspace = fresh;
    crate::task::set_current_root(new_root);
    crate::println!(
        "canq-x86: exec pid={pid} path={:?} entry={entry:#x} stack={stack:#x}",
        core::str::from_utf8(path).unwrap_or("?")
    );
    crate::proc::note_exec(pid, new_root);
    crate::proc::note_comm(pid, path);
    crate::proc::close_cloexec(pid);
    crate::proc::reset_sigactions(pid);
    crate::task::clear_current_pending();
    // Linux clears the thread pointer on exec; the new image initializes
    // its own TLS.  Leaving the old clang TLS address live makes musl's
    // startup touch an address that the new address space does not map.
    crate::task::set_current_fs_base(0);
    cpu::write_fs_base(0);
    pi_forget_root(old_root);
    crate::page_table::teardown_user(old_root, HHDM_BASE);

    frame.reset_for_exec_at(entry, stack);
    0
}

/// Replace the current process image with an embedded user image.  The
/// address-space object is kept (tasks reference it by pointer) but its root
/// and VMAs are replaced.
unsafe fn sys_exec_image(image_id: u64, arg: u64, frame: &mut SyscallFrame) -> i64 {
    let pid = crate::task::current_pid();
    if pid == 0 || !crate::proc::can_exec(pid) {
        return -EAGAIN;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() || (*aspace).active_elsewhere() {
        return -EAGAIN;
    }
    let Some(code) = image_code(image_id) else {
        return -ENOENT;
    };

    let image = build_image(
        &mut crate::frames::PageSource,
        crate::page_table::kernel_root(),
        code,
    );
    let mut fresh = AddressSpace::EMPTY;
    install_aspace(ptr::addr_of_mut!(fresh), image.root);

    let old_root = (*aspace).root;
    cpu::write_cr3(fresh.root);
    fresh.mark_cpu(this_cpu());
    *aspace = fresh;
    let new_root = (*aspace).root;
    crate::task::set_current_root(new_root);
    crate::proc::note_exec(pid, new_root);
    crate::proc::reset_sigactions(pid);
    crate::task::clear_current_pending();
    crate::task::set_current_fs_base(0);
    cpu::write_fs_base(0);
    pi_forget_root(old_root);
    crate::page_table::teardown_user(old_root, HHDM_BASE);

    frame.reset_for_exec(arg);
    0
}

#[no_mangle]
pub extern "C" fn syscall_bad_rip(rip: u64) -> ! {
    crate::println!("canq-x86: bad sysret RIP {rip:#x}");
    cpu::halt()
}

/// Program this CPU's syscall entry MSRs.
///
/// # Safety
/// The GDT must already be loaded with the kernel/user selectors.
pub(crate) unsafe fn setup_syscall_msrs() {
    // SYSRET derives CS from STAR[63:48] + 16 and SS from STAR[63:48] + 8.
    // Using USER_CS_RPL3 - 16 as the base yields CS=0x23 and SS=0x1b, so the
    // selectors in an interrupt frame taken after SYSRET are valid for IRET.
    cpu::wrmsr(
        MSR_STAR,
        (((gdt::USER_CS_RPL3 - 16) as u64) << 48) | ((gdt::KERNEL_CS as u64) << 32),
    );
    cpu::wrmsr(MSR_LSTAR, syscall_entry as usize as u64);
    cpu::wrmsr(MSR_FMASK, 0x40700);
    let efer = cpu::rdmsr(0xc000_0080);
    cpu::wrmsr(0xc000_0080, efer | EFER_SCE);
}

/// Replace the current address space's data page with a fresh writable frame
/// containing `0x43`, then shoot down stale translations on other CPUs.
unsafe fn remap_data_page() -> bool {
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return false;
    }
    let root = (*aspace).root;
    let mapping = match walk(root, USER_DATA_BASE, HHDM_BASE) {
        Some(mapping) => mapping,
        None => return false,
    };
    if mapping.level != 1 {
        return false;
    }

    let old_pa = mapping.phys & PTE_ADDR_MASK;
    let new_pa = match crate::frames::alloc_frame() {
        Some(frame) => frame,
        None => return false,
    };
    ptr::copy_nonoverlapping(
        (HHDM_BASE + old_pa) as *const u8,
        (HHDM_BASE + new_pa) as *mut u8,
        PAGE_SIZE as usize,
    );
    ptr::write_volatile((HHDM_BASE + new_pa) as *mut u8, 0x43);

    let flags = (mapping.flags | PTE_WRITE) & !PTE_COW;
    if !remap_4k(root, USER_DATA_BASE, HHDM_BASE, new_pa, flags) {
        let _ = crate::frames::free_frame(new_pa);
        return false;
    }

    crate::tlb::invalidate(USER_DATA_BASE);
    let _ = crate::frames::free_frame(old_pa);
    true
}

/// Enter ring 3 on the current task's kernel stack.
///
/// # Safety
/// The current CR3 must be the task's root, the GDT/TSS must be loaded, and
/// the per-CPU GS base must hold the kernel per-CPU pointer.
pub unsafe fn enter_user(rip: u64, rsp: u64, arg: u64) -> ! {
    setup_syscall_msrs();
    asm!(
        "mov ds, ax",
        "mov es, ax",
        in("ax") gdt::USER_DS_RPL3,
        options(nomem, nostack, preserves_flags)
    );
    asm!(
        "push {ss}",
        "push {rsp}",
        "push {rflags}",
        "push {cs}",
        "push {rip}",
        "swapgs",
        "iretq",
        in("rdi") arg,
        ss = in(reg) gdt::USER_DS_RPL3 as u64,
        rsp = in(reg) rsp,
        rflags = in(reg) 0x202u64,
        cs = in(reg) gdt::USER_CS_RPL3 as u64,
        rip = in(reg) rip,
    );

    loop {
        core::hint::spin_loop();
    }
}

/// Handle an unhandled user-mode exception by terminating the task.
pub fn user_fault(vector: u64, error: u64, va: u64, rip: u64, user_rsp: u64) -> ! {
    let mut code = [0u8; 16];
    let code_ok = unsafe { crate::mm::read_user_bytes(rip, &mut code) };
    let pid = crate::task::current_pid();
    let tid = crate::task::current_tid();
    let fs_selector: u16;
    unsafe {
        core::arch::asm!("mov {0:x}, fs", out(reg) fs_selector);
    }
    crate::println!(
        "canq-x86: user fault pid={pid} tid={tid} vector={vector} error={error:#x} va={va:#x} rip={rip:#x} rsp={user_rsp:#x} fs={:#x} fs_sel={fs_selector:#x}",
        crate::task::current_fs_base()
    );
    if code_ok {
        crate::print!("canq-x86: fault insn");
        for byte in code {
            crate::print!(" {byte:02x}");
        }
        crate::println!();
    }
    USER_EXITS.fetch_add(1, Ordering::Release);
    let sig = match vector {
        0 | 16 => 8,  // SIGFPE
        6 => 4,       // SIGILL
        17 => 7,      // SIGBUS
        _ => 11,      // SIGSEGV
    };
    crate::task::exit_current_signal(sig)
}

/// Resume a forked user context on a fresh kernel stack.
///
/// # Safety
/// The current CR3 must be the forked address space and the context must
/// describe mapped user code and stack.
pub unsafe fn enter_forked(context: UserContext) -> ! {
    setup_syscall_msrs();
    user_fork_trampoline(&context);
}

struct UserImage {
    root: u64,
    pages: u64,
    data_frame: u64,
    report_frame: u64,
}

unsafe fn build_image(source: &mut dyn FrameSource, kernel_root: u64, code: &[u8]) -> UserImage {
    assert!(
        code.len() <= crate::page_table::PAGE_SIZE as usize,
        "user code too large"
    );
    let root = crate::frames::alloc_frame().expect("out of frames for user page table");
    zero_frame(HHDM_BASE, root);
    copy_kernel_half(root, kernel_root, HHDM_BASE);

    let code_frame = crate::frames::alloc_frame().expect("out of frames for user code");
    zero_frame(HHDM_BASE, code_frame);
    ptr::copy_nonoverlapping(
        code.as_ptr(),
        (HHDM_BASE + code_frame) as *mut u8,
        code.len(),
    );

    let stack_lo = crate::frames::alloc_frame().expect("out of frames for user stack");
    let stack_hi = crate::frames::alloc_frame().expect("out of frames for user stack");
    zero_frame(HHDM_BASE, stack_lo);
    zero_frame(HHDM_BASE, stack_hi);

    let data_frame = crate::frames::alloc_frame().expect("out of frames for user data");
    let report_frame = crate::frames::alloc_frame().expect("out of frames for user report");
    zero_frame(HHDM_BASE, data_frame);
    zero_frame(HHDM_BASE, report_frame);

    let mut user_pt = PageTableBuilder::from_root(HHDM_BASE, source, root, false);
    user_pt.map_4k(USER_CODE_BASE, code_frame, PTE_PRESENT | PTE_USER);
    user_pt.map_4k(
        USER_DATA_BASE,
        data_frame,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );
    user_pt.map_4k(
        USER_REPORT_BASE,
        report_frame,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );
    user_pt.map_4k(
        USER_STACK_TOP - 2 * crate::page_table::PAGE_SIZE,
        stack_lo,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );
    user_pt.map_4k(
        USER_STACK_TOP - crate::page_table::PAGE_SIZE,
        stack_hi,
        PTE_PRESENT | PTE_USER | PTE_WRITE | PTE_NX,
    );
    let pages = user_pt.pages_4k();
    drop(user_pt);

    let code =
        walk(root, USER_CODE_BASE, HHDM_BASE).unwrap_or_else(|| panic!("user code is not mapped"));
    assert!(code.flags & PTE_USER != 0);
    assert!(code.flags & PTE_WRITE == 0);
    assert!(code.flags & PTE_NX == 0);

    let data =
        walk(root, USER_DATA_BASE, HHDM_BASE).unwrap_or_else(|| panic!("user data is not mapped"));
    assert!(data.flags & PTE_USER != 0);
    assert!(data.flags & PTE_WRITE != 0);
    assert!(data.flags & PTE_NX != 0);

    let stack = walk(
        root,
        USER_STACK_TOP - crate::page_table::PAGE_SIZE,
        HHDM_BASE,
    )
    .unwrap_or_else(|| panic!("user stack is not mapped"));
    assert!(stack.flags & PTE_USER != 0);
    assert!(stack.flags & PTE_WRITE != 0);
    assert!(stack.flags & PTE_NX != 0);

    let kernel_in_user = walk(root, KERNEL_BASE, HHDM_BASE)
        .unwrap_or_else(|| panic!("kernel text missing from user PML4"));
    let kernel_in_kernel = walk(kernel_root, KERNEL_BASE, HHDM_BASE)
        .unwrap_or_else(|| panic!("kernel text missing from kernel PML4"));
    assert_eq!(kernel_in_user.phys, kernel_in_kernel.phys);
    assert_eq!(kernel_in_user.flags & PTE_USER, 0);

    UserImage {
        root,
        pages,
        data_frame,
        report_frame,
    }
}

unsafe fn install_aspace(aspace: *mut AddressSpace, root: u64) {
    *aspace = AddressSpace::EMPTY;
    (*aspace).root = root;
    (*aspace).add_vma(
        USER_CODE_BASE,
        USER_CODE_BASE + crate::page_table::PAGE_SIZE,
        PROT_READ | PROT_EXEC,
    );
    (*aspace).add_vma(
        USER_DATA_BASE,
        USER_DATA_BASE + crate::page_table::PAGE_SIZE,
        PROT_READ | PROT_WRITE,
    );
    (*aspace).add_vma(
        USER_REPORT_BASE,
        USER_REPORT_BASE + crate::page_table::PAGE_SIZE,
        PROT_READ | PROT_WRITE,
    );
    (*aspace).add_vma(
        USER_STACK_TOP - 2 * crate::page_table::PAGE_SIZE,
        USER_STACK_TOP,
        PROT_READ | PROT_WRITE,
    );
    (*aspace).map_brk_window();
}

unsafe fn pi_data_word(root: u64, offset: u64) -> u32 {
    let mapping = walk(root, USER_DATA_BASE, HHDM_BASE).expect("PI data page missing");
    assert!(offset + 4 <= PAGE_SIZE, "PI data offset out of range");
    ptr::read_volatile((HHDM_BASE + (mapping.phys & PTE_ADDR_MASK) + offset) as *const u32)
}

unsafe fn pi_data_u64(root: u64, offset: u64) -> u64 {
    let mapping = walk(root, USER_DATA_BASE, HHDM_BASE).expect("PI data page missing");
    assert!(offset + 8 <= PAGE_SIZE, "PI data offset out of range");
    ptr::read_volatile((HHDM_BASE + (mapping.phys & PTE_ADDR_MASK) + offset) as *const u64)
}

unsafe fn pi_data_set(root: u64, offset: u64, value: u32) {
    let mapping = walk(root, USER_DATA_BASE, HHDM_BASE).expect("PI data page missing");
    assert!(offset + 4 <= PAGE_SIZE, "PI data offset out of range");
    ptr::write_volatile(
        (HHDM_BASE + (mapping.phys & PTE_ADDR_MASK) + offset) as *mut u32,
        value,
    );
}

unsafe fn wait_pi_word(root: u64, offset: u64, value: u32, what: &str) {
    let start = cpu::rdtsc();
    while pi_data_word(root, offset) != value {
        if cpu::rdtsc().wrapping_sub(start) > 20_000_000_000 {
            panic!("{what}: timeout");
        }
        core::hint::spin_loop();
    }
}

/// Two ring-3 threads share a PI futex on the AP: the low-priority owner
/// blocks the high-priority waiter, inherits its priority, and hands the
/// futex off on unlock.
unsafe fn pi_futex_self_test(source: &mut dyn FrameSource, kernel_root: u64, cpu: usize) {
    if cpu == 0 {
        crate::println!("canq-x86: PI futex self-test skipped (no AP)");
        return;
    }
    let stats_before = crate::frames::stats();
    let as_ptr = USER_AS.get();
    let image = build_image(source, kernel_root, pi_code());
    install_aspace(as_ptr, image.root);

    USER_EXITS.store(0, Ordering::Release);
    let exited_before = crate::task::exited();
    let rsp = USER_STACK_TOP - 16;
    let low_prio = crate::task::PRIO_NORMAL + 1;
    let medium_prio = crate::task::PRIO_HIGH - 4;
    let owner = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        low_prio,
    );
    wait_pi_word(image.root, 8, 1, "PI owner lock");
    let medium = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        2,
        image.root,
        as_ptr,
        medium_prio,
    );
    wait_pi_word(image.root, 12, 2, "PI medium attempt");
    let high = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        3,
        image.root,
        as_ptr,
        crate::task::PRIO_HIGH,
    );
    wait_pi_word(image.root, 16, 3, "PI high attempt");

    let start = cpu::rdtsc();
    while crate::task::effective_priority(owner).unwrap_or(0) < crate::task::PRIO_HIGH {
        if cpu::rdtsc().wrapping_sub(start) > 20_000_000_000 {
            panic!("PI owner did not inherit the highest waiter priority");
        }
        core::hint::spin_loop();
    }
    pi_data_set(image.root, 20, 1);
    wait_pi_word(image.root, 24, 1, "PI high acquire");
    wait_pi_word(image.root, 28, 1, "PI medium acquire");
    wait_user_exits(3, exited_before, "PI futex tasks");
    for task in [owner, medium, high] {
        assert!(
            crate::task::effective_priority(task).is_none(),
            "PI task was not reaped"
        );
    }

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "PI multi-waiter test leaked frames"
    );
    crate::println!(
        "canq-x86: PI multi-waiter self-test ok: owner={owner} medium={medium} high={high}"
    );
}

/// Three tasks and two PI futexes: T1 owns L1 and blocks on L2 owned by T2,
/// while T3 blocks on L1.  T1 must inherit T3's priority and the boost must
/// propagate through T1 to T2 (PiChain.tla).
unsafe fn pi_chain_self_test(source: &mut dyn FrameSource, kernel_root: u64, cpu: usize) {
    if cpu == 0 {
        crate::println!("canq-x86: PI chain self-test skipped (no AP)");
        return;
    }
    let stats_before = crate::frames::stats();
    let as_ptr = USER_AS.get();
    let image = build_image(source, kernel_root, pi_chain_code());
    install_aspace(as_ptr, image.root);

    USER_EXITS.store(0, Ordering::Release);
    let exited_before = crate::task::exited();
    let rsp = USER_STACK_TOP - 16;
    let medium = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        crate::task::PRIO_NORMAL,
    );
    wait_pi_word(image.root, 8, 1, "PI chain T2 lock");
    let low = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        2,
        image.root,
        as_ptr,
        crate::task::PRIO_NORMAL + 1,
    );
    wait_pi_word(image.root, 12, 1, "PI chain T1 L1 lock");
    let high = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        3,
        image.root,
        as_ptr,
        crate::task::PRIO_HIGH,
    );
    wait_pi_word(image.root, 16, 3, "PI chain T3 attempt");

    let start = cpu::rdtsc();
    loop {
        let t1 = crate::task::effective_priority(low).unwrap_or(0);
        let t2 = crate::task::effective_priority(medium).unwrap_or(0);
        if t1 >= crate::task::PRIO_HIGH && t2 >= crate::task::PRIO_HIGH {
            break;
        }
        if cpu::rdtsc().wrapping_sub(start) > 20_000_000_000 {
            let flags = [
                pi_data_word(image.root, 8),
                pi_data_word(image.root, 12),
                pi_data_word(image.root, 16),
                pi_data_word(image.root, 24),
                pi_data_word(image.root, 28),
                pi_data_word(image.root, 32),
                pi_data_word(image.root, 36),
            ];
            panic!(
                "PI chain did not propagate: t1={t1} t2={t2} flags={flags:?} exits={}",
                USER_EXITS.load(Ordering::Acquire)
            );
        }
        core::hint::spin_loop();
    }
    pi_data_set(image.root, 20, 1);
    wait_pi_word(image.root, 24, 1, "PI chain T1 L2 acquire");
    wait_pi_word(image.root, 28, 1, "PI chain T3 L1 acquire");
    wait_pi_word(image.root, 32, 1, "PI chain T2 done");
    wait_pi_word(image.root, 36, 1, "PI chain T1 done");
    wait_user_exits(3, exited_before, "PI chain tasks");
    for task in [medium, low, high] {
        assert!(
            crate::task::effective_priority(task).is_none(),
            "PI chain task was not reaped"
        );
    }

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "PI chain test leaked frames"
    );
    crate::println!("canq-x86: PI chain self-test ok: tasks={medium},{low},{high}");
}

/// Owner exits while holding a PI futex; the waiter must receive ownership
/// with OWNER_DIED and complete the unlock path without hanging.
unsafe fn pi_exit_self_test(source: &mut dyn FrameSource, kernel_root: u64, cpu: usize) {
    if cpu == 0 {
        crate::println!("canq-x86: PI owner-exit self-test skipped (no AP)");
        return;
    }
    let stats_before = crate::frames::stats();
    let as_ptr = USER_AS.get();
    let image = build_image(source, kernel_root, pi_exit_code());
    install_aspace(as_ptr, image.root);

    USER_EXITS.store(0, Ordering::Release);
    let exited_before = crate::task::exited();
    let rsp = USER_STACK_TOP - 16;
    let owner = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        crate::task::PRIO_NORMAL + 1,
    );
    wait_pi_word(image.root, 8, 1, "PI exit owner lock");
    let waiter = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        2,
        image.root,
        as_ptr,
        crate::task::PRIO_HIGH,
    );
    wait_pi_word(image.root, 12, 1, "PI exit waiter attempt");

    let start = cpu::rdtsc();
    while crate::task::effective_priority(owner).unwrap_or(0) < crate::task::PRIO_HIGH {
        if cpu::rdtsc().wrapping_sub(start) > 20_000_000_000 {
            panic!("PI exit owner did not inherit the waiter priority");
        }
        core::hint::spin_loop();
    }
    pi_data_set(image.root, 16, 1);
    wait_pi_word(image.root, 20, 1, "PI exit waiter acquire");
    let owner_word = pi_data_word(image.root, 0x30);
    assert!(
        owner_word & FUTEX_WAITERS_BIT != 0,
        "PI exit owner did not observe FUTEX_WAITERS: {owner_word:#x}"
    );
    let waiter_word = pi_data_word(image.root, 0x34);
    assert!(
        waiter_word & FUTEX_OWNER_DIED != 0,
        "PI exit waiter did not observe OWNER_DIED: {waiter_word:#x}"
    );
    wait_user_exits(2, exited_before, "PI owner-exit tasks");
    for task in [owner, waiter] {
        assert!(
            crate::task::effective_priority(task).is_none(),
            "PI owner-exit task was not reaped"
        );
    }

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "PI owner-exit test leaked frames"
    );
    crate::println!("canq-x86: PI owner-exit self-test ok: owner={owner} waiter={waiter}");
}

/// Twelve waiters on one PI futex exercise the global waiter pool; the old
/// per-futex [PiWaiter; 8] array returned ENOMEM for the ninth.
unsafe fn pi_many_self_test(source: &mut dyn FrameSource, kernel_root: u64, cpu: usize) {
    if cpu == 0 {
        crate::println!("canq-x86: PI many-waiter self-test skipped (no AP)");
        return;
    }
    let stats_before = crate::frames::stats();
    let as_ptr = USER_AS.get();
    let image = build_image(source, kernel_root, pi_many_code());
    install_aspace(as_ptr, image.root);

    USER_EXITS.store(0, Ordering::Release);
    let exited_before = crate::task::exited();
    let rsp = USER_STACK_TOP - 16;
    let owner = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        crate::task::PRIO_LOW,
    );
    wait_pi_word(image.root, 8, 1, "PI many owner lock");
    let mut waiters = [0u64; 12];
    for (index, waiter) in waiters.iter_mut().enumerate() {
        *waiter = crate::task::spawn_user_on_prio(
            cpu,
            USER_CODE_BASE,
            rsp,
            index as u64 + 2,
            image.root,
            as_ptr,
            crate::task::PRIO_NORMAL,
        );
    }
    wait_pi_word(image.root, 0x18, 12, "PI many waiter attempts");
    pi_data_set(image.root, 0x10, 1);
    wait_pi_word(image.root, 0x14, 1, "PI many owner done");
    wait_pi_word(image.root, 0x1c, 12, "PI many acquisitions");
    assert_eq!(
        pi_data_word(image.root, 0x20),
        0,
        "PI many-waiter task failed"
    );
    wait_user_exits(13, exited_before, "PI many tasks");
    assert!(
        crate::task::effective_priority(owner).is_none(),
        "PI many owner was not reaped"
    );
    for waiter in waiters {
        assert!(
            crate::task::effective_priority(waiter).is_none(),
            "PI many waiter was not reaped"
        );
    }

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "PI many-waiter test leaked frames"
    );
    crate::println!("canq-x86: PI many-waiter self-test ok: waiters=12");
}

/// A normal futex owner exits with a registered robust list.  The kernel
/// must set OWNER_DIED (preserving FUTEX_WAITERS) and wake the sleeper.
unsafe fn robust_self_test(source: &mut dyn FrameSource, kernel_root: u64, cpu: usize) {
    if cpu == 0 {
        crate::println!("canq-x86: robust-list self-test skipped (no AP)");
        return;
    }
    let stats_before = crate::frames::stats();
    let as_ptr = USER_AS.get();
    let image = build_image(source, kernel_root, robust_code());
    install_aspace(as_ptr, image.root);

    USER_EXITS.store(0, Ordering::Release);
    let exited_before = crate::task::exited();
    let rsp = USER_STACK_TOP - 16;
    let owner = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        crate::task::PRIO_LOW,
    );
    wait_pi_word(image.root, 8, 1, "robust owner ready");
    assert_eq!(
        pi_data_u64(image.root, 0x120),
        0x600100,
        "GET_ROBUST_LIST head mismatch"
    );
    assert_eq!(
        pi_data_u64(image.root, 0x128),
        24,
        "GET_ROBUST_LIST length mismatch"
    );
    let waiter = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        2,
        image.root,
        as_ptr,
        crate::task::PRIO_NORMAL,
    );
    wait_pi_word(image.root, 0x0c, 1, "robust waiter attempt");
    pi_data_set(image.root, 0x10, 1);
    wait_pi_word(image.root, 0x14, 1, "robust waiter wake");
    let word = pi_data_word(image.root, 0x30);
    assert!(
        word & FUTEX_OWNER_DIED != 0,
        "robust walk did not set OWNER_DIED: {word:#x}"
    );
    assert!(
        word & FUTEX_WAITERS_BIT != 0,
        "robust walk dropped FUTEX_WAITERS: {word:#x}"
    );
    wait_user_exits(2, exited_before, "robust-list tasks");
    for task in [owner, waiter] {
        assert!(
            crate::task::effective_priority(task).is_none(),
            "robust-list task was not reaped"
        );
    }

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "robust-list test leaked frames"
    );
    crate::println!("canq-x86: robust-list self-test ok: word={word:#x}");
}

/// A timed PI lock: LOCK_PI2 expires while another task owns the mutex,
/// then a plain LOCK_PI acquires it after the owner unlocks.
unsafe fn pi_timed_self_test(source: &mut dyn FrameSource, kernel_root: u64, cpu: usize) {
    if cpu == 0 {
        crate::println!("canq-x86: PI timeout self-test skipped (no AP)");
        return;
    }
    let stats_before = crate::frames::stats();
    let as_ptr = USER_AS.get();
    let image = build_image(source, kernel_root, pi_timed_code());
    install_aspace(as_ptr, image.root);
    USER_EXITS.store(0, Ordering::Release);
    let exited_before = crate::task::exited();
    let rsp = USER_STACK_TOP - 16;

    let owner = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        crate::task::PRIO_LOW,
    );
    wait_pi_word(image.root, 0x04, 1, "PI timeout owner ready");
    let ticks_before = crate::apic::pit_ticks();
    let waiter = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        2,
        image.root,
        as_ptr,
        crate::task::PRIO_HIGH,
    );
    wait_pi_word(image.root, 0x0c, -ETIMEDOUT as u32, "PI lock timeout");
    let elapsed = crate::apic::pit_ticks().wrapping_sub(ticks_before);
    assert!(
        elapsed >= 10,
        "PI lock returned before its 200 ms deadline ({elapsed} ticks)"
    );
    pi_data_set(image.root, 0x08, 1);
    wait_pi_word(image.root, 0x14, 1, "PI timeout waiter done");
    wait_pi_word(image.root, 0x28, 1, "PI timeout owner done");
    assert_eq!(
        pi_data_word(image.root, 0x10) as i32,
        0,
        "PI waiter did not acquire the mutex after the timeout"
    );
    wait_user_exits(2, exited_before, "PI timeout tasks");
    for task in [owner, waiter] {
        assert!(
            crate::task::effective_priority(task).is_none(),
            "PI timeout task was not reaped"
        );
    }
    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "PI timeout test leaked frames"
    );
    crate::println!("canq-x86: PI lock timeout self-test ok: {elapsed} ticks");
}

/// Normal futex timed waits: a waiter with a 1 s deadline is woken after
/// 50 ms and returns 0; a 300 ms wait on an unchanged word returns
/// -ETIMEDOUT only after the deadline passes.
unsafe fn timed_wait_self_test(source: &mut dyn FrameSource, kernel_root: u64, cpu: usize) {
    if cpu == 0 {
        crate::println!("canq-x86: futex timeout self-test skipped (no AP)");
        return;
    }
    let stats_before = crate::frames::stats();
    let as_ptr = USER_AS.get();
    let rsp = USER_STACK_TOP - 16;

    let image = build_image(source, kernel_root, timed_wait_code());
    install_aspace(as_ptr, image.root);
    USER_EXITS.store(0, Ordering::Release);
    let exited_before = crate::task::exited();
    let waiter = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        crate::task::PRIO_NORMAL,
    );
    wait_pi_word(image.root, 0x08, 1, "futex timed wait attempt");
    let waker = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        2,
        image.root,
        as_ptr,
        crate::task::PRIO_HIGH,
    );
    wait_pi_word(image.root, 0x0c, 1, "futex timed wait waker");
    wait_pi_word(image.root, 0x30, 1, "futex timed wait result");
    let result = pi_data_word(image.root, 4) as i32;
    assert_eq!(
        result, 0,
        "timed futex wait was not woken before its 1 s deadline"
    );
    wait_user_exits(2, exited_before, "timed futex wait tasks");
    for task in [waiter, waker] {
        assert!(
            crate::task::effective_priority(task).is_none(),
            "timed futex wait task was not reaped"
        );
    }
    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "timed futex wait test leaked frames"
    );
    crate::println!("canq-x86: futex timed wake self-test ok");

    let stats_before = crate::frames::stats();
    let image = build_image(source, kernel_root, timeout_code());
    install_aspace(as_ptr, image.root);
    USER_EXITS.store(0, Ordering::Release);
    let exited_before = crate::task::exited();
    let ticks_before = crate::apic::pit_ticks();
    let waiter = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        crate::task::PRIO_NORMAL,
    );
    wait_pi_word(image.root, 0x30, 1, "futex timeout result");
    let elapsed = crate::apic::pit_ticks().wrapping_sub(ticks_before);
    let result = pi_data_word(image.root, 4) as i32;
    assert_eq!(result, -ETIMEDOUT as i32, "timed futex wait did not expire");
    assert!(
        elapsed >= 10,
        "timed futex wait returned before its 300 ms deadline ({elapsed} ticks)"
    );
    assert!(
        elapsed < 200,
        "timed futex wait took far longer than its deadline ({elapsed} ticks)"
    );
    wait_user_exits(1, exited_before, "futex timeout task");
    assert!(
        crate::task::effective_priority(waiter).is_none(),
        "futex timeout task was not reaped"
    );
    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "futex timeout test leaked frames"
    );
    crate::println!("canq-x86: futex timeout self-test ok: {elapsed} ticks");
}

/// A PI condvar wake: WAIT_REQUEUE_PI sleeps on the condition, the signaler
/// requeues it to the PI mutex, and the waiter returns with the mutex held.
unsafe fn requeue_self_test(source: &mut dyn FrameSource, kernel_root: u64, cpu: usize) {
    if cpu == 0 {
        crate::println!("canq-x86: PI requeue self-test skipped (no AP)");
        return;
    }
    let stats_before = crate::frames::stats();
    let as_ptr = USER_AS.get();
    let image = build_image(source, kernel_root, requeue_code());
    install_aspace(as_ptr, image.root);

    USER_EXITS.store(0, Ordering::Release);
    let exited_before = crate::task::exited();
    let rsp = USER_STACK_TOP - 16;
    let waiter = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        crate::task::PRIO_NORMAL,
    );
    wait_pi_word(image.root, 0x0c, 1, "PI requeue waiter attempt");
    let signaler = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        2,
        image.root,
        as_ptr,
        crate::task::PRIO_HIGH,
    );
    wait_pi_word(image.root, 0x18, 1, "PI requeue signaler");
    wait_pi_word(image.root, 0x14, 1, "PI requeue acquire");
    let word = pi_data_word(image.root, 0x30);
    assert!(
        word & FUTEX_TID_MASK != 0,
        "PI requeue waiter did not acquire the mutex: {word:#x}"
    );
    assert!(
        word & FUTEX_OWNER_DIED == 0,
        "PI requeue unexpectedly reported OWNER_DIED: {word:#x}"
    );
    wait_user_exits(2, exited_before, "PI requeue tasks");
    for task in [waiter, signaler] {
        assert!(
            crate::task::effective_priority(task).is_none(),
            "PI requeue task was not reaped"
        );
    }

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "PI requeue test leaked frames"
    );
    crate::println!("canq-x86: PI requeue self-test ok: word={word:#x}");
}

/// A PI owner exits with no waiter; a late locker must acquire with
/// EOWNERDEAD and see the OWNER_DIED bit.
unsafe fn pi_dead_self_test(source: &mut dyn FrameSource, kernel_root: u64, cpu: usize) {
    if cpu == 0 {
        crate::println!("canq-x86: PI dead-owner self-test skipped (no AP)");
        return;
    }
    let stats_before = crate::frames::stats();
    let as_ptr = USER_AS.get();
    let image = build_image(source, kernel_root, pi_dead_code());
    install_aspace(as_ptr, image.root);

    USER_EXITS.store(0, Ordering::Release);
    let mut exited_before = crate::task::exited();
    let rsp = USER_STACK_TOP - 16;
    let owner = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        1,
        image.root,
        as_ptr,
        crate::task::PRIO_NORMAL,
    );
    wait_pi_word(image.root, 8, 1, "PI dead owner lock");
    wait_user_exits(1, exited_before, "PI dead owner");
    exited_before = crate::task::exited();
    let late = crate::task::spawn_user_on_prio(
        cpu,
        USER_CODE_BASE,
        rsp,
        2,
        image.root,
        as_ptr,
        crate::task::PRIO_NORMAL,
    );
    wait_pi_word(image.root, 0x0c, 1, "PI dead late attempt");
    wait_pi_word(image.root, 0x14, 1, "PI dead late acquire");
    let word = pi_data_word(image.root, 0x30);
    assert!(
        word & FUTEX_OWNER_DIED != 0,
        "PI dead-owner locker did not observe OWNER_DIED: {word:#x}"
    );
    wait_user_exits(1, exited_before, "PI dead late task");
    for task in [owner, late] {
        assert!(
            crate::task::effective_priority(task).is_none(),
            "PI dead-owner task was not reaped"
        );
    }

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "PI dead-owner test leaked frames"
    );
    crate::println!("canq-x86: PI dead-owner self-test ok: word={word:#x}");
}

unsafe fn pi_test_insert(key: PiKey) -> usize {
    let _guard = PI_LOCK.lock();
    let table = &mut *PI_FUTEX.get();
    table
        .get_or_create(key, USER_DATA_BASE, None, 1, false)
        .expect("PI test table full")
}

/// Two page-table roots mapping one physical data page must produce the same
/// shared key and find the same PI table entry.
unsafe fn shared_key_self_test(source: &mut dyn FrameSource, kernel_root: u64) {
    let stats_before = crate::frames::stats();
    let image_a = build_image(source, kernel_root, basic_code());
    let image_b = build_image(source, kernel_root, basic_code());

    crate::frames::share_frame(image_a.data_frame)
        .expect("shared key test: share data frame");
    let flags = walk(image_b.root, USER_DATA_BASE, HHDM_BASE)
        .expect("shared key test: data mapping")
        .flags;
    assert!(
        remap_4k(
            image_b.root,
            USER_DATA_BASE,
            HHDM_BASE,
            image_a.data_frame,
            flags,
        ),
        "shared key test: remap failed"
    );
    crate::frames::free_frame(image_b.data_frame)
        .expect("shared key test: free replaced data frame");

    let id_a = crate::mm::user_page_identity_root(image_a.root, USER_DATA_BASE)
        .expect("shared key test: identity A");
    let id_b = crate::mm::user_page_identity_root(image_b.root, USER_DATA_BASE)
        .expect("shared key test: identity B");
    assert_eq!(id_a, id_b, "shared key page identity differs");
    let key_a = pi_key_shared(image_a.root, USER_DATA_BASE, id_a.0, id_a.1);
    let key_b = pi_key_shared(image_b.root, USER_DATA_BASE, id_b.0, id_b.1);
    assert_eq!(key_a, key_b, "shared PI keys differ across roots");

    let index = pi_test_insert(key_a);
    {
        let _guard = PI_LOCK.lock();
        let table = &mut *PI_FUTEX.get();
        assert_eq!(
            pi_find_key_locked(key_b),
            Some(index),
            "shared PI key did not find the other root's entry"
        );
        table.clear(index);
    }

    crate::page_table::teardown_user(image_a.root, HHDM_BASE);
    crate::page_table::teardown_user(image_b.root, HHDM_BASE);
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "shared key test leaked frames"
    );
    crate::println!("canq-x86: shared-key cross-root self-test ok: page={:#x}", id_a.0);
}

/// `pi_forget_root`, used by exec before replacing the old page tables, must
/// drop only that root's private entries; other roots and shared entries stay.
unsafe fn pi_root_forget_self_test(source: &mut dyn FrameSource, kernel_root: u64) {
    let stats_before = crate::frames::stats();
    let image_a = build_image(source, kernel_root, basic_code());
    let image_b = build_image(source, kernel_root, basic_code());
    let id_a = crate::mm::user_page_identity_root(image_a.root, USER_DATA_BASE)
        .expect("root forget test: identity");
    let private_a = pi_key_private(image_a.root, USER_DATA_BASE);
    let private_b = pi_key_private(image_b.root, USER_DATA_BASE);
    let shared = pi_key_shared(image_a.root, USER_DATA_BASE, id_a.0, id_a.1);
    let index_a = pi_test_insert(private_a);
    let index_b = pi_test_insert(private_b);
    let index_s = pi_test_insert(shared);

    pi_forget_root(image_a.root);
    {
        let _guard = PI_LOCK.lock();
        let table = &mut *PI_FUTEX.get();
        assert_eq!(pi_find_key_locked(private_a), None, "private root entry survived");
        assert_eq!(
            pi_find_key_locked(private_b),
            Some(index_b),
            "unrelated private root entry was removed"
        );
        assert_eq!(
            pi_find_key_locked(shared),
            Some(index_s),
            "shared entry was removed by root teardown"
        );
        table.clear(index_a);
        table.clear(index_b);
        table.clear(index_s);
    }

    crate::page_table::teardown_user(image_a.root, HHDM_BASE);
    crate::page_table::teardown_user(image_b.root, HHDM_BASE);
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "PI root-forget test leaked frames"
    );
    crate::println!("canq-x86: PI root-forget self-test ok");
}

unsafe fn wait_user_exits(count: u64, exited_before: u64, what: &str) {
    // USER_EXITS also counts grandchildren (for example the command run by
    // BusyBox sh), so it can reach the expected count before the init process
    // has reaped its own last child.  Requiring no live processes as well
    // makes the checks below observe the final counters.
    let start = cpu::rdtsc();
    while USER_EXITS.load(Ordering::Acquire) < count || crate::proc::live_count() != 0 {
        if cpu::rdtsc().wrapping_sub(start) > 15_000_000_000 {
            panic!("{what}: timeout waiting for exits");
        }
        crate::task::yield_now();
    }
    let start = cpu::rdtsc();
    while crate::task::exited().wrapping_sub(exited_before) < count {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            break;
        }
        crate::task::yield_now();
    }
    assert!(
        crate::task::exited().wrapping_sub(exited_before) >= count,
        "{what}: user tasks were not reaped"
    );
    // A parentless process is released from the scheduler's reap path; wait
    // for that deferred address-space teardown before checking its frames.
    let start = cpu::rdtsc();
    while crate::mm::deferred_busy() {
        if cpu::rdtsc().wrapping_sub(start) > 10_000_000_000 {
            panic!("{what}: deferred address-space teardown did not finish");
        }
        unsafe {
            crate::mm::run_deferred();
        }
        crate::task::yield_now();
    }
}

/// Run a fork-copy COW pair and then a pair of threads sharing one address
/// space, on the BSP and an AP when available.
///
/// # Safety
/// Must run with the kernel PML4 active, the GDT/TSS/IDT ready, and the BSP
/// per-CPU state initialized.
pub unsafe fn run(source: &mut dyn FrameSource, kernel_root: u64) -> ! {
    if !cpu::cpu_has_syscall() {
        crate::println!("canq-x86: CPU does not support SYSCALL/SYSRET");
        cpu::halt();
    }

    // Timer preemption must stay enabled while kernel tasks wait for user
    // tasks.  A blocked user task is resumed by a timer or IPI, and the
    // kernel context it returns to must not keep interrupts disabled.
    cpu::interrupts_enable();

    path_normalize_tests();

    if let Some(archive) = crate::initramfs() {
        crate::vfs::init(archive);
        crate::println!("canq-x86: vfs ready: {} files", crate::vfs::count());
        crate::persist::load();
    }

    let stats_before = crate::frames::stats();
    let child_cpu = if crate::smp::online() > 0 { 1 } else { 0 };
    let user_rsp = USER_STACK_TOP - 16;
    let as_ptr = USER_AS.get();

    // Phase 1: fork-copy, separate user page-table roots.
    let image = build_image(source, kernel_root, basic_code());
    install_aspace(as_ptr, image.root);
    let shadow = SHADOW_AS.get();
    *shadow = AddressSpace::EMPTY;
    assert!(
        (*as_ptr).fork_copy(source, &mut *shadow),
        "user fork_copy failed"
    );

    USER_EXITS.store(0, Ordering::Release);
    let preempt_before = crate::task::preemptions();
    let ap_switches_before = crate::task::cpu_switches(child_cpu);
    let cow_before = crate::mm::cow_faults();
    let exited_before = crate::task::exited();

    let parent_task = crate::task::spawn_user(USER_CODE_BASE, user_rsp, 0, image.root, as_ptr);
    let child_task = crate::task::spawn_user_on(
        child_cpu,
        USER_CODE_BASE,
        user_rsp,
        0,
        (*shadow).root,
        shadow,
    );
    crate::println!(
        "canq-x86: user PML4={:#x} shadow={:#x} pages={} code={USER_CODE_BASE:#x} rsp={user_rsp:#x} tasks={parent_task},{child_task} cpus=0,{child_cpu}",
        image.root,
        (*shadow).root,
        image.pages
    );
    crate::println!("canq-x86: entering user mode");

    wait_user_exits(2, exited_before, "fork user tasks");

    let user_preemptions = crate::task::preemptions() - preempt_before;
    let ap_user_switches =
        crate::task::cpu_switches(child_cpu).wrapping_sub(ap_switches_before);
    let user_cow = crate::mm::cow_faults() - cow_before;
    assert!(user_preemptions > 0, "timer did not preempt the user tasks");
    if child_cpu != 0 {
        // A lone CPU-bound task is not preempted; the timer only has to run
        // it.  The switch proves the child actually executed on the AP.
        assert!(
            ap_user_switches > 0,
            "AP user task did not run on the AP"
        );
    }
    assert_eq!(
        user_cow, 4,
        "unexpected user COW fault count (data + stack pages)"
    );
    let user_smp = if child_cpu != 0 { "yes" } else { "no" };

    let parent_data =
        walk((*as_ptr).root, USER_DATA_BASE, HHDM_BASE).expect("parent data page missing");
    let child_data =
        walk((*shadow).root, USER_DATA_BASE, HHDM_BASE).expect("child data page missing");
    let parent_pa = parent_data.phys & PTE_ADDR_MASK;
    let child_pa = child_data.phys & PTE_ADDR_MASK;
    assert_ne!(parent_pa, child_pa, "COW pages were not isolated");
    assert!(parent_data.flags & PTE_WRITE != 0 && parent_data.flags & PTE_COW == 0);
    assert!(child_data.flags & PTE_WRITE != 0 && child_data.flags & PTE_COW == 0);
    // The original data frame may already have been recycled by the buddy
    // allocator for an unrelated page after both COW copies released it.
    // What matters is that neither live root still maps it.
    assert_ne!(parent_pa, image.data_frame, "parent still maps the COW source");
    assert_ne!(child_pa, image.data_frame, "child still maps the COW source");
    assert_eq!(
        ptr::read_volatile((HHDM_BASE + parent_pa) as *const u8),
        0x42
    );
    assert_eq!(
        ptr::read_volatile((HHDM_BASE + child_pa) as *const u8),
        0x42
    );

    (*as_ptr).destroy();
    (*shadow).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_before,
        "fork user test leaked frames"
    );

    crate::println!(
        "canq-x86: user mode ok (exit syscall), lapic ticks={}, pit ticks={}, cow_faults={user_cow}, user_preemptions={user_preemptions}, ap_user_switches={ap_user_switches}, user_smp={user_smp}",
        crate::apic::ticks(),
        crate::apic::pit_ticks()
    );

    pi_futex_self_test(source, kernel_root, child_cpu);
    pi_chain_self_test(source, kernel_root, child_cpu);
    pi_exit_self_test(source, kernel_root, child_cpu);
    pi_many_self_test(source, kernel_root, child_cpu);
    robust_self_test(source, kernel_root, child_cpu);
    requeue_self_test(source, kernel_root, child_cpu);
    timed_wait_self_test(source, kernel_root, child_cpu);
    pi_timed_self_test(source, kernel_root, child_cpu);
    pi_dead_self_test(source, kernel_root, child_cpu);
    shared_key_self_test(source, kernel_root);
    pi_root_forget_self_test(source, kernel_root);

    // Phase 2: two threads share one root and one AddressSpace.
    let stats_same_before = crate::frames::stats();
    let shared = build_image(source, kernel_root, basic_code());
    install_aspace(as_ptr, shared.root);

    USER_EXITS.store(0, Ordering::Release);
    let same_preempt_before = crate::task::preemptions();
    let same_ap_switches_before = crate::task::cpu_switches(child_cpu);
    let same_cow_before = crate::mm::cow_faults();
    let same_exited_before = crate::task::exited();

    let thread_a = crate::task::spawn_user(USER_CODE_BASE, user_rsp, 0, shared.root, as_ptr);
    let thread_b = crate::task::spawn_user(USER_CODE_BASE, user_rsp, 0, shared.root, as_ptr);
    let migrated = if child_cpu != 0 {
        crate::task::migrate(thread_b, child_cpu)
    } else {
        false
    };
    assert!(
        child_cpu == 0 || migrated,
        "could not migrate the second same-as thread"
    );
    let migration = if migrated { "yes" } else { "no" };
    crate::println!(
        "canq-x86: same-as PML4={:#x} pages={} tasks={thread_a},{thread_b} cpus=0,{child_cpu} migrated={migration}",
        shared.root,
        shared.pages
    );

    wait_user_exits(2, same_exited_before, "same-as tasks");

    let same_preemptions = crate::task::preemptions() - same_preempt_before;
    let same_ap_switches =
        crate::task::cpu_switches(child_cpu).wrapping_sub(same_ap_switches_before);
    let same_cow = crate::mm::cow_faults() - same_cow_before;
    assert!(same_preemptions > 0, "same-as threads were not preempted");
    if child_cpu != 0 {
        assert!(
            same_ap_switches > 0,
            "same-as AP thread did not run on the AP"
        );
    }
    assert_eq!(same_cow, 0, "same-as threads faulted unnecessarily");

    let data = walk((*as_ptr).root, USER_DATA_BASE, HHDM_BASE).expect("same-as data page missing");
    assert_eq!(data.phys & PTE_ADDR_MASK, shared.data_frame);
    assert!(data.flags & PTE_WRITE != 0 && data.flags & PTE_COW == 0);
    assert_eq!(
        crate::frames::refs(shared.data_frame),
        1,
        "same-as data frame was unexpectedly shared"
    );
    assert_eq!(
        ptr::read_volatile((HHDM_BASE + shared.data_frame) as *const u8),
        0x42
    );

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_same_before,
        "same-as test leaked frames"
    );
    crate::println!(
        "canq-x86: same-as threads ok: root={:#x} tasks={thread_a},{thread_b} cpus=0,{child_cpu} migrated={migration} cow_faults=0 refs=1 preemptions={same_preemptions} ap_switches={same_ap_switches}",
        shared.root
    );

    // Phase 3: user-visible remap with a cross-CPU TLB shootdown.
    let stats_remap_before = crate::frames::stats();
    let remap = build_image(source, kernel_root, remap_code());
    install_aspace(as_ptr, remap.root);

    USER_EXITS.store(0, Ordering::Release);
    let remap_exited_before = crate::task::exited();
    let remapper = crate::task::spawn_user(USER_CODE_BASE, user_rsp, 0, remap.root, as_ptr);
    let reader =
        crate::task::spawn_user_on(child_cpu, USER_CODE_BASE, user_rsp, 1, remap.root, as_ptr);
    crate::println!(
        "canq-x86: user remap PML4={:#x} pages={} tasks={remapper},{reader} cpus=0,{child_cpu}",
        remap.root,
        remap.pages
    );

    wait_user_exits(2, remap_exited_before, "user remap tasks");

    let data = walk((*as_ptr).root, USER_DATA_BASE, HHDM_BASE).expect("remap data page missing");
    let report =
        walk((*as_ptr).root, USER_REPORT_BASE, HHDM_BASE).expect("remap report page missing");
    let data_pa = data.phys & PTE_ADDR_MASK;
    let report_pa = report.phys & PTE_ADDR_MASK;
    assert_eq!(report_pa, remap.report_frame);
    assert_ne!(data_pa, remap.data_frame, "data page was not remapped");
    assert!(data.flags & PTE_WRITE != 0 && data.flags & PTE_COW == 0);
    assert_eq!(
        crate::frames::refs(remap.data_frame),
        0,
        "old data frame still held after remap"
    );
    assert_eq!(ptr::read_volatile((HHDM_BASE + data_pa) as *const u8), 0x43);
    assert_eq!(
        ptr::read_volatile((HHDM_BASE + report_pa) as *const u8),
        0x43,
        "reader did not observe the remapped page"
    );

    (*as_ptr).destroy();
    assert_eq!(
        crate::frames::stats(),
        stats_remap_before,
        "user remap test leaked frames"
    );
    crate::println!(
        "canq-x86: user remap ok: root={:#x} tasks={remapper},{reader} cpus=0,{child_cpu} data=0x43 report=0x43",
        remap.root
    );

    // Phase 4: production process lifecycle (fork, wait, exec, exit).
    let stats_proc_before = crate::frames::stats();
    let process_image = build_image(source, kernel_root, fork_code());
    install_aspace(as_ptr, process_image.root);
    crate::proc::reset_stats();

    USER_EXITS.store(0, Ordering::Release);
    let process_exited_before = crate::task::exited();
    let pid = crate::proc::create(0, process_image.root, as_ptr).expect("process table full");
    let process_task = crate::task::spawn_user_process_on(
        0,
        USER_CODE_BASE,
        user_rsp,
        0,
        process_image.root,
        as_ptr,
        pid,
    );
    crate::println!(
        "canq-x86: process PML4={:#x} pid={pid} task={process_task} fork/wait/exec",
        process_image.root
    );

    wait_user_exits(2, process_exited_before, "process lifecycle");

    assert_eq!(crate::proc::forks(), 1, "fork was not counted");
    assert_eq!(crate::proc::waits(), 1, "wait did not reap the child");
    assert_eq!(crate::proc::execs(), 1, "exec was not counted");
    assert_eq!(
        crate::proc::reaped(),
        2,
        "not all process tasks were reaped"
    );
    assert_eq!(
        crate::proc::last_exit(),
        21,
        "exec image status was not seen"
    );
    assert_eq!(crate::proc::live_count(), 0, "process table entry leaked");
    assert_eq!(
        (*as_ptr).root,
        0,
        "orphan process address space was not reaped"
    );
    assert_eq!(
        crate::frames::stats(),
        stats_proc_before,
        "process lifecycle leaked frames"
    );
    crate::println!(
        "canq-x86: fork/wait/exec ok: pid={pid} forks=1 waits=1 execs=1 statuses=42,21"
    );

    // Phase 5: load /init as ELF64 from the Limine initramfs.
    let archive = crate::initramfs().unwrap_or_else(|| panic!("initramfs module missing"));
    let init_elf = crate::initramfs::lookup(archive, b"init")
        .unwrap_or_else(|| panic!("initramfs has no init"));
    let stats_elf_before = crate::frames::stats();
    let loaded = unsafe {
        crate::elf::load(
            source,
            kernel_root,
            init_elf,
            b"/init",
            &crate::elf::StringTable::EMPTY,
            &crate::elf::StringTable::EMPTY,
        )
    }
    .unwrap_or_else(|error| panic!("ELF init load failed: {error}"));
    let elf_root = loaded.aspace.root;
    let elf_entry = loaded.entry;
    let elf_stack = loaded.stack;
    let elf_as = ELF_AS.get();
    *elf_as = loaded.aspace;

    crate::proc::reset_stats();
    USER_EXITS.store(0, Ordering::Release);
    let elf_exited_before = crate::task::exited();
    let elf_pid = crate::proc::create(0, elf_root, elf_as).expect("process table full for init");
    let elf_task =
        crate::task::spawn_user_process_on(0, elf_entry, elf_stack, 0, elf_root, elf_as, elf_pid);
    crate::println!(
        "canq-x86: ELF init PML4={elf_root:#x} pid={elf_pid} task={elf_task} entry={elf_entry:#x} rsp={elf_stack:#x} bytes={}",
        init_elf.len()
    );

    if crate::vfs::lookup(b"/desktop").is_some() {
        DESKTOP_MODE.store(true, Ordering::Relaxed);
        crate::println!("canq-x86: desktop init started pid={elf_pid}");
        crate::task::idle();
    }

    let has_busybox = crate::vfs::lookup(b"/bin/busybox").is_some();
    let has_dyn_busybox = crate::vfs::lookup(b"/bin/busybox.dyn").is_some()
        && crate::vfs::lookup(b"/lib/ld-musl-x86_64.so.1").is_some();
    let has_jq = crate::vfs::lookup(b"/usr/bin/jq").is_some();
    let extra = has_busybox as u64 * 2 + has_dyn_busybox as u64 + has_jq as u64;
    let expected_exits = 3 + extra;
    // /hello, the fault child, the stop/continue job child, the
    // process-group, session and PTY job-control children, the TOSTOP
    // writer, the tkill helper, the spin-signal child and the SIGSEGV
    // handler child.
    let expected_forks = 10 + extra;
    let expected_waits = 10 + extra;
    wait_user_exits(expected_exits, elf_exited_before, "ELF init");
    assert_eq!(
        crate::proc::forks(),
        expected_forks,
        "ELF init forks were not counted"
    );
    assert_eq!(
        crate::proc::waits(),
        expected_waits,
        "ELF init did not reap all children"
    );
    assert_eq!(crate::proc::last_exit(), 42, "ELF init exit status");
    assert_eq!(crate::proc::live_count(), 0, "ELF init process leaked");
    assert_eq!((*elf_as).root, 0, "ELF init address space was not reaped");
    assert_eq!(
        crate::frames::stats(),
        stats_elf_before,
        "ELF init leaked frames"
    );
    crate::println!("canq-x86: ELF init ok: pid={elf_pid} entry={elf_entry:#x} status=42");

    if trace::enabled() {
        trace::dump();
    }
    crate::println!("canq-x86: boot stage trace complete");
    cpu::halt()
}
