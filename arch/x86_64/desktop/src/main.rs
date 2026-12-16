//! Desktop bring-up init: start Xorg on the framebuffer and a test client.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};
use core::panic::PanicInfo;

const SYS_READ: u64 = 0;
const SYS_WRITE: u64 = 1;
const SYS_OPENAT: u64 = 257;
const SYS_CLOSE: u64 = 3;
const SYS_FORK: u64 = 57;
const SYS_EXECVE: u64 = 59;
const SYS_EXIT: u64 = 60;
const SYS_WAIT4: u64 = 61;
const SYS_NANOSLEEP: u64 = 35;

global_asm!(
    r#"
    .section .text.entry
    .global _start
_start:
    xor rbp, rbp
    and rsp, -16
    call desktop_main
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

fn write(fd: u64, bytes: &[u8]) {
    let mut done = 0u64;
    while done < bytes.len() as u64 {
        let rc = syscall3(
            SYS_WRITE,
            fd,
            bytes.as_ptr() as u64 + done,
            bytes.len() as u64 - done,
        );
        if rc <= 0 {
            return;
        }
        done += rc as u64;
    }
}

fn open(path: &[u8]) -> i64 {
    syscall3(SYS_OPENAT, (-100i64) as u64, path.as_ptr() as u64, 0)
}

fn read(fd: u64, bytes: &mut [u8]) -> i64 {
    syscall3(SYS_READ, fd, bytes.as_mut_ptr() as u64, bytes.len() as u64)
}

fn close(fd: u64) {
    let _ = syscall3(SYS_CLOSE, fd, 0, 0);
}

fn wait4(pid: i64, status: &mut i32, options: u64) -> i64 {
    syscall4(
        SYS_WAIT4,
        pid as u64,
        status as *mut i32 as u64,
        options,
        0,
    )
}

fn sleep(seconds: u64) {
    let mut ts = [0u8; 16];
    ts[0..8].copy_from_slice(&(seconds as i64).to_ne_bytes());
    let _ = syscall3(SYS_NANOSLEEP, ts.as_ptr() as u64, 0, 0);
}

fn exec(path: &[u8], argv: &[*const u8], envp: &[*const u8]) -> ! {
    let _ = syscall3(
        SYS_EXECVE,
        path.as_ptr() as u64,
        argv.as_ptr() as u64,
        envp.as_ptr() as u64,
    );
    write(2, b"desktop-init: exec failed\n");
    let _ = syscall3(SYS_EXIT, 127, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

const XORG_ARGS: [&[u8]; 13] = [
    b"/usr/libexec/Xorg\0",
    b":0\0",
    b"-ac\0",
    b"-nolisten\0",
    b"tcp\0",
    b"-nolock\0",
    b"-noreset\0",
    b"-logfile\0",
    b"/tmp/Xorg.0.log\0",
    b"-extension\0",
    b"GLX\0",
    b"-extension\0",
    b"MIT-SHM\0",
];

const ENV: [&[u8]; 8] = [
    b"DISPLAY=:0\0",
    b"PATH=/bin:/usr/bin\0",
    b"HOME=/root\0",
    b"XDG_RUNTIME_DIR=/tmp\0",
    b"SHELL=/bin/sh\0",
    b"TERM=xterm\0",
    b"XKB_CONFIG_ROOT=/usr/share/X11/xkb\0",
    b"FONTCONFIG_PATH=/etc/fonts\0",
];

const CLIENT_ARGS: [&[u8]; 3] = [b"/usr/bin/xev\0", b"-geometry\0", b"+20+20\0"];

fn dump_log() {
    let fd = open(b"/tmp/Xorg.0.log\0");
    if fd < 0 {
        return;
    }
    write(1, b"desktop-init: Xorg log\n");
    let mut chunk = [0u8; 512];
    loop {
        let n = read(fd as u64, &mut chunk);
        if n <= 0 {
            break;
        }
        write(1, &chunk[..n as usize]);
    }
    close(fd as u64);
    write(1, b"desktop-init: end Xorg log\n");
}

#[no_mangle]
extern "C" fn desktop_main() -> i32 {
    write(1, b"desktop-init: starting\n");

    let rc = open(b"/etc/rcS\0");
    if rc >= 0 {
        close(rc as u64);
        let shell_argv = [
            b"/bin/sh\0".as_ptr(),
            b"/etc/rcS\0".as_ptr(),
            core::ptr::null(),
        ];
        let shell_env = [
            b"PATH=/bin:/usr/bin\0".as_ptr(),
            b"HOME=/root\0".as_ptr(),
            b"DISPLAY=:0\0".as_ptr(),
            core::ptr::null(),
        ];
        let child = syscall3(SYS_FORK, 0, 0, 0);
        if child == 0 {
            exec(b"/bin/sh\0", &shell_argv, &shell_env);
        }
        write(1, b"desktop-init: rcS started\n");
        loop {
            sleep(10);
        }
    }

    let envp = [
        ENV[0].as_ptr(),
        ENV[1].as_ptr(),
        ENV[2].as_ptr(),
        ENV[3].as_ptr(),
        ENV[4].as_ptr(),
        ENV[5].as_ptr(),
        ENV[6].as_ptr(),
        ENV[7].as_ptr(),
        core::ptr::null(),
    ];

    let xorg_argv = [
        XORG_ARGS[0].as_ptr(),
        XORG_ARGS[1].as_ptr(),
        XORG_ARGS[2].as_ptr(),
        XORG_ARGS[3].as_ptr(),
        XORG_ARGS[4].as_ptr(),
        XORG_ARGS[5].as_ptr(),
        XORG_ARGS[6].as_ptr(),
        XORG_ARGS[7].as_ptr(),
        XORG_ARGS[8].as_ptr(),
        XORG_ARGS[9].as_ptr(),
        XORG_ARGS[10].as_ptr(),
        XORG_ARGS[11].as_ptr(),
        XORG_ARGS[12].as_ptr(),
        core::ptr::null(),
    ];
    let pid = syscall3(SYS_FORK, 0, 0, 0);
    if pid == 0 {
        exec(XORG_ARGS[0], &xorg_argv, &envp);
    }
    if pid < 0 {
        write(2, b"desktop-init: fork failed\n");
        return 1;
    }

    let mut xorg_status = 0i32;
    let mut xorg_alive = true;
    for _ in 0..10 {
        sleep(1);
        if wait4(pid, &mut xorg_status, 1) == pid {
            xorg_alive = false;
            break;
        }
    }
    if !xorg_alive {
        write(2, b"desktop-init: Xorg exited\n");
        dump_log();
        return 1;
    }

    let root_argv = [
        b"/usr/bin/xsetroot\0".as_ptr(),
        b"-solid\0".as_ptr(),
        b"red\0".as_ptr(),
        core::ptr::null(),
    ];
    let root_pid = syscall3(SYS_FORK, 0, 0, 0);
    if root_pid == 0 {
        exec(b"/usr/bin/xsetroot\0", &root_argv, &envp);
    }
    sleep(1);

    let client_argv = [
        CLIENT_ARGS[0].as_ptr(),
        CLIENT_ARGS[1].as_ptr(),
        CLIENT_ARGS[2].as_ptr(),
        core::ptr::null(),
    ];
    let client = syscall3(SYS_FORK, 0, 0, 0);
    if client == 0 {
        exec(CLIENT_ARGS[0], &client_argv, &envp);
    }
    write(1, b"desktop-init: clients started\n");
    loop {
        sleep(10);
    }
}

#[no_mangle]
pub unsafe extern "C" fn memset(dest: *mut u8, value: i32, count: usize) -> *mut u8 {
    let mut index = 0;
    while index < count {
        *dest.add(index) = value as u8;
        index += 1;
    }
    dest
}

#[no_mangle]
pub unsafe extern "C" fn memcpy(dest: *mut u8, source: *const u8, count: usize) -> *mut u8 {
    let mut index = 0;
    while index < count {
        *dest.add(index) = *source.add(index);
        index += 1;
    }
    dest
}

#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
