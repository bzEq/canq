//! Minimal no_std userland for the x86_64 Canq port.
//!
//! Linked as an ET_EXEC at 0x400000 and loaded from the initramfs.  The
//! current test reads `/motd` through the VFS, forks, execs `/hello` from the
//! initramfs, waits for its status and exits with status 42.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};
use core::panic::PanicInfo;

const SYS_READ: u64 = 0;
const SYS_WRITE: u64 = 1;
const SYS_CLOSE: u64 = 3;
const SYS_FORK: u64 = 57;
const SYS_EXECVE: u64 = 59;
const SYS_WAIT4: u64 = 61;
const SYS_EXIT_GROUP: u64 = 231;
const SYS_OPENAT: u64 = 257;

const AT_FDCWD: u64 = (-100i64) as u64;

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

fn write(fd: u64, bytes: &[u8]) -> i64 {
    syscall3(SYS_WRITE, fd, bytes.as_ptr() as u64, bytes.len() as u64)
}

fn openat(path: &[u8]) -> i64 {
    syscall4(SYS_OPENAT, AT_FDCWD, path.as_ptr() as u64, 0, 0)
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

fn execve(path: &[u8]) -> i64 {
    syscall3(SYS_EXECVE, path.as_ptr() as u64, 0, 0)
}

fn wait4(pid: i64, status: &mut i32) -> i64 {
    syscall4(
        SYS_WAIT4,
        pid as u64,
        status as *mut i32 as u64,
        0,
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

    let pid = fork();
    if pid == 0 {
        execve(b"/hello\0");
        exit(111);
    }
    if pid < 0 {
        return fail(103, b"canq-user: fork failed\n");
    }

    let mut status = 0i32;
    let reaped = wait4(pid, &mut status);
    if reaped != pid || status != 7 << 8 {
        return fail(104, b"canq-user: /hello status mismatch\n");
    }
    write(1, b"canq-user: /hello status 7\n");
    42
}
