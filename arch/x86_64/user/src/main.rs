//! Minimal no_std userland for the x86_64 Canq port.
//!
//! Linked as an ET_EXEC at 0x400000 and loaded from the initramfs.  The
//! current test reads `/motd` through the VFS, forks, execs `/hello` from the
//! initramfs, waits for its status and exits with status 42.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering};

const SYS_READ: u64 = 0;
const SYS_WRITE: u64 = 1;
const SYS_PREAD64: u64 = 17;
const SYS_LSEEK: u64 = 8;
const SYS_FTRUNCATE: u64 = 77;
const SYS_FCNTL: u64 = 72;
const SYS_CHDIR: u64 = 80;
const SYS_FCHDIR: u64 = 81;
const SYS_GETCWD: u64 = 79;
const SYS_CLOSE: u64 = 3;
const SYS_POLL: u64 = 7;
const SYS_IOCTL: u64 = 16;
const SYS_PIPE2: u64 = 293;
const SYS_SOCKET: u64 = 41;
const SYS_CONNECT: u64 = 42;
const SYS_ACCEPT: u64 = 43;
const SYS_BIND: u64 = 49;
const SYS_LISTEN: u64 = 50;
const SYS_SOCKETPAIR: u64 = 53;
const SYS_SHUTDOWN: u64 = 48;
const SYS_EPOLL_CREATE1: u64 = 291;
const SYS_SIGNALFD4: u64 = 282;
const SYS_EVENTFD2: u64 = 290;
const SYS_TIMERFD_CREATE: u64 = 283;
const SYS_TIMERFD_SETTIME: u64 = 286;
const SYS_EPOLL_CTL: u64 = 233;
const SYS_EPOLL_WAIT: u64 = 232;
const SYS_EPOLL_PWAIT2: u64 = 441;
const SYS_SYSINFO: u64 = 99;
const SYS_RT_SIGACTION: u64 = 13;
const SYS_RT_SIGPROCMASK: u64 = 14;
const SYS_MMAP: u64 = 9;
const SYS_MPROTECT: u64 = 10;
const SYS_MUNMAP: u64 = 11;
const SYS_BRK: u64 = 12;
const SYS_CLONE: u64 = 56;
const SYS_FORK: u64 = 57;
const SYS_EXECVE: u64 = 59;
const SYS_KILL: u64 = 62;
const SYS_WAIT4: u64 = 61;
const SYS_EXIT: u64 = 60;
const SYS_FUTEX: u64 = 202;
const SYS_EXIT_GROUP: u64 = 231;
const SYS_NANOSLEEP: u64 = 35;
const SYS_GETPID: u64 = 39;
const SYS_GETTID: u64 = 186;
const SYS_TKILL: u64 = 200;
const SYS_TGKILL: u64 = 234;
const SYS_SETPGID: u64 = 109;
const SYS_GETPGID: u64 = 121;
const SYS_GETSID: u64 = 124;
const SYS_SETSID: u64 = 112;
const SYS_OPENAT: u64 = 257;
const SYS_MKDIR: u64 = 83;
const SYS_RMDIR: u64 = 84;
const SYS_UNLINK: u64 = 87;
const SYS_SYMLINK: u64 = 88;

const AT_FDCWD: u64 = (-100i64) as u64;
const PROT_READ: u64 = 1;
const PROT_WRITE: u64 = 2;
const MAP_PRIVATE_ANON: u64 = 0x22;

static THREAD_WORD: AtomicU32 = AtomicU32::new(0);
static SIGNAL_SEEN: AtomicU32 = AtomicU32::new(0);
static TKILL_PIPE: AtomicU32 = AtomicU32::new(0);

global_asm!(
    r#"
    .section .text.entry
    .global _start
_start:
    xor rbp, rbp
    and rsp, -16
    call user_main
    mov edi, eax
    mov eax, 60
    syscall
1:
    jmp 1b
"#
);

global_asm!(
    r#"
    .section .text
    .global signal_restorer
signal_restorer:
    mov rax, 15
    syscall
    ud2
"#
);

extern "C" fn signal_handler(_sig: u64) {
    SIGNAL_SEEN.store(1, Ordering::SeqCst);
}

extern "C" fn thread_kill_handler(_sig: u64) {
    exit(27);
}

extern "C" fn spin_signal_handler(_sig: u64) {
    exit(28);
}

extern "C" fn segv_handler(_sig: u64) {
    exit(29);
}

/// Entry body for the clone child used by the tkill test.  It must not touch
/// the parent's pre-clone stack frame: the clone child starts on a fresh
/// stack, so the function establishes its own frame first.
extern "C" fn tkill_thread_body() -> ! {
    let zero_mask = [0u8; 8];
    let _ = syscall4(
        SYS_RT_SIGPROCMASK,
        2,
        zero_mask.as_ptr() as u64,
        0,
        8,
    );
    let fd = TKILL_PIPE.load(Ordering::SeqCst) as u64;
    let tid = syscall3(SYS_GETTID, 0, 0, 0) as u32;
    let _ = write(fd, &tid.to_ne_bytes());
    let _ = close(fd);
    loop {
        let _ = syscall3(SYS_GETTID, 0, 0, 0);
    }
}

extern "C" {
    fn signal_restorer();
}

fn syscall3(nr: u64, a: u64, b: u64, c: u64) -> i64 {
    let mut result = nr;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") result,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack)
        );
    }
    result as i64
}

fn syscall4(nr: u64, a: u64, b: u64, c: u64, d: u64) -> i64 {
    let mut result = nr;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") result,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            in("r10") d,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack)
        );
    }
    result as i64
}

fn syscall5(nr: u64, a: u64, b: u64, c: u64, d: u64, e: u64) -> i64 {
    let mut result = nr;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") result,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            in("r10") d,
            in("r8") e,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack)
        );
    }
    result as i64
}

fn syscall6(nr: u64, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64 {
    let mut result = nr;
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") result,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            in("r10") d,
            in("r8") e,
            in("r9") f,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack)
        );
    }
    result as i64
}

fn mmap(len: u64, prot: u64) -> i64 {
    syscall6(
        SYS_MMAP,
        0,
        len,
        prot,
        MAP_PRIVATE_ANON,
        (-1i64) as u64,
        0,
    )
}

fn mmap_fd(fd: u64, len: u64, prot: u64, flags: u64) -> i64 {
    syscall6(SYS_MMAP, 0, len, prot, flags, fd, 0)
}

fn mprotect(addr: u64, len: u64, prot: u64) -> i64 {
    syscall3(SYS_MPROTECT, addr, len, prot)
}

fn munmap(addr: u64, len: u64) -> i64 {
    syscall3(SYS_MUNMAP, addr, len, 0)
}

fn brk(addr: u64) -> i64 {
    syscall3(SYS_BRK, addr, 0, 0)
}

fn write_u64(value: u64) -> i64 {
    write_fd_u64(1, value)
}

fn write_fd_u64(fd: u64, mut value: u64) -> i64 {
    let mut buffer = [0u8; 20];
    let mut index = buffer.len();
    if value == 0 {
        index -= 1;
        buffer[index] = b'0';
    }
    while value != 0 {
        index -= 1;
        buffer[index] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    write(fd, &buffer[index..])
}

fn write(fd: u64, bytes: &[u8]) -> i64 {
    syscall3(SYS_WRITE, fd, bytes.as_ptr() as u64, bytes.len() as u64)
}

fn openat(path: &[u8]) -> i64 {
    syscall4(SYS_OPENAT, AT_FDCWD, path.as_ptr() as u64, 0, 0)
}

fn openat_flags(path: &[u8], flags: u64) -> i64 {
    syscall4(SYS_OPENAT, AT_FDCWD, path.as_ptr() as u64, flags, 0)
}

fn ioctl(fd: u64, request: u64, arg: *mut u8) -> i64 {
    syscall3(SYS_IOCTL, fd, request, arg as u64)
}

fn read(fd: u64, bytes: &mut [u8]) -> i64 {
    syscall3(SYS_READ, fd, bytes.as_mut_ptr() as u64, bytes.len() as u64)
}

fn close(fd: u64) -> i64 {
    syscall3(SYS_CLOSE, fd, 0, 0)
}

fn fork() -> i64 {
    syscall3(SYS_FORK, 0, 0, 0)
}

fn execve(path: &[u8], argv: *const u64, envp: *const u64) -> i64 {
    syscall3(
        SYS_EXECVE,
        path.as_ptr() as u64,
        argv as u64,
        envp as u64,
    )
}

fn wait4(pid: i64, status: &mut i32) -> i64 {
    wait4_options(pid, status, 0)
}

fn make_pipe() -> Option<(u64, u64)> {
    let mut pair = [0u8; 8];
    if syscall3(SYS_PIPE2, pair.as_mut_ptr() as u64, 0, 0) != 0 {
        return None;
    }
    Some((
        i32::from_ne_bytes(pair[0..4].try_into().unwrap()) as u64,
        i32::from_ne_bytes(pair[4..8].try_into().unwrap()) as u64,
    ))
}

fn wait4_options(pid: i64, status: &mut i32, options: u64) -> i64 {
    syscall4(
        SYS_WAIT4,
        pid as u64,
        status as *mut i32 as u64,
        options,
        0,
    )
}

fn exit(status: u64) -> ! {
    syscall3(SYS_EXIT_GROUP, status, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    exit(127)
}

#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

fn fail(code: i32, message: &[u8]) -> i32 {
    write(1, message);
    exit(code as u64)
}

#[no_mangle]
pub extern "C" fn user_main() -> i32 {
    write(1, b"canq-user: VFS test starting\n");

    let fd = openat(b"/motd\0");
    if fd < 0 {
        return fail(101, b"canq-user: open /motd failed\n");
    }
    let mut buffer = [0u8; 128];
    let n = read(fd as u64, &mut buffer);
    close(fd as u64);
    if n <= 0 {
        return fail(102, b"canq-user: read /motd failed\n");
    }
    write(1, b"canq-user: motd: ");
    write(1, &buffer[..n as usize]);

    let file_fd = openat(b"/motd\0");
    if file_fd < 0 {
        return fail(111, b"canq-user: reopen /motd failed\n");
    }
    let file_map = mmap_fd(file_fd as u64, 4096, PROT_READ, 2);
    close(file_fd as u64);
    if file_map < 0 {
        write(1, b"canq-user: file mmap ret=");
        write_u64(file_map as u64);
        write(1, b"\n");
        return fail(112, b"canq-user: file mmap failed\n");
    }
    let file_bytes = unsafe { core::slice::from_raw_parts(file_map as *const u8, 7) };
    if file_bytes != b"Welcome" || munmap(file_map as u64, 4096) != 0 {
        return fail(113, b"canq-user: file mmap contents mismatch\n");
    }
    write(1, b"canq-user: file mmap ok\n");

    let fb_fd = openat_flags(b"/dev/fb0\0", 2);
    if fb_fd >= 0 {
        let mut variable = [0u8; 160];
        let mut fixed = [0u8; 80];
        if ioctl(fb_fd as u64, 0x4600, variable.as_mut_ptr()) == 0
            && ioctl(fb_fd as u64, 0x4602, fixed.as_mut_ptr()) == 0
        {
            let width = u32::from_ne_bytes(variable[0..4].try_into().unwrap());
            let height = u32::from_ne_bytes(variable[4..8].try_into().unwrap());
            let line = u32::from_ne_bytes(fixed[48..52].try_into().unwrap());
            let length = (line as u64) * (height as u64);
            let mapping = mmap_fd(fb_fd as u64, length, PROT_READ | PROT_WRITE, 1);
            if mapping > 0 && width > 8 && height > 8 {
                let offset = ((height / 2) * line + (width / 2) * 4) as u64;
                let ptr = (mapping as u64 + offset) as *mut u32;
                unsafe {
                    core::ptr::write_volatile(ptr, 0x00ff_00ff);
                    if core::ptr::read_volatile(ptr) != 0x00ff_00ff {
                        return fail(117, b"canq-user: fbdev readback mismatch\n");
                    }
                }
                munmap(mapping as u64, length);
                write(1, b"canq-user: fbdev ok\n");
            }
        }
        close(fb_fd as u64);
    }

    let tmp_fd = openat_flags(b"/tmp/canq-test\0", 0x42);
    if tmp_fd < 0 {
        return fail(118, b"canq-user: tmpfs create failed\n");
    }
    if write(tmp_fd as u64, b"tmpfs-ok") != 8 {
        return fail(119, b"canq-user: tmpfs write failed\n");
    }
    close(tmp_fd as u64);
    let tmp_fd = openat_flags(b"/tmp/canq-test\0", 0);
    let mut readback = [0u8; 8];
    if tmp_fd < 0 || read(tmp_fd as u64, &mut readback) != 8 || &readback != b"tmpfs-ok" {
        return fail(120, b"canq-user: tmpfs readback failed\n");
    }
    close(tmp_fd as u64);
    if syscall3(
        SYS_SYMLINK,
        b"canq-test\0".as_ptr() as u64,
        b"/tmp/canq-link\0".as_ptr() as u64,
        0,
    ) != 0
    {
        return fail(157, b"canq-user: symlink create failed\n");
    }
    let link_fd = openat_flags(b"/tmp/canq-link\0", 0);
    let mut link_readback = [0u8; 8];
    if link_fd < 0
        || read(link_fd as u64, &mut link_readback) != 8
        || &link_readback != b"tmpfs-ok"
    {
        return fail(158, b"canq-user: symlink open failed\n");
    }
    close(link_fd as u64);
    write(1, b"canq-user: symlink path ok\n");
    if syscall3(SYS_UNLINK, b"/tmp/canq-link\0".as_ptr() as u64, 0, 0) != 0 {
        return fail(159, b"canq-user: symlink unlink failed\n");
    }
    if syscall3(SYS_UNLINK, b"/tmp/canq-test\0".as_ptr() as u64, 0, 0) != 0 {
        return fail(121, b"canq-user: tmpfs unlink failed\n");
    }
    if openat_flags(b"/tmp/canq-test\0", 0) >= 0 {
        return fail(122, b"canq-user: unlinked file still present\n");
    }
    if syscall3(SYS_MKDIR, b"/tmp/canq-dir\0".as_ptr() as u64, 0o755, 0) != 0 {
        return fail(123, b"canq-user: mkdir failed\n");
    }
    if syscall3(SYS_RMDIR, b"/tmp/canq-dir\0".as_ptr() as u64, 0, 0) != 0 {
        return fail(124, b"canq-user: rmdir failed\n");
    }

    // /persist is backed by the virtio-blk disk.  The counter must survive a
    // reboot, which `check.sh` verifies by booting the same disk repeatedly.
    let _ = syscall3(
        SYS_MKDIR,
        b"/persist/keep\0".as_ptr() as u64,
        0o755,
        0,
    );
    let mut persist_count = 0u64;
    let persist_fd = openat(b"/persist/keep/boots\0");
    if persist_fd >= 0 {
        let mut digits = [0u8; 24];
        let n = read(persist_fd as u64, &mut digits);
        close(persist_fd as u64);
        if n < 0 {
            return fail(215, b"canq-user: persist read failed\n");
        }
        for &digit in &digits[..n as usize] {
            if digit.is_ascii_digit() {
                persist_count = persist_count
                    .saturating_mul(10)
                    .saturating_add((digit - b'0') as u64);
            }
        }
    }
    let persist_fd = openat_flags(b"/persist/keep/boots\0", 0x40 | 1 | 0x200);
    if persist_fd < 3 {
        return fail(216, b"canq-user: persist create failed\n");
    }
    let next_count = persist_count + 1;
    if write_fd_u64(persist_fd as u64, next_count) <= 0 {
        return fail(217, b"canq-user: persist write failed\n");
    }
    close(persist_fd as u64);

    let persist_fd = openat(b"/persist/keep/boots\0");
    if persist_fd < 3 {
        return fail(218, b"canq-user: persist reopen failed\n");
    }
    let mut digits = [0u8; 24];
    let n = read(persist_fd as u64, &mut digits);
    close(persist_fd as u64);
    let mut readback = 0u64;
    for &digit in &digits[..n.max(0) as usize] {
        if digit.is_ascii_digit() {
            readback = readback
                .saturating_mul(10)
                .saturating_add((digit - b'0') as u64);
        }
    }
    if n <= 0 || readback != next_count {
        return fail(219, b"canq-user: persist readback failed\n");
    }
    write(1, b"canq-user: persist counter=");
    write_u64(next_count);
    write(1, b"\n");

    let null_fd = openat_flags(b"/dev/null\0", 1);
    if null_fd < 0 || write(null_fd as u64, b"null") != 4 {
        return fail(125, b"canq-user: /dev/null write failed\n");
    }
    close(null_fd as u64);
    let zero_fd = openat_flags(b"/dev/zero\0", 0);
    let mut zeros = [0xaau8; 64];
    if zero_fd < 0 || read(zero_fd as u64, &mut zeros) != 64 || zeros.iter().any(|&byte| byte != 0)
    {
        return fail(126, b"canq-user: /dev/zero read failed\n");
    }
    close(zero_fd as u64);
    write(1, b"canq-user: tmpfs and devices ok\n");

    let thread_stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
    if thread_stack < 0 {
        return fail(127, b"canq-user: thread stack mmap failed\n");
    }
    THREAD_WORD.store(0, Ordering::SeqCst);
    let flags = 0x100 | 0x200 | 0x400 | 0x800 | 0x1_0000;
    let thread = syscall5(
        SYS_CLONE,
        flags,
        thread_stack as u64 + 64 * 1024,
        0,
        0,
        0,
    );
    if thread == 0 {
        THREAD_WORD.store(1, Ordering::SeqCst);
        syscall3(SYS_FUTEX, (&THREAD_WORD as *const AtomicU32) as u64, 1, 1);
        syscall3(SYS_EXIT, 0, 0, 0);
        loop {
            core::hint::spin_loop();
        }
    }
    if thread < 0 {
        return fail(128, b"canq-user: clone failed\n");
    }
    let mut spins = 0u64;
    while THREAD_WORD.load(Ordering::SeqCst) == 0 {
        let rc = syscall3(
            SYS_FUTEX,
            (&THREAD_WORD as *const AtomicU32) as u64,
            0,
            0,
        );
        if rc < 0 && rc != -11 && rc != -4 {
            return fail(129, b"canq-user: futex wait failed\n");
        }
        spins += 1;
        if spins > 10_000_000 {
            return fail(130, b"canq-user: futex wait timed out\n");
        }
    }
    munmap(thread_stack as u64, 64 * 1024);
    write(1, b"canq-user: clone and futex ok\n");

    let mut action = [0u8; 32];
    action[0..8].copy_from_slice(&(signal_handler as usize as u64).to_ne_bytes());
    action[16..24].copy_from_slice(&(signal_restorer as usize as u64).to_ne_bytes());
    if syscall4(
        SYS_RT_SIGACTION,
        10,
        action.as_ptr() as u64,
        0,
        8,
    ) != 0
    {
        return fail(131, b"canq-user: sigaction failed\n");
    }
    let mut empty_mask = [0u8; 8];
    if syscall4(
        SYS_RT_SIGPROCMASK,
        1,
        empty_mask.as_mut_ptr() as u64,
        0,
        8,
    ) != 0
    {
        return fail(132, b"canq-user: sigprocmask failed\n");
    }
    SIGNAL_SEEN.store(0, Ordering::SeqCst);
    let pid = syscall3(SYS_GETPID, 0, 0, 0);
    if syscall3(SYS_KILL, pid as u64, 10, 0) != 0 || SIGNAL_SEEN.load(Ordering::SeqCst) != 1 {
        return fail(133, b"canq-user: signal delivery failed\n");
    }
    write(1, b"canq-user: signals ok\n");

    // tkill/tgkill target the named thread, not the calling process.
    let (kill_ready_read, kill_ready_write) = match make_pipe() {
        Some(pair) => pair,
        None => return fail(230, b"canq-user: tkill pipe failed\n"),
    };
    let kill_child = fork();
    if kill_child == 0 {
        close(kill_ready_read);
        let zero_mask = [0u8; 8];
        if syscall4(
            SYS_RT_SIGPROCMASK,
            2,
            zero_mask.as_ptr() as u64,
            0,
            8,
        ) != 0
        {
            exit(235);
        }
        let mut action = [0u8; 32];
        action[0..8].copy_from_slice(&(thread_kill_handler as usize as u64).to_ne_bytes());
        action[16..24].copy_from_slice(&(signal_restorer as usize as u64).to_ne_bytes());
        if syscall4(
            SYS_RT_SIGACTION,
            10,
            action.as_ptr() as u64,
            0,
            8,
        ) != 0
        {
            exit(231);
        }
        let stack = mmap(64 * 1024, PROT_READ | PROT_WRITE);
        if stack <= 0 {
            exit(232);
        }
        let flags = 0x100 | 0x200 | 0x400 | 0x800 | 0x1_0000;
        TKILL_PIPE.store(kill_ready_write as u32, Ordering::SeqCst);
        let thread = syscall5(
            SYS_CLONE,
            flags,
            stack as u64 + 64 * 1024,
            0,
            0,
            0,
        );
        if thread == 0 {
            tkill_thread_body();
        }
        if thread < 0 {
            exit(234);
        }
        loop {
            let _ = syscall3(SYS_GETTID, 0, 0, 0);
        }
    }
    close(kill_ready_write);
    if kill_child < 0 {
        return fail(235, b"canq-user: tkill fork failed\n");
    }
    let mut kill_tid = [0u8; 4];
    if read(kill_ready_read, &mut kill_tid) != 4 {
        return fail(236, b"canq-user: tkill tid failed\n");
    }
    close(kill_ready_read);
    let kill_tid = u32::from_ne_bytes(kill_tid) as u64;
    let parent_pid = syscall3(SYS_GETPID, 0, 0, 0) as u64;
    if syscall3(SYS_TGKILL, parent_pid, kill_tid, 0) != -3 {
        return fail(237, b"canq-user: tgkill check failed\n");
    }
    if syscall3(SYS_TKILL, kill_tid, 10, 0) != 0 {
        return fail(238, b"canq-user: tkill failed\n");
    }
    let mut kill_status = 0i32;
    if wait4(kill_child, &mut kill_status) != kill_child || kill_status != 27 << 8 {
        return fail(239, b"canq-user: tkill delivery failed\n");
    }
    write(1, b"canq-user: tkill/tgkill ok\n");

    // A pure user-mode spin must receive signals from the timer interrupt,
    // not only at syscall exit.
    let (spin_ready_read, spin_ready_write) = match make_pipe() {
        Some(pair) => pair,
        None => return fail(241, b"canq-user: spin pipe failed\n"),
    };
    let spin_child = fork();
    if spin_child == 0 {
        close(spin_ready_read);
        let zero_mask = [0u8; 8];
        let _ = syscall4(
            SYS_RT_SIGPROCMASK,
            2,
            zero_mask.as_ptr() as u64,
            0,
            8,
        );
        let mut action = [0u8; 32];
        action[0..8].copy_from_slice(&(spin_signal_handler as usize as u64).to_ne_bytes());
        action[16..24].copy_from_slice(&(signal_restorer as usize as u64).to_ne_bytes());
        if syscall4(SYS_RT_SIGACTION, 12, action.as_ptr() as u64, 0, 8) != 0 {
            exit(242);
        }
        if write(spin_ready_write, b"S") != 1 {
            exit(243);
        }
        close(spin_ready_write);
        loop {
            core::hint::spin_loop();
        }
    }
    close(spin_ready_write);
    if spin_child < 0 {
        return fail(244, b"canq-user: spin fork failed\n");
    }
    let mut spin_ready = [0u8; 1];
    if read(spin_ready_read, &mut spin_ready) != 1 || spin_ready[0] != b'S' {
        return fail(245, b"canq-user: spin handshake failed\n");
    }
    close(spin_ready_read);
    let mut delay = [0u8; 16];
    delay[8..16].copy_from_slice(&20_000_000u64.to_ne_bytes());
    let _ = syscall3(SYS_NANOSLEEP, delay.as_ptr() as u64, 0, 0);
    if syscall3(SYS_KILL, spin_child as u64, 12, 0) != 0 {
        return fail(246, b"canq-user: spin signal failed\n");
    }
    let mut spin_status = 0i32;
    if wait4(spin_child, &mut spin_status) != spin_child || spin_status != 28 << 8 {
        return fail(247, b"canq-user: spin signal delivery failed\n");
    }
    write(1, b"canq-user: timer interrupt signals ok\n");

    // A user page fault with a SIGSEGV handler runs the handler instead of
    // killing the process.
    let segv_child = fork();
    if segv_child == 0 {
        let mut action = [0u8; 32];
        action[0..8].copy_from_slice(&(segv_handler as usize as u64).to_ne_bytes());
        action[16..24].copy_from_slice(&(signal_restorer as usize as u64).to_ne_bytes());
        if syscall4(SYS_RT_SIGACTION, 11, action.as_ptr() as u64, 0, 8) != 0 {
            exit(248);
        }
        unsafe {
            core::ptr::write_volatile(0xdead_0000 as *mut u8, 1);
        }
        exit(249);
    }
    if segv_child < 0 {
        return fail(250, b"canq-user: segv fork failed\n");
    }
    let mut segv_status = 0i32;
    if wait4(segv_child, &mut segv_status) != segv_child || segv_status != 29 << 8 {
        return fail(251, b"canq-user: SIGSEGV handler failed\n");
    }
    write(1, b"canq-user: SIGSEGV handler ok\n");

    // signalfd: SIGUSR2 is blocked, queued, observed through poll, then read
    // as a 128-byte signalfd_siginfo record.
    let sigmask = (1u64 << (12 - 1)).to_ne_bytes();
    if syscall4(SYS_RT_SIGPROCMASK, 0, sigmask.as_ptr() as u64, 0, 8) != 0 {
        return fail(160, b"canq-user: signalfd mask failed\n");
    }
    let sfd = syscall4(
        SYS_SIGNALFD4,
        (-1i64) as u64,
        sigmask.as_ptr() as u64,
        8,
        0x800,
    );
    if sfd < 3 {
        return fail(161, b"canq-user: signalfd create failed\n");
    }
    let own_pid = syscall3(SYS_GETPID, 0, 0, 0);
    if syscall3(SYS_KILL, own_pid as u64, 12, 0) != 0 {
        return fail(162, b"canq-user: signalfd raise failed\n");
    }
    let mut sfd_ready = [0u8; 8];
    sfd_ready[0..4].copy_from_slice(&(sfd as i32).to_ne_bytes());
    sfd_ready[4..6].copy_from_slice(&1u16.to_ne_bytes());
    if syscall3(SYS_POLL, sfd_ready.as_mut_ptr() as u64, 1, 1000) != 1
        || sfd_ready[6] & 1 == 0
    {
        return fail(163, b"canq-user: signalfd poll failed\n");
    }
    let mut sinfo = [0u8; 128];
    if read(sfd as u64, &mut sinfo) != 128
        || u32::from_ne_bytes(sinfo[0..4].try_into().unwrap()) != 12
        || i32::from_ne_bytes(sinfo[8..12].try_into().unwrap()) != 0
    {
        return fail(164, b"canq-user: signalfd read failed\n");
    }
    let mut again = [0u8; 128];
    if read(sfd as u64, &mut again) != -11 {
        return fail(165, b"canq-user: signalfd EAGAIN failed\n");
    }
    close(sfd as u64);
    if syscall4(SYS_RT_SIGPROCMASK, 1, sigmask.as_ptr() as u64, 0, 8) != 0 {
        return fail(166, b"canq-user: signalfd unblock failed\n");
    }
    // SIGKILL and SIGSTOP must stay out of the blocked mask.
    let stopmask = (1u64 << (19 - 1)).to_ne_bytes();
    let mut current = [0u8; 8];
    if syscall4(
        SYS_RT_SIGPROCMASK,
        0,
        stopmask.as_ptr() as u64,
        current.as_mut_ptr() as u64,
        8,
    ) != 0
    {
        return fail(167, b"canq-user: stop mask failed\n");
    }
    if syscall4(SYS_RT_SIGPROCMASK, 2, 0, current.as_mut_ptr() as u64, 8) != 0
        || u64::from_ne_bytes(current) & (1u64 << (19 - 1)) != 0
    {
        return fail(168, b"canq-user: stop mask leaked\n");
    }
    write(1, b"canq-user: signalfd ok\n");

    // Job control: a child stops itself, the parent observes WUNTRACED,
    // resumes it with SIGCONT (WCONTINUED) and only then lets it exit.
    let mut pipe = [0u8; 8];
    if syscall3(SYS_PIPE2, pipe.as_mut_ptr() as u64, 0, 0) != 0 {
        return fail(169, b"canq-user: job pipe failed\n");
    }
    let pipe_read = i32::from_ne_bytes(pipe[0..4].try_into().unwrap());
    let pipe_write = i32::from_ne_bytes(pipe[4..8].try_into().unwrap());
    let job = fork();
    if job == 0 {
        close(pipe_write as u64);
        let me = syscall3(SYS_GETPID, 0, 0, 0);
        if syscall3(SYS_KILL, me as u64, 19, 0) != 0 {
            exit(170);
        }
        let mut byte = [0u8; 1];
        let _ = read(pipe_read as u64, &mut byte);
        exit(23);
    }
    close(pipe_read as u64);
    if job < 0 {
        return fail(171, b"canq-user: job fork failed\n");
    }
    let mut stopped = 0i32;
    if wait4_options(job, &mut stopped, 2) != job
        || stopped != (((19 << 8) | 0x7f) as i32)
    {
        return fail(172, b"canq-user: WUNTRACED event failed\n");
    }
    if syscall3(SYS_KILL, job as u64, 18, 0) != 0 {
        return fail(173, b"canq-user: SIGCONT failed\n");
    }
    let mut continued = 0i32;
    if wait4_options(job, &mut continued, 8) != job || continued != 0xffff {
        return fail(174, b"canq-user: WCONTINUED event failed\n");
    }
    if write(pipe_write as u64, b"x") != 1 {
        return fail(175, b"canq-user: job release failed\n");
    }
    close(pipe_write as u64);
    let mut job_status = 0i32;
    if wait4(job, &mut job_status) != job || job_status != 23 << 8 {
        return fail(176, b"canq-user: job exit failed\n");
    }
    write(1, b"canq-user: stop/continue ok\n");

    // Process groups: a child moves itself into a new group, the parent
    // joins it through setpgid, and kill(-pgid) reaches the group.
    let (group_ready_read, group_ready_write) =
        match make_pipe() {
            Some(pair) => pair,
            None => return fail(180, b"canq-user: group pipe failed\n"),
        };
    let (group_release_read, group_release_write) =
        match make_pipe() {
            Some(pair) => pair,
            None => return fail(180, b"canq-user: group pipe failed\n"),
        };
    let group_child = fork();
    if group_child == 0 {
        close(group_ready_read);
        close(group_release_write);
        if syscall3(SYS_SETPGID, 0, 0, 0) != 0 {
            exit(181);
        }
        if write(group_ready_write, b"G") != 1 {
            exit(182);
        }
        close(group_ready_write);
        let mut release = [0u8; 1];
        let _ = read(group_release_read, &mut release);
        exit(24);
    }
    close(group_ready_write);
    close(group_release_read);
    if group_child < 0 {
        return fail(183, b"canq-user: group fork failed\n");
    }
    let mut group_ready = [0u8; 1];
    if read(group_ready_read, &mut group_ready) != 1 || group_ready[0] != b'G' {
        return fail(184, b"canq-user: group report failed\n");
    }
    close(group_ready_read);
    if syscall3(SYS_GETPGID, group_child as u64, 0, 0) != group_child {
        return fail(240, b"canq-user: getpgid failed\n");
    }
    if syscall3(SYS_SETPGID, group_child as u64, group_child as u64, 0) != 0 {
        return fail(241, b"canq-user: setpgid failed\n");
    }
    if syscall3(SYS_KILL, (-(group_child)) as u64, 0, 0) != 0 {
        return fail(242, b"canq-user: kill pgrp failed\n");
    }
    if write(group_release_write, b"x") != 1 {
        return fail(185, b"canq-user: group release failed\n");
    }
    close(group_release_write);
    let mut group_status = 0i32;
    if wait4(group_child, &mut group_status) != group_child || group_status != 24 << 8 {
        return fail(186, b"canq-user: group exit failed\n");
    }

    // setsid creates a new session whose id equals the new leader pid.
    let (session_ready_read, session_ready_write) =
        match make_pipe() {
            Some(pair) => pair,
            None => return fail(187, b"canq-user: session pipe failed\n"),
        };
    let (session_release_read, session_release_write) =
        match make_pipe() {
            Some(pair) => pair,
            None => return fail(187, b"canq-user: session pipe failed\n"),
        };
    let session_child = fork();
    if session_child == 0 {
        close(session_ready_read);
        close(session_release_write);
        let me = syscall3(SYS_GETPID, 0, 0, 0);
        if syscall3(SYS_SETSID, 0, 0, 0) != me {
            exit(188);
        }
        if syscall3(SYS_GETPGID, 0, 0, 0) != me
            || syscall3(SYS_GETSID, 0, 0, 0) != me
            || write(session_ready_write, b"S") != 1
        {
            exit(189);
        }
        close(session_ready_write);
        let mut release = [0u8; 1];
        let _ = read(session_release_read, &mut release);
        exit(25);
    }
    close(session_ready_write);
    close(session_release_read);
    if session_child < 0 {
        return fail(190, b"canq-user: session fork failed\n");
    }
    let mut session_ready = [0u8; 1];
    if read(session_ready_read, &mut session_ready) != 1
        || session_ready[0] != b'S'
        || syscall3(SYS_GETPGID, session_child as u64, 0, 0) != session_child
        || syscall3(SYS_GETSID, session_child as u64, 0, 0) != session_child
    {
        return fail(191, b"canq-user: session failed\n");
    }
    close(session_ready_read);
    if write(session_release_write, b"x") != 1 {
        return fail(192, b"canq-user: session release failed\n");
    }
    close(session_release_write);
    let mut session_status = 0i32;
    if wait4(session_child, &mut session_status) != session_child
        || session_status != 25 << 8
    {
        return fail(193, b"canq-user: session exit failed\n");
    }
    write(1, b"canq-user: process groups ok\n");

    // PTY line discipline: Ctrl-C on the master must signal the foreground
    // process group of the slave, not the terminal emulator.
    const O_RDWR: u64 = 2;
    const O_NOCTTY: u64 = 0x100;
    const TCGETS: u64 = 0x5401;
    const TCSETS: u64 = 0x5402;
    const TOSTOP: u32 = 0x100;
    const TIOCGPTN: u64 = 0x8004_5430;
    const TIOCSPGRP: u64 = 0x5410;
    let master = openat_flags(b"/dev/ptmx\0", O_RDWR);
    if master < 3 {
        return fail(194, b"canq-user: ptmx open failed\n");
    }
    let mut pty_number = [0u8; 4];
    if ioctl(master as u64, TIOCGPTN, pty_number.as_mut_ptr()) != 0 {
        return fail(195, b"canq-user: TIOCGPTN failed\n");
    }
    let pty_number = u32::from_ne_bytes(pty_number) as usize;
    let mut pty_path = [0u8; 16];
    pty_path[..9].copy_from_slice(b"/dev/pts/");
    let mut path_len = 9;
    if pty_number >= 10 {
        pty_path[path_len] = b'0' + (pty_number / 10) as u8;
        path_len += 1;
    }
    pty_path[path_len] = b'0' + (pty_number % 10) as u8;
    pty_path[path_len + 1] = 0;
    let slave = openat_flags(&pty_path[..path_len + 2], O_RDWR | O_NOCTTY);
    if slave < 3 {
        return fail(196, b"canq-user: pts open failed\n");
    }
    let (pty_ready_read, pty_ready_write) = match make_pipe() {
        Some(pair) => pair,
        None => return fail(197, b"canq-user: pty pipe failed\n"),
    };
    let (pty_release_read, pty_release_write) = match make_pipe() {
        Some(pair) => pair,
        None => return fail(197, b"canq-user: pty pipe failed\n"),
    };
    let pty_child = fork();
    if pty_child == 0 {
        close(pty_ready_read);
        close(pty_release_write);
        close(master as u64);
        if syscall3(SYS_SETPGID, 0, 0, 0) != 0 {
            exit(198);
        }
        if write(pty_ready_write, b"P") != 1 {
            exit(199);
        }
        close(pty_ready_write);
        let mut release = [0u8; 1];
        let _ = read(pty_release_read, &mut release);
        loop {
            let mut byte = [0u8; 1];
            let _ = read(slave as u64, &mut byte);
        }
    }
    close(pty_ready_write);
    close(pty_release_read);
    if pty_child < 0 {
        return fail(200, b"canq-user: pty fork failed\n");
    }
    let mut pty_ready = [0u8; 1];
    if read(pty_ready_read, &mut pty_ready) != 1 || pty_ready[0] != b'P' {
        return fail(201, b"canq-user: pty handshake failed\n");
    }
    close(pty_ready_read);
    let mut fg_pgrp = pty_child as u32;
    if ioctl(
        slave as u64,
        TIOCSPGRP,
        &mut fg_pgrp as *mut u32 as *mut u8,
    ) != 0
    {
        return fail(202, b"canq-user: TIOCSPGRP failed\n");
    }
    if write(pty_release_write, b"x") != 1 {
        return fail(203, b"canq-user: pty release failed\n");
    }
    close(pty_release_write);
    if write(master as u64, b"\x03") != 1 {
        return fail(204, b"canq-user: pty Ctrl-C failed\n");
    }
    let mut pty_status = 0i32;
    if wait4(pty_child, &mut pty_status) != pty_child || pty_status != 2 {
        return fail(205, b"canq-user: pty SIGINT failed\n");
    }

    // TOSTOP: a background write to the slave stops the writer with SIGTTOU.
    let mut term = [0u8; 36];
    if ioctl(slave as u64, TCGETS, term.as_mut_ptr()) != 0 {
        return fail(215, b"canq-user: TCGETS failed\n");
    }
    let mut lflag = u32::from_ne_bytes(term[12..16].try_into().unwrap()) | TOSTOP;
    term[12..16].copy_from_slice(&lflag.to_ne_bytes());
    if ioctl(slave as u64, TCSETS, term.as_mut_ptr()) != 0 {
        return fail(216, b"canq-user: TOSTOP set failed\n");
    }
    let (tou_ready_read, tou_ready_write) = match make_pipe() {
        Some(pair) => pair,
        None => return fail(217, b"canq-user: TOSTOP pipe failed\n"),
    };
    let (tou_release_read, tou_release_write) = match make_pipe() {
        Some(pair) => pair,
        None => return fail(217, b"canq-user: TOSTOP pipe failed\n"),
    };
    let tou_child = fork();
    if tou_child == 0 {
        close(tou_ready_read);
        close(tou_release_write);
        if syscall3(SYS_SETPGID, 0, 0, 0) != 0 {
            exit(218);
        }
        if write(tou_ready_write, b"T") != 1 {
            exit(219);
        }
        close(tou_ready_write);
        let mut release = [0u8; 1];
        let _ = read(tou_release_read, &mut release);
        let _ = write(slave as u64, b"x");
        exit(26);
    }
    close(tou_ready_write);
    close(tou_release_read);
    if tou_child < 0 {
        return fail(220, b"canq-user: TOSTOP fork failed\n");
    }
    let mut tou_ready = [0u8; 1];
    if read(tou_ready_read, &mut tou_ready) != 1 || tou_ready[0] != b'T' {
        return fail(221, b"canq-user: TOSTOP handshake failed\n");
    }
    close(tou_ready_read);
    let mut parent_pgrp = syscall3(SYS_GETPGID, 0, 0, 0) as u32;
    if ioctl(
        slave as u64,
        TIOCSPGRP,
        &mut parent_pgrp as *mut u32 as *mut u8,
    ) != 0
    {
        return fail(222, b"canq-user: TOSTOP pgrp failed\n");
    }
    if write(tou_release_write, b"x") != 1 {
        return fail(223, b"canq-user: TOSTOP release failed\n");
    }
    close(tou_release_write);
    let mut tou_status = 0i32;
    if wait4_options(tou_child, &mut tou_status, 2) != tou_child
        || tou_status != (((22 << 8) | 0x7f) as i32)
    {
        return fail(224, b"canq-user: TOSTOP wait failed\n");
    }
    if syscall3(SYS_KILL, tou_child as u64, 18, 0) != 0 {
        return fail(225, b"canq-user: TOSTOP continue failed\n");
    }
    if wait4(tou_child, &mut tou_status) != tou_child || tou_status != 26 << 8 {
        return fail(226, b"canq-user: TOSTOP exit failed\n");
    }
    lflag &= !TOSTOP;
    term[12..16].copy_from_slice(&lflag.to_ne_bytes());
    if ioctl(slave as u64, TCSETS, term.as_mut_ptr()) != 0 {
        return fail(227, b"canq-user: TOSTOP restore failed\n");
    }

    close(master as u64);
    close(slave as u64);
    write(1, b"canq-user: pty job control ok\n");

    // fd semantics: F_DUPFD places the copy at or above the requested fd,
    // pread64 leaves the shared offset alone, ftruncate grows/shrinks an
    // overlay file, and fchdir switches to a directory descriptor.
    let motd = openat_flags(b"/motd\0", 0);
    if motd < 3 {
        return fail(206, b"canq-user: fd motd open failed\n");
    }
    let dup_min = syscall3(SYS_FCNTL, motd as u64, 0, 100);
    let dup_cloexec = syscall3(SYS_FCNTL, motd as u64, 1030, 100);
    if dup_min < 100
        || dup_cloexec < 100
        || syscall3(SYS_FCNTL, dup_cloexec as u64, 1, 0) != 1
    {
        return fail(207, b"canq-user: F_DUPFD failed\n");
    }
    close(dup_min as u64);
    close(dup_cloexec as u64);
    let mut pread_buf = [0u8; 8];
    if syscall4(
        SYS_PREAD64,
        motd as u64,
        pread_buf.as_mut_ptr() as u64,
        8,
        0,
    ) != 8
        || &pread_buf != b"Welcome "
    {
        return fail(208, b"canq-user: pread failed\n");
    }
    let mut read_buf = [0u8; 8];
    if read(motd as u64, &mut read_buf) != 8 || &read_buf != b"Welcome " {
        return fail(209, b"canq-user: pread moved offset\n");
    }
    close(motd as u64);

    let trunc = openat_flags(b"/tmp/canq-fd-sem\0", 0x40 | 2 | 0x200);
    if trunc < 3
        || write(trunc as u64, b"abcdef") != 6
        || syscall3(SYS_FTRUNCATE, trunc as u64, 3, 0) != 0
        || syscall3(SYS_LSEEK, trunc as u64, 0, 2) != 3
        || syscall3(SYS_FTRUNCATE, trunc as u64, 5, 0) != 0
        || syscall3(SYS_LSEEK, trunc as u64, 0, 2) != 5
    {
        return fail(210, b"canq-user: ftruncate failed\n");
    }
    let mut tail = [0xffu8; 2];
    if syscall4(
        SYS_PREAD64,
        trunc as u64,
        tail.as_mut_ptr() as u64,
        2,
        3,
    ) != 2
        || tail != [0, 0]
    {
        return fail(211, b"canq-user: ftruncate zeros failed\n");
    }
    close(trunc as u64);
    if syscall3(SYS_UNLINK, b"/tmp/canq-fd-sem\0".as_ptr() as u64, 0, 0) != 0 {
        return fail(212, b"canq-user: ftruncate unlink failed\n");
    }

    let tmpdir = openat_flags(b"/tmp\0", 0);
    let mut cwd = [0u8; 32];
    if tmpdir < 3
        || syscall3(SYS_FCHDIR, tmpdir as u64, 0, 0) != 0
        || syscall3(SYS_GETCWD, cwd.as_mut_ptr() as u64, cwd.len() as u64, 0) < 2
        || &cwd[..4] != b"/tmp"
    {
        return fail(213, b"canq-user: fchdir failed\n");
    }
    close(tmpdir as u64);
    if syscall3(SYS_CHDIR, b"/\0".as_ptr() as u64, 0, 0) != 0 {
        return fail(214, b"canq-user: chdir restore failed\n");
    }
    write(1, b"canq-user: fd semantics ok\n");

    let mut pair = [0i32; 2];
    if syscall4(
        SYS_SOCKETPAIR,
        1,
        1,
        0,
        pair.as_mut_ptr() as u64,
    ) != 0
    {
        return fail(134, b"canq-user: socketpair failed\n");
    }
    if write(pair[0] as u64, b"socket-ok") != 9 {
        return fail(135, b"canq-user: socket write failed\n");
    }
    let mut pollfd = [0u8; 8];
    pollfd[0..4].copy_from_slice(&pair[1].to_ne_bytes());
    pollfd[4..6].copy_from_slice(&1u16.to_ne_bytes());
    if syscall3(SYS_POLL, pollfd.as_mut_ptr() as u64, 1, 1000) != 1
        || u16::from_ne_bytes(pollfd[6..8].try_into().unwrap()) & 1 == 0
    {
        return fail(136, b"canq-user: poll failed\n");
    }
    let mut received = [0u8; 16];
    let read_back = read(pair[1] as u64, &mut received);
    if read_back != 9 || &received[..9] != b"socket-ok" {
        return fail(137, b"canq-user: socket read failed\n");
    }
    if syscall3(SYS_SHUTDOWN, pair[0] as u64, 1, 0) != 0 {
        return fail(252, b"canq-user: shutdown failed\n");
    }
    let mut eof = [0u8; 1];
    if read(pair[1] as u64, &mut eof) != 0 {
        return fail(253, b"canq-user: shutdown EOF failed\n");
    }
    close(pair[0] as u64);
    close(pair[1] as u64);

    let mut pipe = [0i32; 2];
    if syscall5(
        SYS_PIPE2,
        pipe.as_mut_ptr() as u64,
        0,
        0,
        0,
        0,
    ) != 0
    {
        return fail(138, b"canq-user: pipe failed\n");
    }
    if write(pipe[1] as u64, b"pipe") != 4 {
        return fail(139, b"canq-user: pipe write failed\n");
    }
    let mut pipe_bytes = [0u8; 4];
    if read(pipe[0] as u64, &mut pipe_bytes) != 4 || &pipe_bytes != b"pipe" {
        return fail(140, b"canq-user: pipe read failed\n");
    }
    close(pipe[0] as u64);
    close(pipe[1] as u64);

    let mut address = [0u8; 110];
    let socket_path = b"/tmp/canq.sock";
    address[0..2].copy_from_slice(&1u16.to_ne_bytes());
    address[2..2 + socket_path.len()].copy_from_slice(socket_path);
    let address_len = (2 + socket_path.len() + 1) as u64;
    let listener = syscall3(SYS_SOCKET, 1, 1, 0);
    if listener < 0
        || syscall3(SYS_BIND, listener as u64, address.as_ptr() as u64, address_len) != 0
        || syscall3(SYS_LISTEN, listener as u64, 4, 0) != 0
    {
        return fail(141, b"canq-user: bind/listen failed\n");
    }
    let client = syscall3(SYS_SOCKET, 1, 1, 0);
    if client < 0
        || syscall3(SYS_CONNECT, client as u64, address.as_ptr() as u64, address_len) != 0
    {
        return fail(142, b"canq-user: connect failed\n");
    }
    let server = syscall3(SYS_ACCEPT, listener as u64, 0, 0);
    if server < 0 {
        return fail(143, b"canq-user: accept failed\n");
    }
    if write(client as u64, b"connected") != 9 {
        return fail(144, b"canq-user: socket send failed\n");
    }
    let mut connected = [0u8; 16];
    if read(server as u64, &mut connected) != 9 || &connected[..9] != b"connected" {
        return fail(145, b"canq-user: socket recv failed\n");
    }

    let epoll = syscall3(SYS_EPOLL_CREATE1, 0, 0, 0);
    if epoll < 0 {
        return fail(146, b"canq-user: epoll_create1 failed\n");
    }
    let mut event = [0u8; 12];
    event[0..4].copy_from_slice(&1u32.to_ne_bytes());
    event[4..12].copy_from_slice(&0x1234_5678u64.to_ne_bytes());
    if syscall4(
        SYS_EPOLL_CTL,
        epoll as u64,
        1,
        server as u64,
        event.as_ptr() as u64,
    ) != 0
    {
        return fail(147, b"canq-user: epoll_ctl failed\n");
    }
    if write(client as u64, b"epoll") != 5 {
        return fail(148, b"canq-user: epoll send failed\n");
    }
    let mut epoll_events = [0u8; 12];
    if syscall6(
        SYS_EPOLL_WAIT,
        epoll as u64,
        epoll_events.as_mut_ptr() as u64,
        1,
        1000,
        0,
        0,
    ) != 1
    {
        return fail(149, b"canq-user: epoll_wait failed\n");
    }
    if u64::from_ne_bytes(epoll_events[4..12].try_into().unwrap()) != 0x1234_5678 {
        return fail(150, b"canq-user: epoll data mismatch\n");
    }
    close(epoll as u64);
    close(server as u64);
    close(client as u64);
    close(listener as u64);
    write(1, b"canq-user: sockets and polling ok\n");

    let event = syscall3(SYS_EVENTFD2, 0, 0, 0);
    if event < 0 || write(event as u64, &5u64.to_ne_bytes()) != 8 {
        return fail(151, b"canq-user: eventfd write failed\n");
    }
    let mut ready = [0u8; 8];
    ready[0..4].copy_from_slice(&(event as i32).to_ne_bytes());
    ready[4..6].copy_from_slice(&1u16.to_ne_bytes());
    if syscall3(SYS_POLL, ready.as_mut_ptr() as u64, 1, 1000) != 1 {
        return fail(152, b"canq-user: eventfd poll failed\n");
    }
    let mut counter = [0u8; 8];
    if read(event as u64, &mut counter) != 8 || u64::from_ne_bytes(counter) != 5 {
        return fail(153, b"canq-user: eventfd read failed\n");
    }
    close(event as u64);

    let timer = syscall3(SYS_TIMERFD_CREATE, 0, 0, 0);
    let mut spec = [0u8; 32];
    spec[24..32].copy_from_slice(&10_000_000u64.to_ne_bytes());
    if timer < 0
        || syscall4(
            SYS_TIMERFD_SETTIME,
            timer as u64,
            0,
            spec.as_ptr() as u64,
            0,
        ) != 0
    {
        return fail(154, b"canq-user: timerfd settime failed\n");
    }
    let mut timer_ready = [0u8; 8];
    timer_ready[0..4].copy_from_slice(&(timer as i32).to_ne_bytes());
    timer_ready[4..6].copy_from_slice(&1u16.to_ne_bytes());
    if syscall3(SYS_POLL, timer_ready.as_mut_ptr() as u64, 1, 2000) != 1 {
        return fail(155, b"canq-user: timerfd poll failed\n");
    }
    let mut ticks = [0u8; 8];
    if read(timer as u64, &mut ticks) != 8 || u64::from_ne_bytes(ticks) == 0 {
        return fail(156, b"canq-user: timerfd read failed\n");
    }
    close(timer as u64);

    let mut info = [0u8; 112];
    if syscall3(SYS_SYSINFO, info.as_mut_ptr() as u64, 0, 0) != 0
        || u64::from_ne_bytes(info[32..40].try_into().unwrap()) == 0
        || u32::from_ne_bytes(info[104..108].try_into().unwrap()) != 4096
    {
        return fail(228, b"canq-user: sysinfo failed\n");
    }
    let pwait_event = syscall3(SYS_EVENTFD2, 0, 0, 0);
    let pwait_epoll = syscall3(SYS_EPOLL_CREATE1, 0, 0, 0);
    let mut pwait_reg = [0u8; 12];
    pwait_reg[0..4].copy_from_slice(&1u32.to_ne_bytes());
    pwait_reg[4..12].copy_from_slice(&0x55u64.to_ne_bytes());
    let mut pwait_out = [0u8; 12];
    let mut pwait_timeout = [0u8; 16];
    if pwait_event < 0
        || pwait_epoll < 0
        || write(pwait_event as u64, &1u64.to_ne_bytes()) != 8
        || syscall4(
            SYS_EPOLL_CTL,
            pwait_epoll as u64,
            1,
            pwait_event as u64,
            pwait_reg.as_ptr() as u64,
        ) != 0
        || syscall6(
            SYS_EPOLL_PWAIT2,
            pwait_epoll as u64,
            pwait_out.as_mut_ptr() as u64,
            1,
            pwait_timeout.as_mut_ptr() as u64,
            0,
            0,
        ) != 1
        || u64::from_ne_bytes(pwait_out[4..12].try_into().unwrap()) != 0x55
    {
        return fail(229, b"canq-user: epoll_pwait2 failed\n");
    }
    close(pwait_epoll as u64);
    close(pwait_event as u64);
    write(1, b"canq-user: eventfd and timerfd ok\n");
    write(1, b"canq-user: sysinfo and pwait2 ok\n");

    let mapping = mmap(3 * 4096, PROT_READ | PROT_WRITE);
    if mapping < 0 {
        return fail(105, b"canq-user: mmap failed\n");
    }
    let base = mapping as u64;
    unsafe {
        core::ptr::write_volatile(base as *mut u8, 0x5a);
        core::ptr::write_volatile((base + 4096) as *mut u8, 0x5b);
    }
    if unsafe { core::ptr::read_volatile(base as *const u8) } != 0x5a
        || unsafe { core::ptr::read_volatile((base + 4096) as *const u8) } != 0x5b
    {
        return fail(106, b"canq-user: mmap contents mismatch\n");
    }
    if mprotect(base, 4096, PROT_READ) != 0 || munmap(base + 8192, 4096) != 0 {
        return fail(107, b"canq-user: mprotect/munmap failed\n");
    }
    let break_start = brk(0);
    if break_start <= 0 || brk(break_start as u64 + 8192) != break_start + 8192 {
        return fail(108, b"canq-user: brk failed\n");
    }
    unsafe {
        core::ptr::write_volatile(break_start as *mut u8, 0xa5);
    }
    if unsafe { core::ptr::read_volatile(break_start as *const u8) } != 0xa5 {
        return fail(109, b"canq-user: brk contents mismatch\n");
    }
    write(1, b"canq-user: mmap/brk ok\n");

    let fault_pid = fork();
    if fault_pid == 0 {
        unsafe {
            core::ptr::write_volatile(0xdead_0000 as *mut u8, 1);
        }
        exit(0);
    }
    let mut fault_status = 0i32;
    if fault_pid < 0
        || wait4(fault_pid, &mut fault_status) != fault_pid
        || fault_status != 11
    {
        return fail(110, b"canq-user: user fault status mismatch\n");
    }
    write(1, b"canq-user: user fault killed the child\n");

    let pid = fork();
    if pid == 0 {
        execve(b"/hello\0", core::ptr::null(), core::ptr::null());
        exit(111);
    }
    if pid < 0 {
        return fail(103, b"canq-user: fork failed\n");
    }

    let mut status = 0i32;
    // Interactive shells pass WUNTRACED when job control is enabled.  It used
    // to be rejected with EINVAL, so the shell printed its prompt before the
    // foreground child had even run.
    let reaped = wait4_options(pid, &mut status, 2);
    if reaped != pid || status != 7 << 8 {
        return fail(104, b"canq-user: /hello status mismatch\n");
    }
    write(1, b"canq-user: /hello status 7\n");
    write(1, b"canq-user: WUNTRACED wait ok\n");

    let busybox_fd = openat(b"/bin/busybox\0");
    if busybox_fd >= 0 {
        close(busybox_fd as u64);
        let bus_applet = b"echo\0";
        let bus_message = b"canq-busybox-ok\0";
        let bus_argv = [
            b"/bin/busybox\0".as_ptr() as u64,
            bus_applet.as_ptr() as u64,
            bus_message.as_ptr() as u64,
            0u64,
        ];
        let bus_env = [b"PATH=/\0".as_ptr() as u64, 0u64];
        let busybox_pid = fork();
        if busybox_pid == 0 {
            execve(b"/bin/busybox\0", bus_argv.as_ptr(), bus_env.as_ptr());
            exit(120);
        }
        let mut busybox_status = 0i32;
        let reaped = wait4(busybox_pid, &mut busybox_status);
        write(1, b"canq-user: busybox pid=");
        write_u64(reaped as u64);
        write(1, b" status=");
        write_u64(busybox_status as u32 as u64);
        write(1, b"\n");
        if busybox_status != 0 {
            return fail(113, b"canq-user: busybox failed\n");
        }
        write(1, b"canq-user: busybox ok\n");

        let sh_args = [
            b"/bin/busybox\0".as_ptr() as u64,
            b"sh\0".as_ptr() as u64,
            b"-c\0".as_ptr() as u64,
            b"echo shell-ok\0".as_ptr() as u64,
            0u64,
        ];
        let sh_pid = fork();
        if sh_pid == 0 {
            execve(b"/bin/busybox\0", sh_args.as_ptr(), bus_env.as_ptr());
            exit(121);
        }
        let mut sh_status = 0i32;
        let sh_reaped = wait4(sh_pid, &mut sh_status);
        write(1, b"canq-user: sh pid=");
        write_u64(sh_reaped as u64);
        write(1, b" status=");
        write_u64(sh_status as u32 as u64);
        write(1, b"\n");
        if sh_status != 0 {
            return fail(114, b"canq-user: sh failed\n");
        }
    }

    let dyn_fd = openat(b"/bin/busybox.dyn\0");
    if dyn_fd >= 0 {
        close(dyn_fd as u64);
        let dyn_args = [
            b"busybox\0".as_ptr() as u64,
            b"echo\0".as_ptr() as u64,
            b"dyn-busybox-ok\0".as_ptr() as u64,
            0u64,
        ];
        let dyn_env = [b"PATH=/\0".as_ptr() as u64, 0u64];
        let dyn_pid = fork();
        if dyn_pid == 0 {
            execve(b"/bin/busybox.dyn\0", dyn_args.as_ptr(), dyn_env.as_ptr());
            exit(122);
        }
        let mut dyn_status = 0i32;
        let dyn_reaped = wait4(dyn_pid, &mut dyn_status);
        write(1, b"canq-user: dyn pid=");
        write_u64(dyn_reaped as u64);
        write(1, b" status=");
        write_u64(dyn_status as u32 as u64);
        write(1, b"\n");
        if dyn_status != 0 {
            return fail(115, b"canq-user: dynamic busybox failed\n");
        }
        write(1, b"canq-user: dynamic busybox ok\n");
    }

    let jq_fd = openat(b"/usr/bin/jq\0");
    if jq_fd >= 0 {
        close(jq_fd as u64);
        let jq_args = [
            b"jq\0".as_ptr() as u64,
            b"--version\0".as_ptr() as u64,
            0u64,
        ];
        let jq_env = [b"PATH=/\0".as_ptr() as u64, 0u64];
        let jq_pid = fork();
        if jq_pid == 0 {
            execve(b"/usr/bin/jq\0", jq_args.as_ptr(), jq_env.as_ptr());
            exit(123);
        }
        let mut jq_status = 0i32;
        let jq_reaped = wait4(jq_pid, &mut jq_status);
        write(1, b"canq-user: jq pid=");
        write_u64(jq_reaped as u64);
        write(1, b" status=");
        write_u64(jq_status as u32 as u64);
        write(1, b"\n");
        if jq_status != 0 {
            return fail(116, b"canq-user: jq failed\n");
        }
        write(1, b"canq-user: jq ok\n");
    }
    42
}
