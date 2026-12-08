//! Ring-3 test tasks and the x86_64 syscall entry path.
//!
//! User programs use the Linux x86_64 syscall ABI.  The current test images
//! exercise `write`, `getpid`, `fork`, `execve`, `wait4` and
//! `exit`/`exit_group`; `execve` resolves against an embedded image registry
//! until an initramfs VFS exists.

use core::arch::{asm, global_asm};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
const SYS_SETITIMER: u64 = 38;
const SYS_SCHED_GETAFFINITY: u64 = 204;
const SYS_SCHED_SETAFFINITY: u64 = 203;
const SYS_MEMBARRIER: u64 = 324;
const SYS_SET_ROBUST_LIST: u64 = 273;
const SYS_GETRANDOM: u64 = 318;
const SYS_SCHED_YIELD: u64 = 24;
const SYS_GETPID: u64 = 39;
const SYS_CLONE: u64 = 56;
const SYS_KILL: u64 = 62;
const SYS_FORK: u64 = 57;
const SYS_EXECVE: u64 = 59;
const SYS_EXIT: u64 = 60;
const SYS_WAIT4: u64 = 61;
const SYS_GETTID: u64 = 186;
const SYS_TKILL: u64 = 200;
const SYS_TGKILL: u64 = 234;
const SYS_EPOLL_WAIT: u64 = 232;
const SYS_EPOLL_PWAIT: u64 = 281;
const SYS_EPOLL_CTL: u64 = 233;
const SYS_ACCEPT4: u64 = 288;
const SYS_EPOLL_CREATE1: u64 = 291;
const SYS_PRLIMIT64: u64 = 302;
const SYS_PSELECT6: u64 = 270;
const SYS_PIPE2: u64 = 293;
const SYS_FUTEX: u64 = 202;
const SYS_GETDENTS64: u64 = 217;
const SYS_EXIT_GROUP: u64 = 231;
const SYS_OPENAT: u64 = 257;
const SYS_UNLINKAT: u64 = 263;
const SYS_DUP3: u64 = 292;
const SYS_MKDIRAT: u64 = 258;
const SYS_NEWFSTATAT: u64 = 262;
const SYS_CANQ_REMAP: u64 = 4096;
const SYS_CANQ_TRACE_DUMP: u64 = 4097;

const CLONE_VM: u64 = 0x0000_0100;
const CLONE_SIGHAND: u64 = 0x0000_0800;
const CLONE_THREAD: u64 = 0x0001_0000;
const CLONE_SETTLS: u64 = 0x0008_0000;
const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
const CLONE_CHILD_SETTID: u64 = 0x0100_0000;

const FUTEX_WAIT: u64 = 0;
const FUTEX_WAKE: u64 = 1;
const FUTEX_WAIT_BITSET: u64 = 9;
const FUTEX_WAKE_BITSET: u64 = 10;
const FUTEX_BITSET_MATCH_ANY: u32 = 0xffff_ffff;

const AT_FDCWD: i64 = -100;
const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0x40;
const O_EXCL: u64 = 0x80;
const O_TRUNC: u64 = 0x200;
const O_DIRECTORY: u64 = 0x1_0000;
const O_NONBLOCK: u64 = 0x800;

const ENOENT: i64 = 2;
const EPERM: i64 = 1;
const ESRCH: i64 = 3;
const EACCES: i64 = 13;
const EEXIST: i64 = 17;
const EBADF: i64 = 9;
const ECHILD: i64 = 10;
const EAGAIN: i64 = 11;
const EAFNOSUPPORT: i64 = 97;
const ENOMEM: i64 = 12;
const ENODEV: i64 = 19;
const EFAULT: i64 = 14;
const ENOEXEC: i64 = 8;
const E2BIG: i64 = 7;
const ENOTDIR: i64 = 20;
const EISDIR: i64 = 21;
const EINVAL: i64 = 22;
const EROFS: i64 = 30;
const ESPIPE: i64 = 29;
const ERANGE: i64 = 34;
const ENOTTY: i64 = 25;
const ENAMETOOLONG: i64 = 36;
const ENOSYS: i64 = 38;
const ETIMEDOUT: i64 = 110;

#[no_mangle]
pub extern "C" fn syscall_dispatch(frame: *mut SyscallFrame) {
    let frame = unsafe { &mut *frame };
    let nr = frame.rax;
    trace::record(trace::SYSCALL_ENTER, nr, frame.rdi, 0);
    let result = match nr {
        SYS_READ => unsafe { sys_read(frame.rdi, frame.rsi, frame.rdx) },
        SYS_WRITE => unsafe { sys_write(frame.rdi, frame.rsi, frame.rdx) },
        SYS_OPEN => unsafe { sys_openat(AT_FDCWD, frame.rdi, frame.rsi, frame.rdx) },
        SYS_OPENAT => unsafe { sys_openat(frame.rdi as i64, frame.rsi, frame.rdx, frame.r10) },
        SYS_CLOSE => sys_close(frame.rdi),
        SYS_FSTAT => unsafe { sys_fstat(frame.rdi, frame.rsi) },
        SYS_NEWFSTATAT => unsafe { sys_fstatat(frame.rdi as i64, frame.rsi, frame.rdx, frame.r10) },
        SYS_LSEEK => unsafe { sys_lseek(frame.rdi, frame.rsi as i64, frame.rdx) },
        SYS_MMAP => unsafe {
            sys_mmap(
                frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9,
            )
        },
        SYS_MPROTECT => unsafe { sys_mprotect(frame.rdi, frame.rsi, frame.rdx) },
        SYS_WRITEV => unsafe { sys_writev(frame.rdi, frame.rsi, frame.rdx) },
        SYS_READV => unsafe { sys_readv(frame.rdi, frame.rsi, frame.rdx) },
        SYS_MUNMAP => unsafe { sys_munmap(frame.rdi, frame.rsi) },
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
        SYS_SET_ROBUST_LIST => 0,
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
        SYS_SHUTDOWN => sys_shutdown(frame.rdi),
        SYS_EPOLL_CREATE1 => sys_epoll_create1(frame.rdi),
        SYS_EPOLL_CTL => unsafe { sys_epoll_ctl(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
        SYS_EPOLL_WAIT => unsafe {
            sys_epoll_wait(frame.rdi, frame.rsi, frame.rdx, frame.r10 as i32)
        },
        SYS_EPOLL_PWAIT => unsafe {
            sys_epoll_wait(frame.rdi, frame.rsi, frame.rdx, frame.r10 as i32)
        },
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
        SYS_UMASK => 0,
        SYS_CHMOD | SYS_FCHMOD | SYS_CHOWN | SYS_FCHOWN | SYS_LCHOWN => 0,
        SYS_GETRLIMIT => unsafe { sys_getrlimit(frame.rdi, frame.rsi) },
        SYS_PRLIMIT64 => unsafe { sys_prlimit64(frame.rdi, frame.rsi, frame.rdx, frame.r10) },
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
        SYS_SETSID => crate::task::current_pid() as i64,
        SYS_SETPGID => 0,
        SYS_GETPGID | SYS_GETSID => crate::task::current_pid() as i64,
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
        SYS_DUP => match crate::proc::fd_dup(crate::task::current_pid(), frame.rdi) {
            Some(fd) => fd as i64,
            None => -EBADF,
        },
        SYS_DUP2 => {
            if crate::proc::fd_dup2(crate::task::current_pid(), frame.rdi, frame.rsi) {
                frame.rsi as i64
            } else {
                -EBADF
            }
        }
        SYS_DUP3 => {
            if frame.rdx & !0x8_0000 != 0 {
                -EINVAL
            } else if crate::proc::fd_dup2(crate::task::current_pid(), frame.rdi, frame.rsi) {
                frame.rsi as i64
            } else {
                -EBADF
            }
        }
        SYS_UNAME => unsafe { sys_uname(frame.rdi) },
        SYS_MKDIR => unsafe { sys_mkdir(frame.rdi) },
        SYS_MKDIRAT => unsafe { sys_mkdir(frame.rsi) },
        SYS_RMDIR => unsafe { sys_unlink(frame.rdi, true) },
        SYS_UNLINK => unsafe { sys_unlink(frame.rdi, false) },
        SYS_UNLINKAT => unsafe { sys_unlink(frame.rsi, frame.rdx & 0x200 != 0) },
        SYS_FCNTL => sys_fcntl(frame.rdi, frame.rsi, frame.rdx),
        SYS_GETCWD => unsafe { sys_getcwd(frame.rdi, frame.rsi) },
        SYS_CHDIR => unsafe { sys_chdir(frame.rdi) },
        SYS_FCHDIR => 0,
        SYS_ACCESS => unsafe { sys_access(frame.rdi) },
        SYS_CLOCK_GETTIME => unsafe { sys_clock_gettime(frame.rdi, frame.rsi) },
        SYS_GETRANDOM => unsafe { sys_getrandom(frame.rdi, frame.rsi, frame.rdx) },
        SYS_CLONE => unsafe { sys_clone(frame) },
        SYS_FORK => unsafe { sys_fork(frame) },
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
        _ => {
            crate::println!(
                "canq-x86: unimplemented syscall {nr} rip={:#x}",
                frame.user_rip
            );
            -ENOSYS
        }
    };

    frame.rax = result as u64;
    unsafe {
        deliver_pending(frame);
    }
    trace::record(trace::SYSCALL_EXIT, nr, frame.rax, 0);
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
            for byte in &chunk[..n] {
                console::putc(*byte);
            }
            done += n as u64;
        }
    }
    done as i64
}

/// Read a NUL-terminated user path into a fixed buffer.
unsafe fn read_path(ptr: u64) -> Result<([u8; 64], usize), i64> {
    if ptr == 0 {
        return Err(-EFAULT);
    }
    let mut buf = [0u8; 64];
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

/// Make a path absolute and collapse repeated slashes.
fn normalize_path(path: &[u8], out: &mut [u8; 64]) -> Result<usize, i64> {
    if path.is_empty() || path.len() >= out.len() {
        return Err(-ENAMETOOLONG);
    }
    let mut len = 0usize;
    if path[0] != b'/' {
        out[0] = b'/';
        len = 1;
    }
    let mut last_slash = len == 1;
    for &byte in path {
        if byte == b'/' {
            if last_slash {
                continue;
            }
            last_slash = true;
        } else {
            last_slash = false;
        }
        if len == out.len() {
            return Err(-ENAMETOOLONG);
        }
        out[len] = byte;
        len += 1;
    }
    while len > 1 && out[len - 1] == b'/' {
        len -= 1;
    }
    if len == 0 {
        out[0] = b'/';
        len = 1;
    }
    Ok(len)
}

unsafe fn resolve_path(ptr: u64, buf: &mut [u8; 64]) -> Result<usize, i64> {
    let (raw, len) = read_path(ptr)?;
    if raw[0] == b'/' {
        return normalize_path(&raw[..len], buf);
    }
    let pid = crate::task::current_pid();
    let mut cwd = [0u8; 64];
    let cwd_len = crate::proc::getcwd(pid, &mut cwd);
    let mut joined = [0u8; 128];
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
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.console {
        return write_console(buf, len);
    }
    if desc.kind == crate::proc::KIND_SOCKET {
        return socket_write(desc.index, buf, len, desc.flags);
    }
    if crate::vfs::is_null(desc.index) || crate::vfs::is_zero(desc.index) {
        return len as i64;
    }
    if crate::vfs::is_fb(desc.index) {
        return -EINVAL;
    }
    if !crate::vfs::is_writable(desc.index) {
        return -EROFS;
    }

    let mut chunk = [0u8; 256];
    let mut done = 0u64;
    while done < len {
        let n = core::cmp::min(chunk.len() as u64, len - done) as usize;
        if !crate::mm::read_user_bytes(buf + done, &mut chunk[..n]) {
            return if done != 0 { done as i64 } else { -EFAULT };
        }
        let written = crate::vfs::write(desc.index, desc.offset + done, &chunk[..n]);
        done += written as u64;
        if written != n {
            break;
        }
    }
    crate::proc::fd_set_offset(pid, fd, desc.offset + done);
    done as i64
}

/// `read(fd, buf, len)` from the read-only initramfs.
unsafe fn sys_read(fd: u64, buf: u64, len: u64) -> i64 {
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.console {
        return 0;
    }
    if desc.kind == crate::proc::KIND_SOCKET {
        return socket_read(desc.index, buf, len, desc.flags);
    }
    if crate::vfs::is_null(desc.index) {
        return 0;
    }
    if crate::vfs::is_zero(desc.index) {
        let chunk = [0u8; 256];
        let mut done = 0u64;
        while done < len {
            let n = core::cmp::min(chunk.len() as u64, len - done) as usize;
            if !crate::mm::write_user_bytes(buf + done, &chunk[..n]) {
                return if done != 0 { done as i64 } else { -EFAULT };
            }
            done += n as u64;
        }
        return done as i64;
    }
    if crate::vfs::is_fb(desc.index) {
        return -EINVAL;
    }
    let Some(data) = crate::vfs::data(desc.index) else {
        return -EBADF;
    };
    if desc.offset as usize >= data.len() {
        return 0;
    }
    let n = core::cmp::min(len, (data.len() - desc.offset as usize) as u64) as usize;
    if !crate::mm::write_user_bytes(buf, &data[desc.offset as usize..desc.offset as usize + n]) {
        return -EFAULT;
    }
    crate::proc::fd_set_offset(pid, fd, desc.offset + n as u64);
    n as i64
}

/// `open/openat(path, flags, mode)`.
unsafe fn sys_openat(_dirfd: i64, path_ptr: u64, flags: u64, _mode: u64) -> i64 {
    let pid = crate::task::current_pid();
    if pid == 0 {
        return -EBADF;
    }
    let mut path = [0u8; 64];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let index = match crate::vfs::lookup(&path[..len]) {
        Some(index) => index,
        None => {
            if flags & O_CREAT == 0 {
                return -ENOENT;
            }
            match crate::vfs::create(&path[..len]) {
                Some(index) => index,
                None => return -EACCES,
            }
        }
    };
    if crate::vfs::is_dir(index) {
        if flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC) != 0 {
            return -EISDIR;
        }
    } else if crate::vfs::is_fb(index) || crate::vfs::is_null(index) || crate::vfs::is_zero(index) {
        if flags & O_DIRECTORY != 0 {
            return -ENOTDIR;
        }
    } else if crate::vfs::is_writable(index) {
        if flags & O_DIRECTORY != 0 {
            return -ENOTDIR;
        }
        if flags & O_TRUNC != 0 {
            crate::vfs::truncate(index);
        }
    } else {
        if flags & O_DIRECTORY != 0 {
            return -ENOTDIR;
        }
        if flags & (O_WRONLY | O_RDWR | O_CREAT | O_EXCL | O_TRUNC) != 0 {
            return -EROFS;
        }
    }
    match crate::proc::fd_alloc(pid, index) {
        Some(fd) => {
            crate::proc::fd_set_flags(pid, fd, flags & O_NONBLOCK);
            fd as i64
        }
        None => -EAGAIN,
    }
}

fn sys_close(fd: u64) -> i64 {
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if !crate::proc::fd_close(pid, fd) {
        return -EBADF;
    }
    crate::net::epoll_forget(pid, fd as i32);
    if crate::proc::fd_refs(desc.kind, desc.index) == 0 {
        if desc.kind == crate::proc::KIND_SOCKET {
            crate::net::close(desc.index);
        } else if desc.kind == crate::proc::KIND_EPOLL {
            crate::net::epoll_close(desc.index);
        }
    }
    0
}

unsafe fn sys_lseek(fd: u64, offset: i64, whence: u64) -> i64 {
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.console || desc.kind != crate::proc::KIND_VFS {
        return -ESPIPE;
    }
    let Some(data) = crate::vfs::data(desc.index) else {
        return -EBADF;
    };
    let base = match whence {
        0 => 0i64,
        1 => desc.offset as i64,
        2 => data.len() as i64,
        _ => return -EINVAL,
    };
    let next = match base.checked_add(offset) {
        Some(next) if next >= 0 && next as usize <= data.len() => next as u64,
        _ => return -EINVAL,
    };
    crate::proc::fd_set_offset(pid, fd, next);
    next as i64
}

fn put_u32(buf: &mut [u8; 144], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(buf: &mut [u8; 144], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn fill_stat(index: u16) -> [u8; 144] {
    let mut stat = [0u8; 144];
    let (mode, size) = if crate::vfs::is_dir(index) {
        (0o040755u32, 0u64)
    } else if crate::vfs::is_fb(index) || crate::vfs::is_null(index) || crate::vfs::is_zero(index) {
        (0o020666u32, 0u64)
    } else {
        (
            0o100644u32,
            crate::vfs::data(index).map_or(0, |data| data.len() as u64),
        )
    };
    put_u64(&mut stat, 0, 0); // st_dev
    put_u64(&mut stat, 8, index as u64 + 1); // st_ino
    put_u64(&mut stat, 16, 1); // st_nlink
    put_u32(&mut stat, 24, mode);
    put_u32(&mut stat, 28, 0); // st_uid
    put_u32(&mut stat, 32, 0); // st_gid
    let rdev = if crate::vfs::is_fb(index) {
        29u64 << 8
    } else if crate::vfs::is_null(index) {
        (1u64 << 8) | 3
    } else if crate::vfs::is_zero(index) {
        (1u64 << 8) | 5
    } else {
        0
    };
    put_u64(&mut stat, 40, rdev); // st_rdev
    put_u64(&mut stat, 48, size);
    put_u64(&mut stat, 56, 4096); // st_blksize
    put_u64(&mut stat, 64, (size + 511) / 512);
    stat
}

unsafe fn sys_fstat(fd: u64, stat_ptr: u64) -> i64 {
    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    if desc.console {
        return -EBADF;
    }
    let stat = fill_stat(desc.index);
    if !crate::mm::write_user_bytes(stat_ptr, &stat) {
        return -EFAULT;
    }
    0
}

unsafe fn sys_fstatat(_dirfd: i64, path_ptr: u64, stat_ptr: u64, flags: u64) -> i64 {
    const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
    const AT_EMPTY_PATH: u64 = 0x1000;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return -EINVAL;
    }
    let mut path = [0u8; 64];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let Some(index) = crate::vfs::lookup(&path[..len]) else {
        return -ENOENT;
    };
    let stat = fill_stat(index);
    if !crate::mm::write_user_bytes(stat_ptr, &stat) {
        return -EFAULT;
    }
    0
}

unsafe fn sys_ioctl(fd: u64, request: u64, arg: u64) -> i64 {
    const FBIOGET_VSCREENINFO: u64 = 0x4600;
    const FBIOPUT_VSCREENINFO: u64 = 0x4601;
    const FBIOGET_FSCREENINFO: u64 = 0x4602;

    let pid = crate::task::current_pid();
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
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
    let mut path = [0u8; 64];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    match crate::vfs::create_dir(&path[..len]) {
        Some(_) => 0,
        None => -EEXIST,
    }
}

unsafe fn sys_unlink(path_ptr: u64, require_dir: bool) -> i64 {
    let mut path = [0u8; 64];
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
    let Some(desc) = crate::proc::fd_get(pid, fd) else {
        return -EBADF;
    };
    match cmd {
        0 => match crate::proc::fd_dup(pid, fd) {
            Some(new_fd) => new_fd as i64,
            None => -EAGAIN,
        },
        1 => 0,                       // F_GETFD
        2 => 0,                       // F_SETFD
        3 => (desc.flags | 2) as i64, // F_GETFL: O_RDWR
        4 => {
            let flags = (desc.flags & !O_NONBLOCK) | (arg & O_NONBLOCK);
            if crate::proc::fd_set_flags(pid, fd, flags) {
                0
            } else {
                -EBADF
            }
        }
        5 | 6 | 7 | 8 | 9 | 10 => 0,
        _ => -EINVAL,
    }
}

unsafe fn sys_readlink(path_ptr: u64, buf: u64, size: u64) -> i64 {
    let mut path = [0u8; 64];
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
    let mut cwd = [0u8; 64];
    let len = crate::proc::getcwd(pid, &mut cwd);
    if len + 1 > size as usize {
        return -ERANGE;
    }
    let mut out = [0u8; 65];
    out[..len].copy_from_slice(&cwd[..len]);
    if !crate::mm::write_user_bytes(ptr, &out[..len + 1]) {
        return -EFAULT;
    }
    (len + 1) as i64
}

unsafe fn sys_chdir(path_ptr: u64) -> i64 {
    let mut path = [0u8; 64];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let Some(index) = crate::vfs::lookup(&path[..len]) else {
        return -ENOENT;
    };
    if !crate::vfs::is_dir(index) {
        return -ENOTDIR;
    }
    if crate::proc::setcwd(crate::task::current_pid(), &path[..len]) {
        0
    } else {
        -ENAMETOOLONG
    }
}

unsafe fn sys_access(path_ptr: u64) -> i64 {
    let mut path = [0u8; 64];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    if crate::vfs::lookup(&path[..len]).is_some() {
        0
    } else {
        -ENOENT
    }
}

unsafe fn sys_getrlimit(_resource: u64, ptr: u64) -> i64 {
    if ptr == 0 {
        return -EFAULT;
    }
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&(8 * 1024 * 1024u64).to_ne_bytes());
    raw[8..16].copy_from_slice(&(8 * 1024 * 1024u64).to_ne_bytes());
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

const POLLIN: u32 = 1;
const POLLOUT: u32 = 4;
const POLLNVAL: u32 = 0x20;

unsafe fn socket_read(index: u16, buf: u64, len: u64, flags: u64) -> i64 {
    if len == 0 {
        return 0;
    }
    let mut chunk = [0u8; 4096];
    loop {
        let want = core::cmp::min(chunk.len() as u64, len) as usize;
        let n = crate::net::recv(index, &mut chunk[..want]);
        if n == -crate::net::EAGAIN {
            if flags & O_NONBLOCK != 0 {
                return -EAGAIN;
            }
            crate::task::yield_now();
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
        let index = crate::net::accept(desc.index);
        if index >= 0 {
            let Some(new_fd) =
                crate::proc::fd_alloc_kind(pid, index as u16, crate::proc::KIND_SOCKET)
            else {
                return -ENOMEM;
            };
            if flags & O_NONBLOCK != 0 {
                crate::proc::fd_set_flags(pid, new_fd, O_NONBLOCK);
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
        crate::task::yield_now();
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
    header[40..48].copy_from_slice(&0u64.to_ne_bytes());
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
    let Some((first, second)) = crate::net::socketpair(domain as u16, kind as u16) else {
        return -EAFNOSUPPORT;
    };
    let pid = crate::task::current_pid();
    let Some(fd0) = crate::proc::fd_alloc_kind(pid, first, crate::proc::KIND_SOCKET) else {
        return -ENOMEM;
    };
    let Some(fd1) = crate::proc::fd_alloc_kind(pid, second, crate::proc::KIND_SOCKET) else {
        return -ENOMEM;
    };
    let mut pair = [0u8; 8];
    pair[0..4].copy_from_slice(&(fd0 as i32).to_ne_bytes());
    pair[4..8].copy_from_slice(&(fd1 as i32).to_ne_bytes());
    if !crate::mm::write_user_bytes(sv, &pair) {
        return -EFAULT;
    }
    0
}

fn sys_shutdown(fd: u64) -> i64 {
    let pid = crate::task::current_pid();
    match socket_fd(pid, fd) {
        Ok(_) => 0,
        Err(error) => error,
    }
}

unsafe fn sys_setsockopt(fd: u64, _level: u64, _name: u64, _value: u64, _len: u64) -> i64 {
    let pid = crate::task::current_pid();
    match socket_fd(pid, fd) {
        Ok(_) => 0,
        Err(error) => error,
    }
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

fn sys_epoll_create1(_flags: u64) -> i64 {
    let pid = crate::task::current_pid();
    let index = crate::net::epoll_create(pid);
    if index < 0 {
        return index;
    }
    match crate::proc::fd_alloc_kind(pid, index as u16, crate::proc::KIND_EPOLL) {
        Some(fd) => fd as i64,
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
    let mut ready = 0;
    if events & POLLIN != 0 {
        ready |= POLLIN;
    }
    if events & POLLOUT != 0 {
        ready |= POLLOUT;
    }
    ready
}

#[derive(Clone, Copy)]
struct PollFd {
    fd: i32,
    events: u16,
    revents: u16,
}

unsafe fn poll_wait(fds: &mut [PollFd], timeout_ms: i32) -> i32 {
    let pid = crate::task::current_pid();
    let deadline = if timeout_ms < 0 {
        None
    } else {
        let ticks = crate::apic::pit_ticks();
        Some(ticks + (timeout_ms as u64 + 9) / 10)
    };
    loop {
        let mut count = 0;
        for entry in fds.iter_mut() {
            entry.revents = 0;
            if entry.fd < 0 {
                continue;
            }
            let ready = ready_mask(pid, entry.fd as i64, entry.events as u32);
            entry.revents = ready as u16;
            if ready != 0 {
                count += 1;
            }
        }
        if count != 0 {
            return count;
        }
        if let Some(deadline) = deadline {
            if crate::apic::pit_ticks() >= deadline {
                return 0;
            }
        }
        crate::task::yield_now();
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
        fds[index] = PollFd {
            fd: i32::from_ne_bytes(raw[0..4].try_into().unwrap()),
            events: u16::from_ne_bytes(raw[4..6].try_into().unwrap()),
            revents: 0,
        };
    }
    if nfds == 0 {
        if timeout_ms > 0 {
            let start = crate::apic::pit_ticks();
            while crate::apic::pit_ticks() < start + (timeout_ms as u64 + 9) / 10 {
                crate::task::yield_now();
            }
        }
        return 0;
    }
    let ready = poll_wait(&mut fds[..nfds as usize], timeout_ms);
    for index in 0..nfds as usize {
        let mut raw = [0u8; 8];
        raw[0..4].copy_from_slice(&fds[index].fd.to_ne_bytes());
        raw[4..6].copy_from_slice(&fds[index].events.to_ne_bytes());
        raw[6..8].copy_from_slice(&fds[index].revents.to_ne_bytes());
        if !crate::mm::write_user_bytes(fds_ptr + index as u64 * 8, &raw) {
            return -EFAULT;
        }
    }
    ready as i64
}

fn tid() -> u64 {
    crate::task::current_tid()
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
        if let Some(deadline) = deadline {
            if crate::apic::pit_ticks() >= deadline {
                return 0;
            }
        }
        crate::task::yield_now();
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
    if pipe2 && flags & O_NONBLOCK != 0 {
        crate::proc::fd_set_flags(pid, fd0, O_NONBLOCK);
        crate::proc::fd_set_flags(pid, fd1, O_NONBLOCK);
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
    let mut sets = [[0u8; 128]; 3];
    for (index, ptr) in [readfds, writefds, exceptfds].iter().enumerate() {
        if *ptr != 0 && !crate::mm::read_user_bytes(*ptr, &mut sets[index]) {
            return -EFAULT;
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

    let mut fds = [PollFd {
        fd: -1,
        events: 0,
        revents: 0,
    }; 128];
    let mut count = 0usize;
    for fd in 0..nfds {
        let mut events = 0u16;
        if sets[0][fd / 8] & (1 << (fd % 8)) != 0 {
            events |= POLLIN as u16;
        }
        if sets[1][fd / 8] & (1 << (fd % 8)) != 0 {
            events |= POLLOUT as u16;
        }
        if sets[2][fd / 8] & (1 << (fd % 8)) != 0 {
            events |= 0;
        }
        if events == 0 {
            continue;
        }
        fds[count] = PollFd {
            fd: fd as i32,
            events,
            revents: 0,
        };
        count += 1;
    }
    if count == 0 {
        if timeout_ms > 0 {
            let start = crate::apic::pit_ticks();
            while crate::apic::pit_ticks() < start + (timeout_ms as u64 + 9) / 10 {
                crate::task::yield_now();
            }
        }
        return 0;
    }
    let ready = poll_wait(&mut fds[..count], timeout_ms);
    let mut result_sets = [[0u8; 128]; 3];
    for entry in fds[..count].iter() {
        let fd = entry.fd as usize;
        if entry.revents as u32 & POLLIN != 0 {
            result_sets[0][fd / 8] |= 1 << (fd % 8);
        }
        if entry.revents as u32 & POLLOUT != 0 {
            result_sets[1][fd / 8] |= 1 << (fd % 8);
        }
    }
    for (index, ptr) in [readfds, writefds, exceptfds].iter().enumerate() {
        if *ptr != 0 && !crate::mm::write_user_bytes(*ptr, &result_sets[index]) {
            return -EFAULT;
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
    let ticks = (ms.max(0) as u64 + 9) / 10;
    while crate::apic::pit_ticks() < start + ticks {
        crate::task::yield_now();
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
    if !crate::vfs::is_dir(desc.index) {
        return -ENOTDIR;
    }
    if count > 4096 {
        return -EINVAL;
    }

    let mut out = [0u8; 512];
    let mut used = 0usize;
    let mut cursor = desc.offset as usize;
    loop {
        let Some(entry) = crate::vfs::child(desc.index, cursor) else {
            break;
        };
        let name_len = entry.name.len();
        let reclen = (19 + name_len + 1 + 7) & !7;
        if used + reclen > count as usize || used + reclen > out.len() {
            break;
        }
        out[used..used + 8].copy_from_slice(&entry.ino.to_le_bytes());
        out[used + 8..used + 16].copy_from_slice(&((cursor + 1) as i64).to_le_bytes());
        out[used + 16..used + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
        out[used + 18] = entry.kind;
        out[used + 19..used + 19 + name_len].copy_from_slice(entry.name);
        out[used + 19 + name_len] = 0;
        used += reclen;
        cursor += 1;
    }
    if used == 0 {
        return 0;
    }
    if !crate::mm::write_user_bytes(buf, &out[..used]) {
        return -EFAULT;
    }
    crate::proc::fd_set_offset(pid, fd, cursor as u64);
    used as i64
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
        crate::task::set_current_blocked(next);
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
    let target = if pid > 0 {
        pid as u64
    } else if pid == 0 || pid == -1 {
        crate::task::current_pid()
    } else {
        return -ESRCH;
    };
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

unsafe fn sys_tkill(tid: u64, sig: u64) -> i64 {
    let _ = tid;
    sys_kill(crate::task::current_pid() as i64, sig)
}

unsafe fn sys_tgkill(tgid: u64, _tid: u64, sig: u64) -> i64 {
    sys_kill(tgid as i64, sig)
}

fn default_ignored(sig: u64) -> bool {
    matches!(sig, 17 | 18 | 23 | 28 | 19 | 20)
}

fn write_frame_u64(base: u64, offset: u64, value: u64) -> bool {
    unsafe { crate::mm::write_user_bytes(base + offset, &value.to_ne_bytes()) }
}

unsafe fn deliver_pending(frame: &mut SyscallFrame) {
    let pid = crate::task::current_pid();
    if pid == 0 {
        return;
    }
    for _ in 0..8 {
        let blocked = crate::task::current_blocked();
        let Some(sig) = crate::proc::take_pending(pid, blocked) else {
            return;
        };
        let action = crate::proc::sigaction(pid, sig);
        if action.handler == SIG_IGN {
            continue;
        }
        if action.handler == SIG_DFL {
            if default_ignored(sig) {
                continue;
            }
            crate::task::exit_current(128 + sig as i64);
        }

        let stack = frame.user_rsp;
        let frame_base = (stack.wrapping_sub(560) & !15).wrapping_sub(8);
        let context = frame_base + 8;
        let info = context + 424;

        let mut ucontext = [0u8; 424];
        let m = UC_MCONTEXT as usize;
        let mut put = |offset: u64, value: u64| {
            ucontext[m + offset as usize..m + offset as usize + 8]
                .copy_from_slice(&value.to_ne_bytes());
        };
        put(0, frame.r8);
        put(8, frame.r9);
        put(16, frame.r10);
        put(24, frame.r11);
        put(32, frame.r12);
        put(40, frame.r13);
        put(48, frame.r14);
        put(56, frame.r15);
        put(64, frame.rdi);
        put(72, frame.rsi);
        put(80, frame.rbp);
        put(88, frame.rbx);
        put(96, frame.rdx);
        put(104, frame.rax);
        put(112, frame.rcx);
        put(120, frame.user_rsp);
        put(128, frame.user_rip);
        put(136, frame.user_rflags);
        ucontext[UC_SIGMASK as usize..UC_SIGMASK as usize + 8]
            .copy_from_slice(&(blocked | action.mask | (1u64 << (sig - 1))).to_ne_bytes());

        let mut siginfo = [0u8; 128];
        siginfo[0..4].copy_from_slice(&(sig as i32).to_ne_bytes());
        siginfo[8..12].copy_from_slice(&0i32.to_ne_bytes());

        if !write_frame_u64(frame_base, 0, action.restorer)
            || !crate::mm::write_user_bytes(context, &ucontext)
            || !crate::mm::write_user_bytes(info, &siginfo)
        {
            crate::task::exit_current(128 + sig as i64);
        }

        frame.user_rip = action.handler;
        frame.user_rsp = frame_base;
        frame.rdi = sig;
        frame.rsi = info;
        frame.rdx = context;
        frame.rax = 0;
        crate::task::set_current_blocked(blocked | action.mask | (1u64 << (sig - 1)));
        return;
    }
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
        if flags & !0x11 == 0 {
            return sys_fork(frame);
        }
        return -EINVAL;
    }
    if flags & (CLONE_VM | CLONE_SIGHAND) != (CLONE_VM | CLONE_SIGHAND) {
        return -EINVAL;
    }
    if child_stack == 0 || child_stack % 16 != 0 {
        return -EINVAL;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() {
        return -EINVAL;
    }
    if !crate::proc::thread_create(pid) {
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

unsafe fn sys_futex(uaddr: u64, op: u64, val: u64, timeout: u64, _uaddr2: u64, val3: u64) -> i64 {
    let aspace = crate::mm::current();
    if aspace.is_null() || uaddr % 4 != 0 {
        return -EINVAL;
    }
    let root = (*aspace).root;
    let cmd = op & 0x7f;

    match cmd {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            if timeout != 0 {
                return -ETIMEDOUT;
            }
            let bitset = if cmd == FUTEX_WAIT_BITSET {
                val3 as u32
            } else {
                FUTEX_BITSET_MATCH_ANY
            };
            let task = crate::task::current_task_id();
            let mut full = false;
            {
                let _guard = FUTEX_LOCK.lock();
                let mut bytes = [0u8; 4];
                if !crate::mm::read_user_bytes(uaddr, &mut bytes) {
                    return -EFAULT;
                }
                if u32::from_ne_bytes(bytes) != val as u32 {
                    return -EAGAIN;
                }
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
            crate::task::block_current();
            0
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
    let pid = crate::task::current_pid();
    if pid == 0 || crate::proc::task_count(pid) != 1 {
        return -EAGAIN;
    }
    let aspace = crate::mm::current();
    if aspace.is_null() || (*aspace).active_elsewhere() {
        return -EAGAIN;
    }

    let mut source = crate::frames::PageSource;
    let Some((child_pid, child)) = crate::proc::fork_child(pid, aspace, &mut source) else {
        return -EAGAIN;
    };

    // The parent's writable pages are now read-only COW entries.
    cpu::write_cr3((*aspace).root);

    let context = frame.fork_context();
    crate::task::save_current_fpu();
    crate::task::spawn_forked_user_on(this_cpu(), context, (*child).root, child, child_pid);
    child_pid as i64
}

/// `wait4(pid, status, options, rusage)`.
unsafe fn sys_wait4(want: i64, status_ptr: u64, options: u64, rusage: u64) -> i64 {
    if options & !1 != 0 {
        return -EINVAL;
    }
    let parent = crate::task::current_pid();
    if parent == 0 {
        return -ECHILD;
    }

    loop {
        match crate::proc::try_wait(parent, want) {
            crate::proc::WaitOutcome::Reaped {
                pid,
                status,
                aspace,
            } => {
                let mut ok = true;
                if status_ptr != 0 {
                    let wait_status = (((status as u64) & 0xff) << 8) as u32;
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
            crate::proc::WaitOutcome::Running => {
                if options & 1 != 0 {
                    return 0;
                }
                crate::task::yield_now();
            }
            crate::proc::WaitOutcome::NoChild => return -ECHILD,
        }
    }
}

/// `execve(path, argv, envp)`: until a VFS exists, resolve the path against
/// the embedded image registry.
unsafe fn sys_execve(path_ptr: u64, argv_ptr: u64, envp_ptr: u64, frame: &mut SyscallFrame) -> i64 {
    let mut path = [0u8; 64];
    let len = match resolve_path(path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let path = &path[..len];
    let argv = match crate::elf::StringTable::read(argv_ptr) {
        Ok(table) => table,
        Err(_) => return -EFAULT,
    };
    let envp = match crate::elf::StringTable::read(envp_ptr) {
        Ok(table) => table,
        Err(_) => return -E2BIG,
    };

    if let Some(index) = crate::vfs::lookup(path) {
        if crate::vfs::is_dir(index) {
            return -EISDIR;
        }
        let Some(data) = crate::vfs::data(index) else {
            return -ENOENT;
        };
        return sys_exec_elf(data, path, &argv, &envp, frame);
    }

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
    crate::proc::note_exec(pid, new_root);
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
unsafe fn setup_syscall_msrs() {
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
pub fn user_fault(vector: u64, error: u64, va: u64, rip: u64) -> ! {
    crate::println!(
        "canq-x86: user fault vector={vector} error={error:#x} va={va:#x} rip={rip:#x}"
    );
    USER_EXITS.fetch_add(1, Ordering::Release);
    crate::task::exit_current(128 + vector as i64)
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

unsafe fn wait_user_exits(count: u64, exited_before: u64, what: &str) {
    let start = cpu::rdtsc();
    while USER_EXITS.load(Ordering::Acquire) < count {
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

    if let Some(archive) = crate::initramfs() {
        crate::vfs::init(archive);
        crate::println!("canq-x86: vfs ready: {} files", crate::vfs::count());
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
    let ap_preempt_before = crate::task::cpu_preemptions(child_cpu);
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
    let ap_user_preemptions =
        crate::task::cpu_preemptions(child_cpu).wrapping_sub(ap_preempt_before);
    let user_cow = crate::mm::cow_faults() - cow_before;
    assert!(user_preemptions > 0, "timer did not preempt the user tasks");
    if child_cpu != 0 {
        assert!(
            ap_user_preemptions > 0,
            "AP user task was not timer-preempted"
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
    assert_eq!(
        crate::frames::refs(image.data_frame),
        0,
        "original data frame still held"
    );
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
        "canq-x86: user mode ok (exit syscall), lapic ticks={}, pit ticks={}, cow_faults={user_cow}, user_preemptions={user_preemptions}, ap_user_preemptions={ap_user_preemptions}, user_smp={user_smp}",
        crate::apic::ticks(),
        crate::apic::pit_ticks()
    );

    // Phase 2: two threads share one root and one AddressSpace.
    let stats_same_before = crate::frames::stats();
    let shared = build_image(source, kernel_root, basic_code());
    install_aspace(as_ptr, shared.root);

    USER_EXITS.store(0, Ordering::Release);
    let same_preempt_before = crate::task::preemptions();
    let same_ap_before = crate::task::cpu_preemptions(child_cpu);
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
    let same_ap_preemptions = crate::task::cpu_preemptions(child_cpu).wrapping_sub(same_ap_before);
    let same_cow = crate::mm::cow_faults() - same_cow_before;
    assert!(same_preemptions > 0, "same-as threads were not preempted");
    if child_cpu != 0 {
        assert!(
            same_ap_preemptions > 0,
            "same-as AP thread was not timer-preempted"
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
        "canq-x86: same-as threads ok: root={:#x} tasks={thread_a},{thread_b} cpus=0,{child_cpu} migrated={migration} cow_faults=0 refs=1 preemptions={same_preemptions}",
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
        loop {
            crate::task::yield_now();
        }
    }

    let has_busybox = crate::vfs::lookup(b"/bin/busybox").is_some();
    let has_dyn_busybox = crate::vfs::lookup(b"/bin/busybox.dyn").is_some()
        && crate::vfs::lookup(b"/lib/ld-musl-x86_64.so.1").is_some();
    let has_jq = crate::vfs::lookup(b"/usr/bin/jq").is_some();
    let extra = has_busybox as u64 * 2 + has_dyn_busybox as u64 + has_jq as u64;
    let expected_exits = 3 + extra;
    let expected_forks = 2 + extra;
    let expected_waits = 2 + extra;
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
