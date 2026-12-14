//! User mode: ELF loading, syscalls, and the user-mode self-tests.
//!
//! The user program is built by `build.rs` into a separate ELF and embedded
//! in the kernel image.  A process consists of an `AddressSpace`, a kernel
//! stack, and a trap frame that `enter_user` restores before `sret`.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use canq_common::poll::{
    except_ready, read_ready, select_events, write_ready, FdSet, PollFd, FD_SETSIZE, FD_SET_WORDS,
    POLLNVAL,
};
use canq_common::process::{wait_status, WaitOptions};
use canq_common::signal::{stopped_status, WAIT_CONTINUED};
use canq_common::vfs::{dirent_reclen, dirent_type, encode_dirent, Dirent};

use crate::console;
use crate::cpu::{CPUS, MAX_CPUS};
use crate::frames;
use crate::mm::{self, AddressSpace, MmapError};
use crate::paging_core::{pte_pa, PagingError, PteFlags, PAGE_SIZE};
use crate::sched::{
    self, current_task, task_exit, task_exit_with_status, Task, UserContext, MAX_CHILDREN,
    PRIO_MED, TASK_DEAD,
};
use crate::trap::{TrapFrame, SSTATUS_FS_INITIAL, SSTATUS_SPIE, SSTATUS_SUM};

static USER_ELF: &[u8] = crate::fs::USER_ELF;

const MODE_NORMAL: usize = 0;
const MODE_FAULT: usize = 1;
const MODE_TLB: usize = 2;
const MODE_MMAP: usize = 3;
const MODE_THREAD: usize = 4;
const MODE_FORK: usize = 5;
const MODE_FUZZ: usize = 6;
const MODE_MPROTECT: usize = 7;
const MODE_MPROTECT_FAULT: usize = 8;
const MODE_WAITPID: usize = 9;
const MODE_ORPHAN: usize = 10;
const MODE_EXEC: usize = 11;
const MODE_FPU: usize = 12;
const MODE_FS: usize = 13;
const MODE_MUSL: usize = 14;
const MODE_MUSL_DYN: usize = 15;
const MODE_MUSL_SHARED: usize = 16;
const MODE_CLANG: usize = 17;
const MODE_CLANG_COMPILE: usize = 18;
const MODE_CLANG_LINK: usize = 19;
const MODE_CLANG_RUN: usize = 20;
const MODE_SHELL: usize = 21;
const MODE_SHELL_INTERACTIVE: usize = 22;
const MODE_LINUX_THREAD: usize = 23;
const MODE_PERSIST: usize = 24;
const MODE_GFX: usize = 26;
const MODE_IPC: usize = 27;

const MODE_ARGS: [&[u8]; 28] = [
    b"0", b"1", b"2", b"3", b"4", b"5", b"6", b"7", b"8", b"9", b"10", b"11", b"12", b"13", b"14",
    b"15", b"16", b"17", b"18", b"19", b"20", b"21", b"22", b"23", b"24", b"25", b"26", b"27",
];

// VF2 bring-up runs a single U74, so interactive tasks stay on CPU 0.
#[cfg(board_vf2)]
const SHELL_CPU: usize = 0;
#[cfg(not(board_vf2))]
const SHELL_CPU: usize = 2;
#[cfg(board_vf2)]
const INIT_CPU: usize = 0;
#[cfg(not(board_vf2))]
const INIT_CPU: usize = 2;
const MAX_USER_ARGS: usize = 768;
// argv/envp entries are copied through this kernel stack buffer.  Xorg's
// popen() of xkbcomp passes the whole command line as one argument.
const MAX_ARG_LEN: usize = 512;
// Total bytes for all argv and envp strings of one exec.  The strings share
// one buffer so that a large environment does not multiply stack usage.
const MAX_ARG_BYTES: usize = 16 * 1024;

/// Exec string storage.  QEMU's clang driver spawns -cc1 with 594 arguments
/// (269 -target-feature pairs), so the argv/envp tables cannot live on the
/// 64 KiB kernel stack.
struct ExecArgs {
    data: [u8; MAX_ARG_BYTES],
    arg_ranges: [(usize, usize); MAX_USER_ARGS],
    env_ranges: [(usize, usize); MAX_USER_ARGS],
}

static EXEC_ARGS: crate::sync::IrqSpinLock<ExecArgs> =
    crate::sync::IrqSpinLock::new(ExecArgs {
        data: [0; MAX_ARG_BYTES],
        arg_ranges: [(0, 0); MAX_USER_ARGS],
        env_ranges: [(0, 0); MAX_USER_ARGS],
    });

const SCRATCH_MAGIC: u64 = 0x4341_4e51_544c_4231; // "CANQTLB1"

const SYS_WRITE: usize = 1;
const SYS_EXIT: usize = 2;
const SYS_YIELD: usize = 3;
const SYS_GETPID: usize = 4;
const SYS_TOUCHED: usize = 5;
const SYS_MMAP: usize = 6;
const SYS_MUNMAP: usize = 7;
const SYS_CLONE: usize = 8;
const SYS_SLEEP: usize = 9;
const SYS_FORK: usize = 10;
const SYS_WAIT: usize = 11;
const SYS_MPROTECT: usize = 12;
const SYS_WAITPID: usize = 13;
const SYS_EXECVE: usize = 14;
const SYS_READ: usize = 15;
const SYS_OPENAT: usize = 16;
const SYS_CLOSE: usize = 19;
const SYS_LSEEK: usize = 20;
const SYS_SETPRIO: usize = 1002;

const LINUX_SET_TID_ADDRESS: usize = 96;
const LINUX_FUTEX: usize = 98;
const LINUX_SET_ROBUST_LIST: usize = 99;
const LINUX_GET_ROBUST_LIST: usize = 100;
const LINUX_OPENAT: usize = 56;
const LINUX_CLOSE: usize = 57;
const LINUX_LSEEK: usize = 62;
const LINUX_READ: usize = 63;
const LINUX_READV: usize = 65;
const LINUX_WRITEV: usize = 66;
const LINUX_WRITE: usize = 64;
const LINUX_PREAD64: usize = 67;
const LINUX_PIPE2: usize = 59;
const LINUX_CHDIR: usize = 49;
const LINUX_FCHDIR: usize = 50;
const LINUX_GETDENTS64: usize = 61;
const LINUX_NEWFSTATAT: usize = 79;
const LINUX_FSTAT: usize = 80;
const LINUX_SYNC: usize = 81;
const LINUX_FSYNC: usize = 82;
const LINUX_FDATASYNC: usize = 83;
const LINUX_FTRUNCATE: usize = 46;
const LINUX_DUP: usize = 23;
const LINUX_DUP3: usize = 24;
const LINUX_CLONE: usize = 220;
const LINUX_RISCV_HWPROBE: usize = 258;
const LINUX_RISCV_FLUSH_ICACHE: usize = 259;
const LINUX_GETCWD: usize = 17;
const LINUX_FCNTL: usize = 25;
const LINUX_UNLINKAT: usize = 35;
const LINUX_RENAMEAT: usize = 38;
const LINUX_RENAMEAT2: usize = 276;
const LINUX_IOCTL: usize = 29;
const LINUX_MKDIRAT: usize = 34;
const LINUX_LINKAT: usize = 37;
const LINUX_FCHMOD: usize = 52;
const LINUX_FCHMODAT: usize = 53;
const LINUX_FCHOWNAT: usize = 54;
const LINUX_FCHOWN: usize = 55;
const LINUX_SETREGID: usize = 143;
const LINUX_SETGID: usize = 144;
const LINUX_SETREUID: usize = 145;
const LINUX_SETUID: usize = 146;
const LINUX_SETRESUID: usize = 147;
const LINUX_GETRESUID: usize = 148;
const LINUX_SETRESGID: usize = 149;
const LINUX_GETRESGID: usize = 150;
const LINUX_SETFSUID: usize = 151;
const LINUX_SETFSGID: usize = 152;
const LINUX_GETGROUPS: usize = 158;
const LINUX_SETGROUPS: usize = 159;
const LINUX_UMASK: usize = 166;
const LINUX_SYMLINKAT: usize = 36;
const LINUX_FACCESSAT: usize = 48;
const LINUX_FACCESSAT2: usize = 439;
const LINUX_READLINKAT: usize = 78;
const LINUX_NANOSLEEP: usize = 101;
const LINUX_CLOCK_GETTIME: usize = 113;
const LINUX_SCHED_GETAFFINITY: usize = 123;
const LINUX_SIGALTSTACK: usize = 132;
const LINUX_RT_SIGACTION: usize = 134;
const LINUX_RT_SIGPROCMASK: usize = 135;
const LINUX_RT_SIGRETURN: usize = 139;
const LINUX_KILL: usize = 129;
const LINUX_TKILL: usize = 130;
const LINUX_TGKILL: usize = 131;
const LINUX_SETPGID: usize = 154;
const LINUX_GETPGID: usize = 155;
const LINUX_GETSID: usize = 156;
const LINUX_SETSID: usize = 157;
const LINUX_GETPPID: usize = 173;
const LINUX_PSELECT6: usize = 72;
const LINUX_PPOLL: usize = 73;
const LINUX_UNAME: usize = 160;
const LINUX_GETRUSAGE: usize = 165;
const LINUX_PRCTL: usize = 167;
const LINUX_GETTIMEOFDAY: usize = 169;
const LINUX_GETUID: usize = 174;
const LINUX_GETEUID: usize = 175;
const LINUX_GETGID: usize = 176;
const LINUX_GETEGID: usize = 177;
const LINUX_GETTID: usize = 178;
const LINUX_SYSINFO: usize = 179;
const LINUX_MADVISE: usize = 233;
const LINUX_PRLIMIT64: usize = 261;
const LINUX_GETRANDOM: usize = 278;
const LINUX_EXIT: usize = 93;
const LINUX_EXIT_GROUP: usize = 94;
const LINUX_GETPID: usize = 172;
const LINUX_BRK: usize = 214;
const LINUX_MMAP: usize = 222;
const LINUX_MUNMAP: usize = 215;
const LINUX_MPROTECT: usize = 226;
const LINUX_EXECVE: usize = 221;
const LINUX_WAIT4: usize = 260;
const LINUX_EVENTFD2: usize = 19;
const LINUX_EPOLL_CREATE1: usize = 20;
const LINUX_EPOLL_CTL: usize = 21;
const LINUX_EPOLL_PWAIT: usize = 22;
const LINUX_EPOLL_PWAIT2: usize = 441;
const LINUX_SIGNALFD4: usize = 74;
const LINUX_TIMERFD_CREATE: usize = 85;
const LINUX_TIMERFD_SETTIME: usize = 86;
const LINUX_TIMERFD_GETTIME: usize = 87;
const LINUX_SOCKET: usize = 198;
const LINUX_SOCKETPAIR: usize = 199;
const LINUX_BIND: usize = 200;
const LINUX_LISTEN: usize = 201;
const LINUX_ACCEPT: usize = 202;
const LINUX_CONNECT: usize = 203;
const LINUX_GETSOCKNAME: usize = 204;
const LINUX_GETPEERNAME: usize = 205;
const LINUX_SENDTO: usize = 206;
const LINUX_RECVFROM: usize = 207;
const LINUX_SETSOCKOPT: usize = 208;
const LINUX_GETSOCKOPT: usize = 209;
const LINUX_SHUTDOWN: usize = 210;
const LINUX_SENDMSG: usize = 211;
const LINUX_RECVMSG: usize = 212;
const LINUX_ACCEPT4: usize = 242;
const LINUX_MEMFD_CREATE: usize = 279;
const MAP_SHARED: usize = 0x01;
const MAP_PRIVATE: usize = 0x02;
const MAP_FIXED: usize = 0x10;
const MAP_ANONYMOUS: usize = 0x20;

const WNOHANG: usize = 1;
const WUNTRACED: usize = 2;
const WCONTINUED: usize = 8;

const ECHILD: isize = -(canq_common::syscall::ECHILD as isize);
const EAGAIN: isize = -(canq_common::syscall::EAGAIN as isize);
const EINTR: isize = -(canq_common::syscall::EINTR as isize);
const EFAULT: isize = -(canq_common::syscall::EFAULT as isize);
const EINVAL: isize = -(canq_common::syscall::EINVAL as isize);
const ESRCH: isize = -(canq_common::syscall::ESRCH as isize);
const ENOMEM: isize = -(canq_common::syscall::ENOMEM as isize);
const ENOEXEC: isize = -(canq_common::syscall::ENOEXEC as isize);
const ENOSYS: isize = -(canq_common::syscall::ENOSYS as isize);
const ENOENT: isize = -(canq_common::syscall::ENOENT as isize);
const ENAMETOOLONG: isize = -(canq_common::syscall::ENAMETOOLONG as isize);
const E2BIG: isize = -(canq_common::syscall::E2BIG as isize);
const EBADF: isize = -(canq_common::syscall::EBADF as isize);
const ENOTTY: isize = -(canq_common::syscall::ENOTTY as isize);
const ERANGE: isize = -(canq_common::syscall::ERANGE as isize);
const EAFNOSUPPORT: isize = -(canq_common::syscall::EAFNOSUPPORT as isize);
const EMSGSIZE: isize = -(canq_common::syscall::EMSGSIZE as isize);
const EOPNOTSUPP: isize = -(canq_common::syscall::EOPNOTSUPP as isize);
const EEXIST: isize = -(canq_common::syscall::EEXIST as isize);
const ENOTDIR: isize = -(canq_common::syscall::ENOTDIR as isize);

const MAX_USER_WRITE: usize = 16 * 1024;
const MAX_USER_READ: usize = 16384;
/// Bound one read/write syscall while still allowing large file I/O; the
/// actual copy is chunked through `MAX_USER_READ`/`MAX_USER_WRITE` buffers.
const MAX_USER_IO: usize = 16 * 1024 * 1024;

static USER_DONE: AtomicUsize = AtomicUsize::new(0);
static USER_ECALLS: AtomicUsize = AtomicUsize::new(0);
static USER_FAULTS: AtomicUsize = AtomicUsize::new(0);
static USER_EXIT_CODE: AtomicUsize = AtomicUsize::new(usize::MAX);
static LAST_FAULT_STVAL: AtomicUsize = AtomicUsize::new(0);
static LAST_MMAP_VA: AtomicUsize = AtomicUsize::new(0);
static TLB_TOUCHED: AtomicBool = AtomicBool::new(false);
static P2_READY: AtomicBool = AtomicBool::new(false);
static P2_EXIT: AtomicBool = AtomicBool::new(false);

// ---- ELF loader -----------------------------------------------------------

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const MAIN_PIE_BASE: usize = mm::USER_BASE + 0x0010_0000;
// The interpreter base sits above the stack and below the mmap window.  It
// must not be adjacent to MAIN_PIE_BASE: PIE images larger than the gap (Xorg
// is 1.7 MiB) would otherwise overlap their own loader.
const INTERP_BASE: usize = mm::USER_BASE + 0x0200_0000;
const PF_X: u32 = 1;
const PF_W: u32 = 2;

fn section<'a>(elf: &'a [u8], off: usize, len: usize) -> Result<&'a [u8], &'static str> {
    let end = off.checked_add(len).ok_or("ELF offset overflow")?;
    elf.get(off..end).ok_or("truncated ELF")
}

fn rd16(elf: &[u8], off: usize) -> Result<u16, &'static str> {
    let s = section(elf, off, 2)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn rd32(elf: &[u8], off: usize) -> Result<u32, &'static str> {
    let s = section(elf, off, 4)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn rd64(elf: &[u8], off: usize) -> Result<u64, &'static str> {
    let s = section(elf, off, 8)?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn segment_flags(pflags: u32) -> Result<PteFlags, &'static str> {
    if pflags & PF_X != 0 && pflags & PF_W != 0 {
        return Err("W+X segment");
    }
    if pflags & PF_X != 0 {
        Ok(PteFlags::user_rx())
    } else if pflags & PF_W != 0 {
        Ok(PteFlags::user_rw())
    } else {
        Ok(PteFlags::user_ro())
    }
}

unsafe fn load_segments(
    as_: *mut AddressSpace,
    elf: &[u8],
    phoff: usize,
    phentsize: usize,
    phnum: usize,
    entry: usize,
    base: usize,
) -> Result<(), &'static str> {
    let mut i = 0;
    while i < phnum {
        let off = phoff + i * phentsize;
        let p_type = rd32(elf, off)?;
        if p_type != PT_LOAD {
            i += 1;
            continue;
        }

        let p_flags = rd32(elf, off + 4)?;
        let p_offset = rd64(elf, off + 8)? as usize;
        let p_vaddr = base
            .checked_add(rd64(elf, off + 16)? as usize)
            .ok_or("segment base overflow")?;
        let p_filesz = rd64(elf, off + 32)? as usize;
        let p_memsz = rd64(elf, off + 40)? as usize;

        if p_filesz > p_memsz {
            return Err("segment filesz > memsz");
        }
        let vend = p_vaddr.checked_add(p_memsz).ok_or("segment overflow")?;
        if p_vaddr < mm::USER_BASE || vend > mm::USER_LIMIT {
            return Err("segment outside user window");
        }
        let fend = p_offset.checked_add(p_filesz).ok_or("segment offset overflow")?;
        if fend > elf.len() {
            return Err("segment outside ELF");
        }
        let flags = segment_flags(p_flags)?;

        let start = p_vaddr & !(PAGE_SIZE - 1);
        let end = (vend + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let mut va = start;
        while va < end {
            let frame = crate::slab_kernel::alloc_frame_pressure().ok_or("out of frames")?;
            let pa = frame.address();
            core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);

            let copy_start = va.max(p_vaddr);
            let copy_end = (va + PAGE_SIZE).min(p_vaddr + p_filesz);
            if copy_start < copy_end {
                let src = p_offset + (copy_start - p_vaddr);
                let n = copy_end - copy_start;
                core::ptr::copy_nonoverlapping(
                    elf.as_ptr().add(src),
                    (pa + (copy_start - va)) as *mut u8,
                    n,
                );
            }

            if let Err(e) = (*as_).map(va, pa, flags) {
                let _ = frames::free_frame(frame);
                return Err(match e {
                    PagingError::AlreadyMapped => "overlapping ELF segments",
                    _ => "failed to map ELF segment",
                });
            }
            #[cfg(board_vf2)]
            {
                // The loader builds a fresh tree, so every page must be
                // visible immediately.  A failure here would otherwise show
                // up as a mysterious instruction fault in user mode.
                let (mapped_pa, mapped_flags) =
                    (*as_).translate(va).expect("ELF page missing after map");
                assert_eq!(mapped_pa, pa, "ELF page mapped to the wrong frame");
                assert!(mapped_flags.user(), "ELF page is not user-accessible");
                assert_eq!(
                    mapped_flags.executable(),
                    flags.executable(),
                    "ELF page execute permission mismatch"
                );
                assert_eq!(
                    mapped_flags.writable(),
                    flags.writable(),
                    "ELF page write permission mismatch"
                );
            }
            va += PAGE_SIZE;
        }
        if end > start
            && (*as_)
                .add_region(start, (end - start) / PAGE_SIZE, flags)
                .is_err()
        {
            return Err("too many VMA regions for ELF");
        }
        i += 1;
    }

    let entry_ok = (*as_)
        .translate(entry)
        .map_or(false, |(_, f)| f.user() && f.executable());
    if !entry_ok {
        return Err("entry is not executable");
    }
    Ok(())
}

/// Map the signal-return trampoline:
///   li a7, 139
///   ecall
unsafe fn map_vdso(as_: *mut AddressSpace) -> Result<(), &'static str> {
    let frame = crate::slab_kernel::alloc_frame_pressure().ok_or("out of frames for vdso")?;
    let pa = frame.address();
    core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);
    let code = [0x93u8, 0x08, 0xb0, 0x08, 0x73, 0x00, 0x00, 0x00];
    core::ptr::copy_nonoverlapping(code.as_ptr(), pa as *mut u8, code.len());
    if (*as_)
        .map(mm::USER_VDSO_VA, pa, PteFlags::user_rx())
        .is_err()
    {
        let _ = frames::free_frame(frame);
        return Err("failed to map vdso");
    }
    (*as_)
        .add_region(mm::USER_VDSO_VA, 1, PteFlags::user_rx())
        .map_err(|_| "too many VMA regions for vdso")?;
    Ok(())
}

unsafe fn map_stack(as_: *mut AddressSpace) -> Result<(), &'static str> {
    let top = mm::USER_STACK_TOP;
    let guard = top - (mm::USER_STACK_PAGES + 1) * PAGE_SIZE;
    if (*as_).translate(guard).is_some() {
        return Err("stack guard overlaps image");
    }

    let start = top - mm::USER_STACK_PAGES * PAGE_SIZE;
    let mut va = start;
    while va < top {
        if (*as_).translate(va).is_some() {
            return Err("stack overlaps image");
        }
        let frame = crate::slab_kernel::alloc_frame_pressure().ok_or("out of frames")?;
        let pa = frame.address();
        core::ptr::write_bytes(pa as *mut u8, 0, PAGE_SIZE);
        if (*as_).map(va, pa, PteFlags::user_rw()).is_err() {
            let _ = frames::free_frame(frame);
            return Err("failed to map user stack");
        }
        va += PAGE_SIZE;
    }
    (*as_)
        .add_region(start, mm::USER_STACK_PAGES, PteFlags::user_rw())
        .map_err(|_| "too many VMA regions for stack")?;
    Ok(())
}

fn elf_header(elf: &[u8]) -> Result<(u16, usize, usize, usize, usize), &'static str> {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" {
        return Err("not an ELF");
    }
    if elf[4] != 2 || elf[5] != 1 {
        return Err("expected ELF64 little-endian");
    }
    if rd16(elf, 18)? != 243 {
        return Err("expected RISC-V ELF");
    }
    let e_type = rd16(elf, 16)?;
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err("expected ET_EXEC or ET_DYN");
    }
    let entry = rd64(elf, 24)? as usize;
    let phoff = rd64(elf, 32)? as usize;
    let phentsize = rd16(elf, 54)? as usize;
    let phnum = rd16(elf, 56)? as usize;
    if phentsize != 56 || phnum == 0 || phnum > 16 {
        return Err("bad program header table");
    }
    let ph_end = phentsize
        .checked_mul(phnum)
        .and_then(|n| phoff.checked_add(n))
        .ok_or("program header overflow")?;
    if ph_end > elf.len() {
        return Err("program headers truncated");
    }
    Ok((e_type, entry, phoff, phentsize, phnum))
}

fn phdr_address(
    elf: &[u8],
    phoff: usize,
    phentsize: usize,
    phnum: usize,
    base: usize,
) -> Option<usize> {
    let phend = phoff.checked_add(phnum * phentsize)?;
    let mut i = 0;
    while i < phnum {
        let off = phoff + i * phentsize;
        if rd32(elf, off).ok()? == PT_LOAD {
            let p_offset = rd64(elf, off + 8).ok()? as usize;
            let p_vaddr = rd64(elf, off + 16).ok()? as usize;
            let p_filesz = rd64(elf, off + 32).ok()? as usize;
            if phoff >= p_offset && phend <= p_offset.checked_add(p_filesz)? {
                return Some(base + p_vaddr + (phoff - p_offset));
            }
        }
        i += 1;
    }
    None
}

pub fn load_image(elf: &[u8]) -> Result<*mut AddressSpace, &'static str> {
    let (e_type, entry, phoff, phentsize, phnum) = elf_header(elf)?;
    let base = if e_type == ET_DYN { MAIN_PIE_BASE } else { 0 };
    let image_entry = base.checked_add(entry).ok_or("entry overflow")?;

    let as_ = AddressSpace::new().ok_or("out of frames for address space")?;
    if let Err(error) =
        unsafe { load_segments(as_, elf, phoff, phentsize, phnum, image_entry, base) }
    {
        unsafe { AddressSpace::destroy(as_) };
        return Err(error);
    }

    // PT_INTERP runs before the program image.  The interpreter is loaded
    // into the same address space at a fixed, non-overlapping base.
    let mut start_entry = image_entry;
    let mut interp_base = 0usize;
    let mut i = 0;
    while i < phnum {
        let off = phoff + i * phentsize;
        if rd32(elf, off)? == PT_INTERP {
            let p_offset = rd64(elf, off + 8)? as usize;
            let p_filesz = rd64(elf, off + 32)? as usize;
            let raw = section(elf, p_offset, p_filesz)?;
            let path = raw.strip_suffix(&[0]).unwrap_or(raw);
            if path.contains(&0) {
                unsafe { AddressSpace::destroy(as_) };
                return Err("interpreter path contains NUL");
            }
            let data = crate::fs::lookup(path).ok_or("interpreter not found")?;
            let (interp_type, interp_entry, iphoff, iphentsize, iphnum) = elf_header(data)?;
            if interp_type != ET_DYN && interp_type != ET_EXEC {
                unsafe { AddressSpace::destroy(as_) };
                return Err("bad interpreter type");
            }
            let ibase = if interp_type == ET_DYN {
                INTERP_BASE
            } else {
                0
            };
            let ientry = ibase
                .checked_add(interp_entry)
                .ok_or("interpreter entry overflow")?;
            if let Err(error) =
                unsafe { load_segments(as_, data, iphoff, iphentsize, iphnum, ientry, ibase) }
            {
                unsafe { AddressSpace::destroy(as_) };
                return Err(error);
            }
            start_entry = ientry;
            interp_base = ibase;
            break;
        }
        i += 1;
    }

    if let Err(error) = unsafe { map_vdso(as_) } {
        unsafe { AddressSpace::destroy(as_) };
        return Err(error);
    }

    if let Err(error) = unsafe { map_stack(as_) } {
        unsafe { AddressSpace::destroy(as_) };
        return Err(error);
    }

    let phdr = phdr_address(elf, phoff, phentsize, phnum, base).unwrap_or(0);
    unsafe {
        (*as_).entry = start_entry;
        (*as_).image_entry = image_entry;
        (*as_).interp_base = interp_base;
        (*as_).set_exec_path(b"/bin/canq-user");
        (*as_).stack_top = mm::USER_STACK_TOP;
        (*as_).phdr = phdr;
        (*as_).phnum = phnum;
        (*as_).phentsize = phentsize;
    }
    Ok(as_)
}

// ---- syscalls and traps ---------------------------------------------------

/// Spawn the first task of a newly loaded address space.  Takes ownership of
/// the caller's `AddressSpace` reference.
fn write_user_bytes(as_: *mut AddressSpace, va: usize, bytes: &[u8]) -> bool {
    let mut off = 0;
    while off < bytes.len() {
        let cur = va + off;
        let (pa, flags) = match unsafe { (*as_).translate(cur) } {
            Some(mapping) => mapping,
            None => return false,
        };
        if !flags.user() || !flags.writable() {
            return false;
        }
        let page_left = PAGE_SIZE - (cur & (PAGE_SIZE - 1));
        let n = core::cmp::min(page_left, bytes.len() - off);
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr().add(off),
                pa as *mut u8,
                n,
            );
        }
        off += n;
    }
    true
}

fn write_user_u64(as_: *mut AddressSpace, va: usize, value: u64) -> bool {
    write_user_bytes(as_, va, &value.to_ne_bytes())
}

/// Build the standard `[argc, argv..., NULL, envp..., NULL]` stack layout
/// below the initial user stack pointer.  Strings are written first, then
/// the pointer arrays, so the arrays never overwrite the strings.
const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_BASE: u64 = 7;
const AT_ENTRY: u64 = 9;
const AT_UID: u64 = 11;
const AT_EUID: u64 = 12;
const AT_GID: u64 = 13;
const AT_EGID: u64 = 14;
const AT_PLATFORM: u64 = 15;
const AT_HWCAP: u64 = 16;
const AT_CLKTCK: u64 = 17;
const AT_SECURE: u64 = 23;
const AT_RANDOM: u64 = 25;
const AT_EXECFN: u64 = 31;
const AUX_PAIRS: usize = 16;

fn build_user_stack(
    as_: *mut AddressSpace,
    argv: &[&[u8]],
    envp: &[&[u8]],
) -> Option<(usize, usize, usize)> {
    if argv.len() > MAX_USER_ARGS || envp.len() > MAX_USER_ARGS {
        return None;
    }
    let top = unsafe { (*as_).stack_top };
    let low = top - mm::USER_STACK_PAGES * PAGE_SIZE;
    let mut sp = top;

    let mut arg_ptrs = [0usize; MAX_USER_ARGS];
    for (i, arg) in argv.iter().enumerate() {
        sp = sp.checked_sub(arg.len() + 1)?;
        if sp < low
            || !write_user_bytes(as_, sp, arg)
            || !write_user_bytes(as_, sp + arg.len(), &[0])
        {
            return None;
        }
        arg_ptrs[i] = sp;
    }
    let mut env_ptrs = [0usize; MAX_USER_ARGS];
    for (i, env) in envp.iter().enumerate() {
        sp = sp.checked_sub(env.len() + 1)?;
        if sp < low
            || !write_user_bytes(as_, sp, env)
            || !write_user_bytes(as_, sp + env.len(), &[0])
        {
            return None;
        }
        env_ptrs[i] = sp;
    }

    // A platform string and 16 bytes for AT_RANDOM.  The bytes are a fixed
    // pattern, not a security boundary; they only give musl a nonzero stack
    // canary.
    let platform = b"riscv64\0";
    sp = sp.checked_sub(platform.len())?;
    if sp < low || !write_user_bytes(as_, sp, platform) {
        return None;
    }
    let platform_ptr = sp;
    sp = sp.checked_sub(16)?;
    if sp < low {
        return None;
    }
    let mut random = [0u8; 16];
    let mut i = 0;
    while i < random.len() {
        random[i] = 0x5a ^ (i as u8).wrapping_mul(17);
        i += 1;
    }
    if !write_user_bytes(as_, sp, &random) {
        return None;
    }
    let random_ptr = sp;

    let words = 1 + argv.len() + 1 + envp.len() + 1 + (AUX_PAIRS + 1) * 2;
    sp = sp.checked_sub(words * 8)? & !15;
    if sp < low {
        return None;
    }

    let argc = argv.len() as u64;
    if !write_user_u64(as_, sp, argc) {
        return None;
    }
    let argv_ptr = sp + 8;
    let mut cursor = argv_ptr;
    for ptr in &arg_ptrs[..argv.len()] {
        if !write_user_u64(as_, cursor, *ptr as u64) {
            return None;
        }
        cursor += 8;
    }
    if !write_user_u64(as_, cursor, 0) {
        return None;
    }
    cursor += 8;
    let envp_ptr = cursor;
    for ptr in &env_ptrs[..envp.len()] {
        if !write_user_u64(as_, cursor, *ptr as u64) {
            return None;
        }
        cursor += 8;
    }
    if !write_user_u64(as_, cursor, 0) {
        return None;
    }
    cursor += 8;

    let execfn = if argv.is_empty() { 0 } else { arg_ptrs[0] };
    let (phdr, phnum, phentsize, image_entry, interp_base) = unsafe {
        (
            (*as_).phdr,
            (*as_).phnum,
            (*as_).phentsize,
            (*as_).image_entry,
            (*as_).interp_base,
        )
    };
    let aux: [(u64, u64); AUX_PAIRS] = [
        (AT_PHDR, phdr as u64),
        (AT_PHENT, phentsize as u64),
        (AT_PHNUM, phnum as u64),
        (AT_PAGESZ, PAGE_SIZE as u64),
        (AT_BASE, interp_base as u64),
        (AT_ENTRY, image_entry as u64),
        (AT_UID, 0),
        (AT_EUID, 0),
        (AT_GID, 0),
        (AT_EGID, 0),
        (AT_PLATFORM, platform_ptr as u64),
        (AT_HWCAP, 0),
        (AT_CLKTCK, 100),
        (AT_SECURE, 0),
        (AT_RANDOM, random_ptr as u64),
        (AT_EXECFN, execfn as u64),
    ];
    for (kind, value) in aux {
        if !write_user_u64(as_, cursor, kind) || !write_user_u64(as_, cursor + 8, value) {
            return None;
        }
        cursor += 16;
    }
    if !write_user_u64(as_, cursor, AT_NULL) || !write_user_u64(as_, cursor + 8, 0) {
        return None;
    }
    Some((sp, argv_ptr, envp_ptr))
}

pub fn spawn_user_on(
    cpu: usize,
    name: &'static str,
    as_: *mut AddressSpace,
    mode: usize,
    prio: u8,
) -> *mut Task {
    spawn_user_on_impl(cpu, name, as_, mode, prio, false)
}

/// Spawn a user task and keep an extra reference for the caller.
pub fn spawn_user_on_pinned(
    cpu: usize,
    name: &'static str,
    as_: *mut AddressSpace,
    mode: usize,
    prio: u8,
) -> *mut Task {
    spawn_user_on_impl(cpu, name, as_, mode, prio, true)
}

fn spawn_user_on_impl(
    cpu: usize,
    name: &'static str,
    as_: *mut AddressSpace,
    mode: usize,
    prio: u8,
    pin: bool,
) -> *mut Task {
    let mode_arg = MODE_ARGS[mode];
    spawn_user_argv_impl(
        cpu,
        name,
        as_,
        &[b"/bin/canq-user", mode_arg],
        &[],
        prio,
        pin,
    )
}

/// Spawn a user task and keep an extra reference for the caller.
pub fn spawn_user_argv_pinned(
    cpu: usize,
    name: &'static str,
    as_: *mut AddressSpace,
    args: &[&[u8]],
    env: &[&[u8]],
    prio: u8,
) -> *mut Task {
    spawn_user_argv_impl(cpu, name, as_, args, env, prio, true)
}

/// Spawn the leader of a new process.  The process-table pid is reserved
/// before the task exists and becomes the leader's tid.
fn spawn_process_task(
    cpu: usize,
    name: &'static str,
    prio: u8,
    as_: *mut AddressSpace,
    parent_pid: u32,
    mut ctx: UserContext,
) -> *mut Task {
    let Some(pid) = (unsafe { crate::proc::create(parent_pid) }) else {
        unsafe {
            if AddressSpace::release(as_) {
                AddressSpace::destroy(as_);
                crate::mm::note_reaped();
            }
        }
        return core::ptr::null_mut();
    };
    ctx.id = Some(pid);
    ctx.tgid = pid;
    if !ctx.signal_parent.is_null() {
        let source = unsafe { (*ctx.signal_parent).tgid.load(Ordering::Acquire) };
        crate::proc::copy_actions(source, pid);
        crate::proc::copy_group(source, pid);
    }
    let task = sched::spawn_user_task(cpu, name, prio, as_, ctx);
    if task.is_null() {
        unsafe { crate::proc::abort(pid) };
    }
    task
}

/// Spawn an additional thread in an existing process.
fn spawn_thread_task(
    cpu: usize,
    name: &'static str,
    prio: u8,
    as_: *mut AddressSpace,
    ctx: UserContext,
) -> *mut Task {
    let pid = ctx.tgid;
    if !crate::proc::thread_created(pid) {
        unsafe {
            if AddressSpace::release(as_) {
                AddressSpace::destroy(as_);
                crate::mm::note_reaped();
            }
        }
        return core::ptr::null_mut();
    }
    let task = sched::spawn_user_task(cpu, name, prio, as_, ctx);
    if task.is_null() {
        crate::proc::thread_aborted(pid);
    }
    task
}

fn spawn_user_argv_impl(
    cpu: usize,
    name: &'static str,
    as_: *mut AddressSpace,
    args: &[&[u8]],
    env: &[&[u8]],
    prio: u8,
    pin: bool,
) -> *mut Task {
    let entry = unsafe { (*as_).entry };
    let (sp, argv, envp) = build_user_stack(as_, args, env).expect("user: failed to build argv stack");
    let mut frame = TrapFrame {
        regs: [0; 32],
        sepc: entry,
        sstatus: SSTATUS_SPIE | SSTATUS_FS_INITIAL,
        scause: 0,
        stval: 0,
    };
    frame.regs[2] = sp;
    frame.regs[10] = args.len();
    frame.regs[11] = argv;
    frame.regs[12] = envp;
    let task = spawn_process_task(
        cpu,
        name,
        prio,
        as_,
        0,
        UserContext {
            kentry: user_entry,
            id: None,
            entry,
            sp,
            arg: 0,
            frame: Some(frame),
            pin,
            stealable: false,
            tgid: 0,
            clear_child_tid: 0,
            signal_parent: core::ptr::null_mut(),
            vfork_parent: core::ptr::null_mut(),
        },
    );
    assert!(!task.is_null(), "user: failed to spawn the initial task");
    task
}

extern "C" fn user_entry(_kernel_arg: usize) {
    let t = current_task();
    // Do not let a timer trap land between restoring the user frame and the
    // final sret; a preempted enter_user can otherwise resume with the
    // kernel trampoline address in sepc.
    let _flags = crate::cpu::irq_save();
    let mm = unsafe { (*t).mm };
    assert!(!mm.is_null(), "user task without address space");

    // The per-task context is used for the initial process and clone()d
    // threads; `fork` supplies a full copied trap frame instead.
    let mut frame = match unsafe { (*t).user_frame } {
        Some(frame) => frame,
        None => {
            let entry = unsafe { (*t).user_entry };
            let sp = unsafe { (*t).user_sp };
            let arg = unsafe { (*t).user_arg };
            let mut frame = TrapFrame {
                regs: [0; 32],
                sepc: entry,
                // SPP = 0 (return to U), SPIE = 1 (enable interrupts in U).
                sstatus: SSTATUS_SPIE | SSTATUS_FS_INITIAL,
                scause: 0,
                stval: 0,
            };
            frame.regs[2] = sp;
            frame.regs[10] = arg;
            frame
        }
    };
    if frame.sepc < mm::USER_BASE
        || frame.sepc >= mm::USER_LIMIT
        || frame.sstatus & crate::trap::SSTATUS_SPP != 0
    {
        crate::println!(
            "[user] bad entry: id={} name={} sepc={:#x} sstatus={:#x} entry={:#x}",
            unsafe { (*t).id },
            unsafe { (*t).name },
            frame.sepc,
            frame.sstatus,
            unsafe { (*t).user_entry },
        );
        panic!("user entry outside the user window");
    }
    unsafe { crate::trap::enter_user(&mut frame) }
}

pub(crate) fn copy_from_user(ptr: usize, dst: &mut [u8]) -> Result<(), isize> {
    let len = dst.len();
    let end = ptr.checked_add(len).ok_or(EFAULT)?;
    if ptr < mm::USER_BASE || end > mm::USER_LIMIT {
        return Err(EFAULT);
    }
    if len == 0 {
        return Ok(());
    }

    let t = current_task();
    let as_ = unsafe { (*t).mm };
    if as_.is_null() {
        return Err(EFAULT);
    }

    let mut page = ptr & !(PAGE_SIZE - 1);
    while page < end {
        let mapped = unsafe { (*as_).translate(page) };
        match mapped {
            Some((_, flags)) if flags.user() && flags.readable() => {}
            _ => return Err(EFAULT),
        }
        page += PAGE_SIZE;
    }

    unsafe {
        asm!("csrs sstatus, {}", in(reg) SSTATUS_SUM, options(nostack));
        let mut i = 0;
        while i < len {
            dst[i] = core::ptr::read_volatile((ptr + i) as *const u8);
            i += 1;
        }
        asm!("csrc sstatus, {}", in(reg) SSTATUS_SUM, options(nostack));
    }
    Ok(())
}

pub(crate) fn copy_to_user(ptr: usize, src: &[u8]) -> Result<(), isize> {
    let len = src.len();
    let end = ptr.checked_add(len).ok_or(EFAULT)?;
    if ptr < mm::USER_BASE || end > mm::USER_LIMIT {
        return Err(EFAULT);
    }
    if len == 0 {
        return Ok(());
    }

    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return Err(EFAULT);
    }
    let mut page = ptr & !(PAGE_SIZE - 1);
    while page < end {
        match unsafe { (*as_).translate(page) } {
            // A COW page is writable from the process's point of view; the
            // first S-mode store faults and the trap handler copies it.
            Some((_, flags)) if flags.user() && (flags.writable() || flags.cow()) => {}
            _ => return Err(EFAULT),
        }
        page += PAGE_SIZE;
    }

    unsafe {
        asm!("csrs sstatus, {}", in(reg) SSTATUS_SUM, options(nostack));
        let mut i = 0;
        while i < len {
            core::ptr::write_volatile((ptr + i) as *mut u8, src[i]);
            i += 1;
        }
        asm!("csrc sstatus, {}", in(reg) SSTATUS_SUM, options(nostack));
    }
    Ok(())
}

/// Atomically compare and exchange a user-space u32.  The page is validated
/// first; RISC-V LR/SC then provides the same atomicity as user `amoswap`.
pub(crate) fn copy_u32_from_user(addr: usize) -> Result<u32, isize> {
    if addr & 3 != 0 {
        return Err(EINVAL);
    }
    let mut raw = [0u8; 4];
    copy_from_user(addr, &mut raw)?;
    Ok(u32::from_ne_bytes(raw))
}

pub(crate) fn user_cmpxchg_u32(addr: usize, expected: u32, new: u32) -> Result<u32, isize> {
    if addr & 3 != 0 {
        return Err(EINVAL);
    }
    let mut probe = [0u8; 4];
    copy_from_user(addr, &mut probe)?;
    let mut old = expected;
    unsafe {
        asm!("csrs sstatus, {}", in(reg) SSTATUS_SUM, options(nostack));
        loop {
            asm!(
                "lr.w {old}, 0({ptr})",
                old = out(reg) old,
                ptr = in(reg) addr,
                options(nostack)
            );
            if old != expected {
                break;
            }
            let status: u32;
            asm!(
                "sc.w {status}, {new}, 0({ptr})",
                status = out(reg) status,
                new = in(reg) new,
                ptr = in(reg) addr,
                options(nostack)
            );
            if status == 0 {
                old = expected;
                break;
            }
        }
        asm!("csrc sstatus, {}", in(reg) SSTATUS_SUM, options(nostack));
    }
    Ok(old)
}


fn copy_path(ptr: usize, dst: &mut [u8]) -> Result<usize, isize> {
    let mut i = 0;
    while i < dst.len() {
        let mut byte = [0u8; 1];
        copy_from_user(ptr + i, &mut byte)?;
        if byte[0] == 0 {
            return Ok(i);
        }
        dst[i] = byte[0];
        i += 1;
    }
    Err(ENAMETOOLONG)
}

/// Copy one NUL-terminated argv/envp vector into `data`, appending at
/// `used`.  The caller keeps the `(offset, length)` ranges so that
/// `build_user_stack` can write the strings into the new address space.
fn copy_user_argv(
    ptr: usize,
    data: &mut [u8],
    used: &mut usize,
    ranges: &mut [(usize, usize); MAX_USER_ARGS],
) -> Result<usize, isize> {
    if ptr == 0 {
        return Ok(0);
    }
    let mut i = 0;
    while i < MAX_USER_ARGS {
        let mut word = [0u8; 8];
        copy_from_user(ptr + i * 8, &mut word)?;
        let item = u64::from_ne_bytes(word) as usize;
        if item == 0 {
            return Ok(i);
        }
        let start = *used;
        let mut len = 0;
        loop {
            if len == MAX_ARG_LEN || start + len == data.len() {
                return Err(E2BIG);
            }
            let mut byte = [0u8; 1];
            copy_from_user(item + len, &mut byte)?;
            if byte[0] == 0 {
                break;
            }
            data[start + len] = byte[0];
            len += 1;
        }
        ranges[i] = (start, len);
        *used += len;
        i += 1;
    }
    Err(E2BIG)
}

/// Replace the current process with an ELF from the read-only image backend.
/// `argv`/`envp` are not interpreted yet; the embedded test program still
/// receives its mode in `a0`.
fn sys_execve(
    frame: &mut TrapFrame,
    path_ptr: usize,
    argv_ptr: usize,
    envp_ptr: usize,
) -> isize {
    let task = current_task();
    let old = unsafe { (*task).mm };
    if old.is_null() {
        return EFAULT;
    }
    let vfork_parent = unsafe { (*task).vfork_parent.load(Ordering::Acquire) };
    if unsafe { (*old).refs() } != 1 {
        return EAGAIN;
    }

    let mut raw_path = [0u8; 128];
    let raw_len = match copy_path(path_ptr, &mut raw_path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let mut path = [0u8; 128];
    let len = match resolve_path(old, AT_FDCWD, &raw_path[..raw_len], &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    // Scripts are not ELF images.  Return ENOEXEC so the shell can fall back
    // to interpreting them (POSIX execve behavior); mapping the loader error
    // to ENOMEM made `./script` report "Out of memory".
    match crate::vfs::with_file(&path[..len], |data| data.starts_with(b"\x7fELF")) {
        Ok(true) => {}
        Ok(false) => return ENOEXEC,
        Err(error) => return error,
    }
    let image = match crate::vfs::with_file(&path[..len], load_image) {
        Ok(result) => result,
        Err(error) => return error,
    };
    let new_as = match image {
        Ok(as_) => as_,
        Err(_) => return ENOMEM,
    };
    // Report the symlink-resolved path in /proc/self/exe, not the link the
    // caller happened to use.
    let mut resolved = [0u8; 64];
    let resolved_len = match crate::vfs::resolve_into(&path[..len], true, &mut resolved) {
        Ok(_) => resolved.iter().position(|&byte| byte == 0).unwrap_or(0),
        Err(_) => 0,
    };
    let exec_path: &[u8] = if resolved_len != 0 {
        &resolved[..resolved_len]
    } else {
        &path[..len]
    };
    unsafe {
        (*new_as).set_exec_path(exec_path);
        (*task).exec_path.lock().set(exec_path);
        let cwd = (*old).cwd();
        (*new_as).set_cwd(cwd);
        (*new_as).inherit_fds(&*old);
        crate::signal::reset_on_exec(task);
    }
    let entry = unsafe { (*new_as).entry };

    let mut argc;
    let (stack, argv, envp) = {
        let mut exec = EXEC_ARGS.lock();
        let ExecArgs {
            data,
            arg_ranges,
            env_ranges,
        } = &mut *exec;
        let mut used = 0;
        argc = match copy_user_argv(argv_ptr, data, &mut used, arg_ranges) {
            Ok(n) => n,
            Err(error) => return error,
        };
        let envc = match copy_user_argv(envp_ptr, data, &mut used, env_ranges) {
            Ok(n) => n,
            Err(error) => return error,
        };
        // With no user argv, provide the legacy [path, mode] pair so the
        // embedded test image can still select its scenario.
        let default_args: [&[u8]; 2] = [&path[..len], b"0"];
        let layout = {
            let mut args: [&[u8]; MAX_USER_ARGS] = [b""; MAX_USER_ARGS];
            let mut envs: [&[u8]; MAX_USER_ARGS] = [b""; MAX_USER_ARGS];
            let mut i = 0;
            while i < argc {
                let (start, len) = arg_ranges[i];
                args[i] = &data[start..start + len];
                i += 1;
            }
            i = 0;
            while i < envc {
                let (start, len) = env_ranges[i];
                envs[i] = &data[start..start + len];
                i += 1;
            }
            if argc == 0 {
                argc = 2;
                build_user_stack(new_as, &default_args, &envs[..envc])
            } else {
                build_user_stack(new_as, &args[..argc], &envs[..envc])
            }
        };
        match layout {
            Some(layout) => layout,
            None => return ENOMEM,
        }
    };

    unsafe {
        (*task).mm = new_as;
        crate::proc::set_mm((*task).tgid.load(Ordering::Acquire), new_as);
        (*task).user_entry = entry;
        (*task).user_sp = stack;
        (*task).user_arg = 0;
        (*task).user_frame = None;
        (*task).fpu = crate::sched::FpuState::zero();
    }
    unsafe { crate::asm::fpu_restore((*task).fpu.as_ptr()) };

    crate::mm::switch_to(old, new_as);
    if unsafe { AddressSpace::release(old) } {
        unsafe { AddressSpace::destroy(old) };
        crate::mm::note_reaped();
    }
    if !vfork_parent.is_null() {
        unsafe {
            (*task)
                .vfork_parent
                .store(core::ptr::null_mut(), Ordering::Release);
            (*vfork_parent).vfork_done.store(true, Ordering::Release);
        }
    }

    frame.regs = [0; 32];
    frame.regs[2] = stack;
    frame.regs[10] = argc;
    frame.regs[11] = argv;
    frame.regs[12] = envp;
    frame.sepc = entry;
    frame.sstatus = SSTATUS_SPIE | SSTATUS_FS_INITIAL;
    frame.scause = 0;
    frame.stval = 0;
    0
}

fn sys_write(ptr: usize, len: usize) -> isize {
    if len > MAX_USER_IO {
        return EINVAL;
    }
    let mut buf = [0u8; MAX_USER_WRITE];
    let mut done = 0;
    while done < len {
        let chunk = core::cmp::min(MAX_USER_WRITE, len - done);
        let dst = match ptr.checked_add(done) {
            Some(dst) => dst,
            None => return EFAULT,
        };
        if let Err(error) = copy_from_user(dst, &mut buf[..chunk]) {
            return error;
        }
        console::write_bytes(&buf[..chunk]);
        done += chunk;
    }
    done as isize
}

fn sys_write_fd(fd: usize, ptr: usize, len: usize) -> isize {
    if len > MAX_USER_IO {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut buf = [0u8; MAX_USER_WRITE];
    let mut done = 0;
    while done < len {
        let chunk = core::cmp::min(MAX_USER_WRITE, len - done);
        let src = match ptr.checked_add(done) {
            Some(src) => src,
            None => return EFAULT,
        };
        if let Err(error) = copy_from_user(src, &mut buf[..chunk]) {
            return error;
        }
        match unsafe { (*as_).write_fd(fd, &buf[..chunk]) } {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(error) if error == EAGAIN => {
                if unsafe { (*as_).is_nonblock(fd) } {
                    // A short write is reported as progress; the caller
                    // retries from the current offset.
                    if done > 0 {
                        return done as isize;
                    }
                    return EAGAIN;
                }
                if crate::signal::pending_unblocked(current_task()) {
                    return EINTR;
                }
                crate::cpu::enable_irqs();
                sched::yield_now();
                crate::cpu::disable_irqs();
            }
            Err(-32) => {
                crate::signal::send_current(crate::signal::SIGPIPE);
                return -32;
            }
            Err(error) => return error,
        }
    }
    done as isize
}

fn sys_readv(fd: usize, iov_ptr: usize, count: usize) -> isize {
    if count > 64 || (iov_ptr == 0 && count != 0) {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut vecs = [(0usize, 0usize); 64];
    let mut total = 0usize;
    let mut i = 0;
    while i < count {
        let mut raw = [0u8; 16];
        if let Err(error) = copy_from_user(iov_ptr + i * 16, &mut raw) {
            return error;
        }
        let base = u64::from_ne_bytes(raw[0..8].try_into().unwrap()) as usize;
        let len = u64::from_ne_bytes(raw[8..16].try_into().unwrap()) as usize;
        if len > MAX_USER_IO || total.saturating_add(len) > MAX_USER_IO {
            return EINVAL;
        }
        vecs[i] = (base, len);
        total += len;
        i += 1;
    }
    if total == 0 {
        return 0;
    }
    // musl's stdio uses readv to fill its internal buffer and the caller's
    // buffer in one call.  Read once into a kernel buffer, then scatter.
    let mut buf = [0u8; MAX_USER_READ];
    let want = core::cmp::min(total, buf.len());
    let n = loop {
        match unsafe { (*as_).read_fd(fd, &mut buf[..want]) } {
            Ok(n) => break n,
            Err(error) if error == EAGAIN => {
                if unsafe { (*as_).is_nonblock(fd) } {
                    return EAGAIN;
                }
                if crate::signal::pending_unblocked(current_task()) {
                    return EINTR;
                }
                crate::cpu::enable_irqs();
                sched::yield_now();
                crate::cpu::disable_irqs();
            }
            Err(error) => return error,
        }
    };
    let mut off = 0usize;
    let mut i = 0;
    while i < count && off < n {
        let (base, len) = vecs[i];
        let chunk = core::cmp::min(len, n - off);
        if chunk != 0 {
            if let Err(error) = copy_to_user(base, &buf[off..off + chunk]) {
                return error;
            }
            off += chunk;
        }
        i += 1;
    }
    n as isize
}

fn sys_writev(fd: usize, iov_ptr: usize, count: usize) -> isize {
    if count > 64 || iov_ptr == 0 && count != 0 {
        return EINVAL;
    }
    let mut total = 0usize;
    let mut i = 0;
    while i < count {
        let mut raw = [0u8; 16];
        if let Err(error) = copy_from_user(iov_ptr + i * 16, &mut raw) {
            return error;
        }
        let base = u64::from_ne_bytes(raw[0..8].try_into().unwrap()) as usize;
        let len = u64::from_ne_bytes(raw[8..16].try_into().unwrap()) as usize;
        if len > MAX_USER_IO || total.saturating_add(len) > MAX_USER_IO {
            return EINVAL;
        }
        if len != 0 {
            let n = sys_write_fd(fd, base, len);
            if n < 0 {
                // POSIX: once part of the vector has been written, return
                // the byte count so the caller can retry the remainder.
                if total > 0 {
                    return total as isize;
                }
                return n;
            }
            total += n as usize;
            if (n as usize) < len {
                // A non-blocking socket accepted only part of this iovec.
                // Do not skip ahead to the next one: that would reorder and
                // corrupt the stream.  The caller retries the remainder.
                break;
            }
        }
        i += 1;
    }
    total as isize
}

fn is_linux_syscall(nr: usize) -> bool {
    matches!(
        nr,
        LINUX_OPENAT
            | LINUX_CLOSE
            | LINUX_SYNC
            | LINUX_FSYNC
            | LINUX_FDATASYNC
            | LINUX_LSEEK
            | LINUX_READ
            | LINUX_WRITE
            | LINUX_READV
            | LINUX_WRITEV
            | LINUX_PREAD64
            | LINUX_PIPE2
            | LINUX_CHDIR
            | LINUX_FCHDIR
            | LINUX_GETDENTS64
            | LINUX_NEWFSTATAT
            | LINUX_FSTAT
            | LINUX_FTRUNCATE
            | LINUX_DUP
            | LINUX_DUP3
            | LINUX_MKDIRAT
            | LINUX_LINKAT
            | LINUX_FCHMOD
            | LINUX_FCHMODAT
            | LINUX_FCHOWNAT
            | LINUX_FCHOWN
            | LINUX_SETREGID
            | LINUX_SETGID
            | LINUX_SETREUID
            | LINUX_SETUID
            | LINUX_SETRESUID
            | LINUX_GETRESUID
            | LINUX_SETRESGID
            | LINUX_GETRESGID
            | LINUX_SETFSUID
            | LINUX_SETFSGID
            | LINUX_GETGROUPS
            | LINUX_SETGROUPS
            | LINUX_UMASK
            | LINUX_SYMLINKAT
            | LINUX_CLONE
            | LINUX_RISCV_HWPROBE
            | LINUX_RISCV_FLUSH_ICACHE
            | LINUX_EVENTFD2
            | LINUX_EPOLL_CREATE1
            | LINUX_EPOLL_CTL
            | LINUX_EPOLL_PWAIT
            | LINUX_EPOLL_PWAIT2
            | LINUX_SIGNALFD4
            | LINUX_TIMERFD_CREATE
            | LINUX_TIMERFD_SETTIME
            | LINUX_TIMERFD_GETTIME
            | LINUX_SOCKET
            | LINUX_SOCKETPAIR
            | LINUX_BIND
            | LINUX_LISTEN
            | LINUX_ACCEPT
            | LINUX_CONNECT
            | LINUX_GETSOCKNAME
            | LINUX_GETPEERNAME
            | LINUX_SENDTO
            | LINUX_RECVFROM
            | LINUX_SETSOCKOPT
            | LINUX_GETSOCKOPT
            | LINUX_SHUTDOWN
            | LINUX_SENDMSG
            | LINUX_RECVMSG
            | LINUX_ACCEPT4
            | LINUX_MEMFD_CREATE
            | LINUX_GETCWD
            | LINUX_FCNTL
            | LINUX_UNLINKAT
            | LINUX_RENAMEAT
            | LINUX_RENAMEAT2
            | LINUX_IOCTL
            | LINUX_FACCESSAT
            | LINUX_FACCESSAT2
            | LINUX_READLINKAT
            | LINUX_NANOSLEEP
            | LINUX_CLOCK_GETTIME
            | LINUX_SCHED_GETAFFINITY
            | LINUX_SIGALTSTACK
            | LINUX_RT_SIGACTION
            | LINUX_RT_SIGPROCMASK
            | LINUX_KILL
            | LINUX_TKILL
            | LINUX_TGKILL
            | LINUX_SETPGID
            | LINUX_GETPGID
            | LINUX_GETSID
            | LINUX_SETSID
            | LINUX_GETPPID
            | LINUX_PSELECT6
            | LINUX_PPOLL
            | LINUX_UNAME
            | LINUX_GETRUSAGE
            | LINUX_PRCTL
            | LINUX_GETTIMEOFDAY
            | LINUX_GETUID
            | LINUX_GETEUID
            | LINUX_GETGID
            | LINUX_GETEGID
            | LINUX_GETTID
            | LINUX_SYSINFO
            | LINUX_MADVISE
            | LINUX_PRLIMIT64
            | LINUX_GETRANDOM
            | LINUX_EXIT
            | LINUX_EXIT_GROUP
            | LINUX_GETPID
            | LINUX_MMAP
            | LINUX_MUNMAP
            | LINUX_MPROTECT
            | LINUX_EXECVE
            | LINUX_WAIT4
            | LINUX_SET_TID_ADDRESS
            | LINUX_SET_ROBUST_LIST
            | LINUX_GET_ROBUST_LIST
            | LINUX_FUTEX
            | LINUX_BRK
    )
}

fn linux_ecall(
    frame: &mut TrapFrame,
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) {
    let ret = match nr {
        LINUX_OPENAT => sys_openat(a0, a1, a2, a3),
        LINUX_CLOSE => sys_close(a0),
        LINUX_SYNC => 0,
        LINUX_FSYNC | LINUX_FDATASYNC => sys_fsync(a0),
        LINUX_LSEEK => sys_lseek(a0, a1 as isize, a2),
        LINUX_READ => sys_read(a0, a1, a2),
        LINUX_WRITE => sys_write_fd(a0, a1, a2),
        LINUX_WRITEV => sys_writev(a0, a1, a2),
        LINUX_PREAD64 => sys_pread64(a0, a1, a2, a3),
        LINUX_GETDENTS64 => sys_getdents64(a0, a1, a2),
        LINUX_PIPE2 => sys_pipe2(a0, a1),
        LINUX_CHDIR => sys_chdir(a0),
        LINUX_FCHDIR => sys_fchdir(a0),
        LINUX_FSTAT => sys_fstat(a0, a1),
        LINUX_FTRUNCATE => sys_ftruncate(a0, a1),
        LINUX_DUP => sys_dup(a0),
        LINUX_DUP3 => sys_dup3(a0, a1, a2),
        LINUX_CLONE => sys_linux_clone(frame, a0, a1, a2, a3, a4),
        LINUX_RISCV_HWPROBE | LINUX_RISCV_FLUSH_ICACHE => 0,
        LINUX_NEWFSTATAT => sys_fstatat(a0, a1, a2, a3),
        LINUX_GETCWD => sys_getcwd(a0, a1),
        LINUX_FCNTL => sys_fcntl(a0, a1, a2),
        LINUX_UNLINKAT => sys_unlinkat(a0, a1, a2),
        LINUX_MKDIRAT => sys_mkdirat(a0, a1),
        LINUX_LINKAT => sys_linkat(a0, a1, a2, a3, a4),
        LINUX_FCHMOD | LINUX_FCHMODAT | LINUX_FCHOWNAT | LINUX_FCHOWN => 0,
        LINUX_SETREGID | LINUX_SETGID | LINUX_SETREUID | LINUX_SETUID
        | LINUX_SETRESUID | LINUX_SETRESGID | LINUX_SETFSUID | LINUX_SETFSGID
        | LINUX_SETGROUPS => 0,
        LINUX_GETRESUID | LINUX_GETRESGID => sys_getresid(a0, a1, a2),
        LINUX_GETGROUPS => 0,
        LINUX_UMASK => 0o022,
        LINUX_SYMLINKAT => sys_symlinkat(a0, a1, a2),
        LINUX_RENAMEAT => sys_renameat2(a0, a1, a2, a3, 0),
        LINUX_RENAMEAT2 => sys_renameat2(a0, a1, a2, a3, a4),
        LINUX_IOCTL => sys_ioctl(a0, a1, a2),
        // GIO uses faccessat2 with AT_SYMLINK_NOFOLLOW/AT_EACCESS.  The
        // system runs as root, so existence is the only check that matters.
        LINUX_FACCESSAT | LINUX_FACCESSAT2 => sys_faccessat(a0, a1),
        LINUX_READLINKAT => sys_readlinkat(a0, a1, a2, a3),
        LINUX_NANOSLEEP => sys_nanosleep(a0, a1),
        LINUX_CLOCK_GETTIME => sys_clock_gettime(a1),
        LINUX_SCHED_GETAFFINITY => sys_sched_getaffinity(a1, a2),
        LINUX_SIGALTSTACK => sys_sigaltstack(a1),
        LINUX_RT_SIGACTION => sys_rt_sigaction(a0, a1, a2, a3),
        LINUX_RT_SIGPROCMASK => sys_rt_sigprocmask(a0, a1, a2, a3),
        LINUX_KILL => sys_kill(a0 as isize, a1),
        LINUX_TKILL => sys_tkill(a0, a1),
        LINUX_TGKILL => sys_tgkill(a0, a1, a2),
        LINUX_SETPGID => sys_setpgid(a0 as isize, a1 as isize),
        LINUX_GETPGID => sys_getpgid(a0 as isize),
        LINUX_GETSID => sys_getsid(a0 as isize),
        LINUX_SETSID => sys_setsid(),
        LINUX_GETPPID => sys_getppid(),
        LINUX_PSELECT6 => sys_pselect6(a0, a1, a2, a3, a4, a5),
        LINUX_PPOLL => sys_ppoll(a0, a1, a2),
        LINUX_EVENTFD2 => sys_eventfd2(a0, a1),
        LINUX_EPOLL_CREATE1 => sys_epoll_create1(a0),
        LINUX_EPOLL_CTL => sys_epoll_ctl(a0, a1, a2, a3),
        LINUX_EPOLL_PWAIT => sys_epoll_pwait(a0, a1, a2, a3, false),
        LINUX_EPOLL_PWAIT2 => sys_epoll_pwait(a0, a1, a2, a3, true),
        LINUX_SIGNALFD4 => sys_signalfd4(a0, a1, a2, a3),
        LINUX_TIMERFD_CREATE => sys_timerfd_create(a0, a1),
        LINUX_TIMERFD_SETTIME => sys_timerfd_settime(a0, a1, a2, a3),
        LINUX_TIMERFD_GETTIME => sys_timerfd_gettime(a0, a1),
        LINUX_MEMFD_CREATE => sys_memfd_create(a0, a1),
        LINUX_SOCKET => sys_socket(a0, a1, a2),
        LINUX_SOCKETPAIR => sys_socketpair(a0, a1, a2, a3),
        LINUX_BIND => sys_bind(a0, a1, a2),
        LINUX_LISTEN => sys_listen(a0, a1),
        LINUX_ACCEPT => sys_accept4(a0, a1, a2, 0),
        LINUX_ACCEPT4 => sys_accept4(a0, a1, a2, a3),
        LINUX_CONNECT => sys_connect(a0, a1, a2),
        LINUX_GETSOCKNAME => sys_getsockname(a0, a1, a2),
        LINUX_GETPEERNAME => sys_getpeername(a0, a1, a2),
        LINUX_SENDTO => sys_sendto(a0, a1, a2, a3, a4, a5),
        LINUX_RECVFROM => sys_recvfrom(a0, a1, a2, a3, a4, a5),
        LINUX_SETSOCKOPT => sys_setsockopt(a0, a1, a2, a3, a4),
        LINUX_GETSOCKOPT => sys_getsockopt(a0, a1, a2, a3, a4),
        LINUX_SHUTDOWN => sys_shutdown(a0, a1),
        LINUX_SENDMSG => sys_sendmsg(a0, a1, a2),
        LINUX_RECVMSG => sys_recvmsg(a0, a1, a2),
        LINUX_UNAME => sys_uname(a0),
        LINUX_GETRUSAGE => sys_zero_user(a1, 144),
        LINUX_PRCTL => 0,
        LINUX_GETTIMEOFDAY => sys_gettimeofday(a0),
        LINUX_GETUID | LINUX_GETEUID | LINUX_GETGID | LINUX_GETEGID => 0,
        LINUX_GETTID => unsafe { (*current_task()).id as isize },
        LINUX_SYSINFO => sys_sysinfo(a0),
        LINUX_MADVISE => 0,
        LINUX_PRLIMIT64 => sys_prlimit64(a1, a2, a3),
        LINUX_GETRANDOM => sys_getrandom(a0, a1),
        LINUX_READV => sys_readv(a0, a1, a2),
        LINUX_EXIT => {
            let status = a0 & 0xff;
            let cur = current_task();
            if unsafe {
                canq_common::process::is_leader(
                    (*cur).id,
                    (*cur).tgid.load(Ordering::Acquire),
                )
            } {
                USER_EXIT_CODE.store(status, Ordering::Release);
                USER_DONE.fetch_add(1, Ordering::Release);
            }
            task_exit_with_status(status);
        }
        LINUX_EXIT_GROUP => {
            let status = a0 & 0xff;
            USER_EXIT_CODE.store(status, Ordering::Release);
            USER_DONE.fetch_add(1, Ordering::Release);
            sched::exit_group(status);
        }
        LINUX_GETPID => unsafe { (*current_task()).tgid.load(Ordering::Acquire) as isize },
        LINUX_MMAP => {
            let fixed = a3 & MAP_FIXED != 0;
            let fb = unsafe {
                (*current_task())
                    .mm
                    .as_ref()
                    .is_some_and(|mm| mm.is_fb_fd(a4))
            };
            if a3 & MAP_ANONYMOUS != 0 {
                if a4 != usize::MAX || a5 != 0 {
                    EINVAL
                } else if fixed {
                    sys_mmap_fixed(a0, a1, a2, usize::MAX, 0)
                } else {
                    sys_mmap(a1, a2)
                }
            } else if a3 & MAP_SHARED != 0 {
                let mem = unsafe {
                    (*current_task())
                        .mm
                        .as_ref()
                        .is_some_and(|mm| mm.mem_fd(a4).is_some())
                };
                if fb {
                    sys_mmap_fb(a1, a2, a5)
                } else if mem {
                    sys_mmap_shared(a1, a2, a4, a5)
                } else {
                    ENOSYS
                }
            } else if a3 & MAP_PRIVATE == 0 {
                ENOSYS
            } else if a4 == usize::MAX || !a5.is_multiple_of(PAGE_SIZE) {
                EINVAL
            } else if fixed {
                sys_mmap_fixed(a0, a1, a2, a4, a5)
            } else {
                sys_mmap_file(a1, a2, a4, a5)
            }
        }
        LINUX_BRK => sys_brk(a0),
        LINUX_MUNMAP => sys_munmap(a0, a1),
        LINUX_MPROTECT => sys_mprotect(a0, a1, a2),
        LINUX_EXECVE => {
            let result = sys_execve(frame, a0, a1, a2);
            if result == 0 {
                return;
            }
            result
        }
        LINUX_WAIT4 => sys_waitpid_linux(a0 as isize, a1, a2),
        LINUX_SET_TID_ADDRESS => sys_set_tid_address(a0),
        LINUX_SET_ROBUST_LIST => sys_set_robust_list(a0, a1),
        LINUX_GET_ROBUST_LIST => sys_get_robust_list(a0, a1, a2),
        LINUX_FUTEX => sys_futex(a0, a1, a2, a3, a4, a5),
        _ => ENOSYS,
    };
    let action = if ret == EINTR
        && restartable_syscall(nr)
        && crate::signal::restart_pending(current_task())
    {
        // Leave a0/sepc untouched: the signal handler runs first, then
        // rt_sigreturn re-executes the ecall with its original arguments.
        canq_common::trap::SyscallAction::Restart
    } else {
        canq_common::trap::SyscallAction::Return(ret as i64)
    };
    canq_common::trap::apply(frame, action);
}

fn restartable_syscall(nr: usize) -> bool {
    matches!(
        nr,
        LINUX_READ
            | LINUX_WRITE
            | LINUX_WAIT4
            | LINUX_PSELECT6
            | LINUX_PPOLL
            | LINUX_EPOLL_PWAIT
            | LINUX_EPOLL_PWAIT2
            | LINUX_ACCEPT
            | LINUX_ACCEPT4
            | LINUX_RECVFROM
            | LINUX_RECVMSG
            | LINUX_SENDTO
            | LINUX_SENDMSG
    )
}

fn sys_sleep(ms: usize) -> isize {
    if ms > 60_000 {
        return EINVAL;
    }
    // Trap entry disabled IRQs.  Re-enable them so this CPU can take the
    // timer interrupt while another task runs, and so the wakeup path sees a
    // normal trap-exit state.
    crate::cpu::enable_irqs();
    crate::timer::sleep_ms(ms as u64);
    crate::cpu::disable_irqs();
    0
}

fn mmap_errno(error: MmapError) -> isize {
    match error {
        MmapError::NoSpace => ENOMEM,
        MmapError::Invalid | MmapError::AddressInUse | MmapError::NotMapped => EINVAL,
    }
}

fn sys_mmap(len: usize, prot: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    // mmap needs IRQs enabled so a failed partial mapping can be rolled back
    // with a per-mm shootdown.  Trap entry cleared SIE.
    crate::cpu::enable_irqs();
    let result = unsafe { (*as_).mmap(len, prot) };
    crate::cpu::disable_irqs();
    match result {
        Ok(va) => {
            LAST_MMAP_VA.store(va, Ordering::Release);
            va as isize
        }
        Err(e) => mmap_errno(e),
    }
}

fn sys_mmap_fb(len: usize, prot: usize, offset: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    crate::cpu::enable_irqs();
    let result = unsafe { (*as_).mmap_fb(len, prot, offset) };
    crate::cpu::disable_irqs();
    match result {
        Ok(va) => va as isize,
        Err(e) => mmap_errno(e),
    }
}

fn sys_mmap_shared(len: usize, prot: usize, fd: usize, offset: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    crate::cpu::enable_irqs();
    let result = unsafe { (*as_).mmap_shared(len, prot, fd, offset) };
    crate::cpu::disable_irqs();
    match result {
        Ok(va) => va as isize,
        Err(e) => mmap_errno(e),
    }
}

fn sys_mmap_file(len: usize, prot: usize, fd: usize, offset: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    crate::cpu::enable_irqs();
    let result = unsafe { (*as_).mmap_file(len, prot, fd, offset) };
    crate::cpu::disable_irqs();
    match result {
        Ok(va) => va as isize,
        Err(e) => mmap_errno(e),
    }
}

fn sys_mmap_fixed(addr: usize, len: usize, prot: usize, fd: usize, offset: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let end = match addr.checked_add(len) {
        Some(end) => end,
        None => return EINVAL,
    };
    crate::cpu::enable_irqs();
    // The mallocng guard page is a fixed PROT_NONE page over an untracked
    // brk page; it lives above the ordinary mmap window.
    if addr >= mm::USER_HEAP_BASE {
        crate::cpu::disable_irqs();
        return if prot == 0 && fd == usize::MAX && offset == 0 {
            sys_mmap_fixed_none(addr, len)
        } else {
            EINVAL
        };
    }
    // The loader's MAP_FIXED mappings land inside the mmap window and are
    // replacing an earlier reservation/file mapping.  Remove the old range
    // first; a gap is fine too.
    if addr >= mm::USER_MMAP_BASE && end <= mm::USER_MMAP_LIMIT {
        match unsafe { (*as_).munmap(addr, len) } {
            Ok(()) | Err(MmapError::NotMapped) => {}
            Err(error) => {
                crate::cpu::disable_irqs();
                return mmap_errno(error);
            }
        }
    } else {
        crate::cpu::disable_irqs();
        return EINVAL;
    }
    let file = if fd == usize::MAX { None } else { Some(fd) };
    let result = unsafe { (*as_).mmap_at(addr, len, prot, file, offset) };
    crate::cpu::disable_irqs();
    match result {
        Ok(va) => va as isize,
        Err(e) => mmap_errno(e),
    }
}

fn sys_mmap_fixed_none(addr: usize, len: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    crate::cpu::enable_irqs();
    let result = unsafe { (*as_).mmap_fixed_none(addr, len) };
    crate::cpu::disable_irqs();
    match result {
        Ok(va) => va as isize,
        Err(e) => mmap_errno(e),
    }
}

fn sys_brk(addr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    crate::cpu::enable_irqs();
    let result = unsafe { (*as_).set_brk(addr) };
    crate::cpu::disable_irqs();
    result as isize
}

fn sys_munmap(addr: usize, len: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    // Trap entry clears SIE.  munmap frees pages and therefore needs the
    // per-mm shootdown, which requires IRQs enabled.  The task may be
    // preempted inside this section like any other syscall.
    crate::cpu::enable_irqs();
    let result = unsafe { (*as_).munmap(addr, len) };
    crate::cpu::disable_irqs();
    match result {
        Ok(()) => 0,
        Err(e) => mmap_errno(e),
    }
}

fn sys_mprotect(addr: usize, len: usize, prot: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    crate::cpu::enable_irqs();
    let result = unsafe { (*as_).mprotect(addr, len, prot) };
    crate::cpu::disable_irqs();
    match result {
        Ok(()) => 0,
        Err(e) => mmap_errno(e),
    }
}

const O_CLOEXEC: usize = canq_common::syscall::O_CLOEXEC as usize;
const O_LARGEFILE: usize = canq_common::syscall::O_LARGEFILE as usize;
const O_NONBLOCK: usize = canq_common::syscall::O_NONBLOCK as usize;
const O_NOCTTY: usize = canq_common::syscall::O_NOCTTY as usize;
const O_CREAT: usize = canq_common::syscall::O_CREAT as usize;
const O_EXCL: usize = canq_common::syscall::O_EXCL as usize;
const O_TRUNC: usize = canq_common::syscall::O_TRUNC as usize;
const O_APPEND: usize = canq_common::syscall::O_APPEND as usize;
const O_DIRECTORY: usize = canq_common::syscall::O_DIRECTORY as usize;
const O_NOFOLLOW: usize = canq_common::syscall::O_NOFOLLOW as usize;
const O_PATH: usize = canq_common::syscall::O_PATH as usize;

const AT_FDCWD: usize = canq_common::syscall::AT_FDCWD as usize;

fn normalize_path(base: &[u8], path: &[u8], out: &mut [u8; 128]) -> Result<usize, isize> {
    crate::vfs::normalize(base, path, out)
}

fn resolve_path(
    as_: *mut AddressSpace,
    dirfd: usize,
    path: &[u8],
    out: &mut [u8; 128],
) -> Result<usize, isize> {
    if path.first() == Some(&b'/') {
        return normalize_path(b"", path, out);
    }
    let (base, base_len) = if dirfd == AT_FDCWD {
        let cwd = unsafe { (*as_).cwd() };
        let mut base = [0u8; 64];
        base[..cwd.len()].copy_from_slice(cwd);
        (base, cwd.len())
    } else {
        match unsafe { (*as_).dir_path(dirfd) } {
            Some(path) => path,
            None => return Err(ENOTDIR),
        }
    };
    normalize_path(&base[..base_len], path, out)
}

fn copy_resolved_path(
    as_: *mut AddressSpace,
    dirfd: usize,
    ptr: usize,
    out: &mut [u8; 128],
) -> Result<usize, isize> {
    let mut raw = [0u8; 128];
    let len = copy_path(ptr, &mut raw)?;
    resolve_path(as_, dirfd, &raw[..len], out)
}

fn sys_pipe2(ptr: usize, flags: usize) -> isize {
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let (read_fd, write_fd) = match unsafe { (*as_).create_pipe() } {
        Ok(fds) => fds,
        Err(error) => return error,
    };
    if flags & O_NONBLOCK != 0 {
        let _ = unsafe { (*as_).set_nonblock(read_fd, true) };
        let _ = unsafe { (*as_).set_nonblock(write_fd, true) };
    }
    if flags & O_CLOEXEC != 0 {
        let _ = unsafe { (*as_).set_fd_cloexec(read_fd, true) };
        let _ = unsafe { (*as_).set_fd_cloexec(write_fd, true) };
    }
    let mut raw = [0u8; 8];
    raw[0..4].copy_from_slice(&(read_fd as i32).to_ne_bytes());
    raw[4..8].copy_from_slice(&(write_fd as i32).to_ne_bytes());
    match copy_to_user(ptr, &raw) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_eventfd2(init: usize, flags: usize) -> isize {
    const EFD_SEMAPHORE: usize = 1;
    const EFD_NONBLOCK: usize = 0x800;
    const EFD_CLOEXEC: usize = 0x8_0000;
    if flags & !(EFD_SEMAPHORE | EFD_NONBLOCK | EFD_CLOEXEC) != 0 {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    match unsafe { (*as_).create_eventfd(init as u32, flags as u32) } {
        Ok(fd) => {
            if flags & EFD_NONBLOCK != 0 {
                let _ = unsafe { (*as_).set_nonblock(fd, true) };
            }
            if flags & EFD_CLOEXEC != 0 {
                let _ = unsafe { (*as_).set_fd_cloexec(fd, true) };
            }
            fd as isize
        }
        Err(error) => error,
    }
}

fn read_timespec(ptr: usize) -> Result<u64, isize> {
    let mut raw = [0u8; 16];
    copy_from_user(ptr, &mut raw)?;
    let sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let nsec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    Ok((sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64))
}

fn write_timespec(ptr: usize, ns: u64) -> Result<(), isize> {
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_ne_bytes());
    out[8..16].copy_from_slice(&((ns % 1_000_000_000) as i64).to_ne_bytes());
    copy_to_user(ptr, &out)
}

fn sys_timerfd_create(clockid: usize, flags: usize) -> isize {
    const TFD_NONBLOCK: usize = 0x800;
    const TFD_CLOEXEC: usize = 0x8_0000;
    if flags & !(TFD_NONBLOCK | TFD_CLOEXEC) != 0 {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    match unsafe { (*as_).create_timerfd(clockid as u32, flags as u32) } {
        Ok(fd) => {
            if flags & TFD_NONBLOCK != 0 {
                let _ = unsafe { (*as_).set_nonblock(fd, true) };
            }
            if flags & TFD_CLOEXEC != 0 {
                let _ = unsafe { (*as_).set_fd_cloexec(fd, true) };
            }
            fd as isize
        }
        Err(error) => error,
    }
}

fn sys_timerfd_settime(fd: usize, flags: usize, new_ptr: usize, old_ptr: usize) -> isize {
    if flags & !(crate::timerfd::TFD_TIMER_ABSTIME as usize
        | crate::timerfd::TFD_TIMER_CANCEL_ON_SET as usize)
        != 0
    {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).timer_fd(fd) }) else {
        return EBADF;
    };
    let mut raw = [0u8; 32];
    if let Err(error) = copy_from_user(new_ptr, &mut raw) {
        return error;
    }
    let isec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let insec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
    let vsec = i64::from_ne_bytes(raw[16..24].try_into().unwrap());
    let vnsec = i64::from_ne_bytes(raw[24..32].try_into().unwrap());
    if isec < 0 || insec < 0 || insec >= 1_000_000_000 || vsec < 0 || vnsec < 0 || vnsec >= 1_000_000_000 {
        return EINVAL;
    }
    let interval = (isec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(insec as u64);
    let value = (vsec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(vnsec as u64);
    let old = match crate::timerfd::settime(index, flags as u32, interval, value) {
        Ok(old) => old,
        Err(error) => return error,
    };
    if old_ptr != 0 {
        if let Err(error) = write_timespec(old_ptr, old.0) {
            return error;
        }
        if let Err(error) = write_timespec(old_ptr + 16, old.1) {
            return error;
        }
    }
    0
}

fn sys_timerfd_gettime(fd: usize, ptr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).timer_fd(fd) }) else {
        return EBADF;
    };
    let (interval, remaining) = match crate::timerfd::gettime(index) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = write_timespec(ptr, interval) {
        return error;
    }
    if let Err(error) = write_timespec(ptr + 16, remaining) {
        return error;
    }
    0
}

fn sys_signalfd4(fd: usize, mask_ptr: usize, sizemask: usize, flags: usize) -> isize {
    const SFD_NONBLOCK: usize = 0x800;
    const SFD_CLOEXEC: usize = 0x8_0000;
    if sizemask != 8 || flags & !(SFD_NONBLOCK | SFD_CLOEXEC) != 0 {
        return EINVAL;
    }
    let mut raw = [0u8; 8];
    if let Err(error) = copy_from_user(mask_ptr, &mut raw) {
        return error;
    }
    let mask = u64::from_ne_bytes(raw) as u32;
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    if fd == usize::MAX {
        return match unsafe { (*as_).create_signalfd(mask, flags as u32) } {
            Ok(fd) => {
                if flags & SFD_NONBLOCK != 0 {
                    let _ = unsafe { (*as_).set_nonblock(fd, true) };
                }
                if flags & SFD_CLOEXEC != 0 {
                    let _ = unsafe { (*as_).set_fd_cloexec(fd, true) };
                }
                fd as isize
            }
            Err(error) => error,
        };
    }
    match unsafe { (*as_).update_signalfd(fd, mask) } {
        Ok(()) => fd as isize,
        Err(error) => error,
    }
}

fn sys_epoll_create1(flags: usize) -> isize {
    const EPOLL_CLOEXEC: usize = 0x8_0000;
    if flags & !EPOLL_CLOEXEC != 0 {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    match unsafe { (*as_).create_epoll(flags as u32) } {
        Ok(fd) => {
            if flags & EPOLL_CLOEXEC != 0 {
                let _ = unsafe { (*as_).set_fd_cloexec(fd, true) };
            }
            fd as isize
        }
        Err(error) => error,
    }
}

fn sys_epoll_ctl(epfd: usize, op: usize, fd: usize, event_ptr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).epoll_fd(epfd) }) else {
        return EBADF;
    };
    if unsafe { (*as_).stat_fd(fd) }.is_err() {
        return EBADF;
    }
    if fd == epfd || unsafe { (*as_).epoll_fd(fd) }.is_some() {
        return EINVAL;
    }
    let mut events = 0u32;
    let mut data = 0u64;
    if op != crate::epoll::EPOLL_CTL_DEL as usize {
        // Native RISC-V epoll_event is 16 bytes: events at 0, data at 8.
        let mut raw = [0u8; 16];
        if let Err(error) = copy_from_user(event_ptr, &mut raw) {
            return error;
        }
        events = u32::from_ne_bytes(raw[0..4].try_into().unwrap());
        data = u64::from_ne_bytes(raw[8..16].try_into().unwrap());
    }
    crate::epoll::ctl(index, op as u32, fd, events, data)
}

fn sys_epoll_pwait(
    epfd: usize,
    events_ptr: usize,
    maxevents: usize,
    timeout_arg: usize,
    timespec_timeout: bool,
) -> isize {
    if maxevents == 0 || maxevents > 1024 {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).epoll_fd(epfd) }) else {
        return EBADF;
    };
    let infinite = if timespec_timeout {
        timeout_arg == 0
    } else {
        timeout_arg == usize::MAX
    };
    let timeout_ns = if infinite {
        u64::MAX
    } else if timespec_timeout {
        match read_timespec(timeout_arg) {
            Ok(ns) => ns,
            Err(error) => return error,
        }
    } else {
        (timeout_arg as u64).saturating_mul(1_000_000)
    };
    let start = crate::trap::rdtime().saturating_mul(100);
    let mut out = [0u8; 16 * 1024];
    loop {
        match crate::epoll::scan(as_, index, &mut out, maxevents) {
            Ok(0) => {}
            Ok(n) => {
                if let Err(error) = copy_to_user(events_ptr, &out[..n * 16]) {
                    return error;
                }
                return n as isize;
            }
            Err(error) => return error,
        }
        if !infinite && crate::trap::rdtime().saturating_mul(100).saturating_sub(start) >= timeout_ns {
            return 0;
        }
        if crate::signal::pending_unblocked(current_task()) {
            return EINTR;
        }
        crate::cpu::enable_irqs();
        sched::yield_now();
        crate::cpu::disable_irqs();
    }
}

fn read_sockaddr(ptr: usize, len: usize) -> Result<([u8; 108], usize), isize> {
    if len < 2 || len > 110 {
        return Err(EINVAL);
    }
    let mut raw = [0u8; 110];
    copy_from_user(ptr, &mut raw[..len])?;
    if u16::from_ne_bytes(raw[0..2].try_into().unwrap()) != crate::unix_socket::AF_UNIX {
        return Err(EAFNOSUPPORT);
    }
    let mut path = [0u8; 108];
    let mut n = len - 2;
    if n > 108 {
        n = 108;
    }
    path[..n].copy_from_slice(&raw[2..2 + n]);
    if path[0] != 0 {
        // File-system names are NUL-terminated; abstract names keep their
        // leading NUL and all following bytes.
        if let Some(pos) = path[..n].iter().position(|&byte| byte == 0) {
            n = pos;
        }
    }
    Ok((path, n))
}

fn write_sockaddr(ptr: usize, len_ptr: usize, path: &[u8]) -> Result<(), isize> {
    let max = if len_ptr == 0 {
        110
    } else {
        let mut raw = [0u8; 4];
        copy_from_user(len_ptr, &mut raw)?;
        u32::from_ne_bytes(raw) as usize
    };
    if max < 2 {
        return Err(EINVAL);
    }
    let n = core::cmp::min(path.len(), max - 2);
    let mut raw = [0u8; 110];
    raw[0..2].copy_from_slice(&crate::unix_socket::AF_UNIX.to_ne_bytes());
    raw[2..2 + n].copy_from_slice(&path[..n]);
    copy_to_user(ptr, &raw[..2 + n])?;
    if len_ptr != 0 {
        copy_to_user(len_ptr, &((2 + n) as u32).to_ne_bytes())?;
    }
    Ok(())
}

fn sys_memfd_create(name: usize, flags: usize) -> isize {
    const MFD_CLOEXEC: usize = 1;
    const MFD_ALLOW_SEALING: usize = 2;
    if flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING) != 0 {
        return EINVAL;
    }
    let mut raw = [0u8; 64];
    let mut n = 0;
    loop {
        if n == raw.len() {
            return ENAMETOOLONG;
        }
        if let Err(error) = copy_from_user(name + n, &mut raw[n..n + 1]) {
            return error;
        }
        if raw[n] == 0 {
            break;
        }
        n += 1;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    match unsafe { (*as_).create_memfd() } {
        Ok(fd) => {
            if flags & MFD_CLOEXEC != 0 {
                let _ = unsafe { (*as_).set_fd_cloexec(fd, true) };
            }
            fd as isize
        }
        Err(error) => error,
    }
}

fn sys_socket(domain: usize, kind: usize, _protocol: usize) -> isize {
    if domain != crate::unix_socket::AF_UNIX as usize {
        return EAFNOSUPPORT;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let index = match crate::unix_socket::create(kind as u32, kind as u32) {
        Ok(index) => index,
        Err(error) => return error,
    };
    match unsafe { (*as_).install_socket(index) } {
        Ok(fd) => {
            if kind & 0x800 != 0 {
                let _ = unsafe { (*as_).set_nonblock(fd, true) };
            }
            if kind & 0x8_0000 != 0 {
                let _ = unsafe { (*as_).set_fd_cloexec(fd, true) };
            }
            fd as isize
        }
        Err(error) => error,
    }
}

fn sys_socketpair(domain: usize, kind: usize, _protocol: usize, sv: usize) -> isize {
    if domain != crate::unix_socket::AF_UNIX as usize {
        return EAFNOSUPPORT;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let (a, b) = match crate::unix_socket::create_pair(kind as u32, kind as u32) {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    let fa = match unsafe { (*as_).install_socket(a) } {
        Ok(fd) => fd,
        Err(error) => {
            crate::unix_socket::release(b);
            return error;
        }
    };
    let fb = match unsafe { (*as_).install_socket(b) } {
        Ok(fd) => fd,
        Err(error) => {
            let _ = unsafe { (*as_).close_fd(fa) };
            return error;
        }
    };
    if kind & 0x8_0000 != 0 {
        let _ = unsafe { (*as_).set_fd_cloexec(fa, true) };
        let _ = unsafe { (*as_).set_fd_cloexec(fb, true) };
    }
    let mut raw = [0u8; 8];
    raw[0..4].copy_from_slice(&(fa as i32).to_ne_bytes());
    raw[4..8].copy_from_slice(&(fb as i32).to_ne_bytes());
    if let Err(error) = copy_to_user(sv, &raw) {
        let _ = unsafe { (*as_).close_fd(fa) };
        let _ = unsafe { (*as_).close_fd(fb) };
        return error;
    }
    0
}

fn sys_bind(fd: usize, addr: usize, len: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    let (path, path_len) = match read_sockaddr(addr, len) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if path_len != 0 && path[0] == b'/' && crate::vfs::exists(&path[..path_len]) {
        return EEXIST;
    }
    match crate::unix_socket::bind(index, &path[..path_len]) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_listen(fd: usize, backlog: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    match crate::unix_socket::listen(index, backlog) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_accept4(fd: usize, addr: usize, len_ptr: usize, flags: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    loop {
        match crate::unix_socket::accept(index) {
            Ok(server) => {
                let new_fd = match unsafe { (*as_).install_socket(server) } {
                    Ok(new_fd) => new_fd,
                    Err(error) => return error,
                };
                if flags & crate::unix_socket::SOCK_NONBLOCK as usize != 0 {
                    crate::unix_socket::set_nonblock(server, true);
                }
                if flags & 0x8_0000 != 0 {
                    let _ = unsafe { (*as_).set_fd_cloexec(new_fd, true) };
                }
                if addr != 0 {
                    if let Some((path, path_len)) = crate::unix_socket::peer_path(server) {
                        if let Err(error) = write_sockaddr(addr, len_ptr, &path[..path_len]) {
                            return error;
                        }
                    }
                }
                return new_fd as isize;
            }
            Err(error) if error == EAGAIN => {
                if unsafe { (*as_).is_nonblock(fd) } {
                    return EAGAIN;
                }
                if crate::signal::pending_unblocked(current_task()) {
                    return EINTR;
                }
                crate::cpu::enable_irqs();
                sched::yield_now();
                crate::cpu::disable_irqs();
            }
            Err(error) => return error,
        }
    }
}

fn sys_connect(fd: usize, addr: usize, len: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    let (path, path_len) = match read_sockaddr(addr, len) {
        Ok(value) => value,
        Err(error) => return error,
    };
    match crate::unix_socket::connect(index, &path[..path_len]) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_getsockname(fd: usize, addr: usize, len_ptr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    let Some((path, path_len)) = crate::unix_socket::path(index) else {
        return EBADF;
    };
    match write_sockaddr(addr, len_ptr, &path[..path_len]) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_getpeername(fd: usize, addr: usize, len_ptr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    let Some((path, path_len)) = crate::unix_socket::peer_path(index) else {
        return EBADF;
    };
    match write_sockaddr(addr, len_ptr, &path[..path_len]) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_sendto(
    fd: usize,
    buf: usize,
    len: usize,
    _flags: usize,
    addr: usize,
    addrlen: usize,
) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    let datagram = crate::unix_socket::is_datagram(index);
    let len = if !datagram && len > MAX_USER_WRITE {
        MAX_USER_WRITE
    } else {
        len
    };
    if len > MAX_USER_WRITE {
        return EMSGSIZE;
    }
    let mut data = [0u8; MAX_USER_WRITE];
    if let Err(error) = copy_from_user(buf, &mut data[..len]) {
        return error;
    }
    let (path_buf, path_len) = if addr != 0 {
        match read_sockaddr(addr, addrlen) {
            Ok((path, path_len)) => (path, path_len),
            Err(error) => return error,
        }
    } else {
        ([0u8; 108], 0)
    };
    let path = if addr != 0 {
        Some(&path_buf[..path_len])
    } else {
        None
    };
    loop {
        match crate::unix_socket::sendto(index, &data[..len], path, &[], 0) {
            Ok(n) => return n as isize,
            Err(error) if error == EAGAIN => {
                if unsafe { (*as_).is_nonblock(fd) } {
                    return EAGAIN;
                }
                if crate::signal::pending_unblocked(current_task()) {
                    return EINTR;
                }
                crate::cpu::enable_irqs();
                sched::yield_now();
                crate::cpu::disable_irqs();
            }
            Err(error) => return error,
        }
    }
}

fn sys_recvfrom(
    fd: usize,
    buf: usize,
    len: usize,
    _flags: usize,
    addr: usize,
    addrlen: usize,
) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    let datagram = crate::unix_socket::is_datagram(index);
    let len = if !datagram && len > MAX_USER_READ {
        MAX_USER_READ
    } else {
        len
    };
    if len > MAX_USER_READ {
        return EMSGSIZE;
    }
    let mut data = [0u8; MAX_USER_READ];
    let mut fds = [0usize; 4];
    loop {
        match crate::unix_socket::recv(index, &mut data[..len], &mut fds) {
            Ok((n, fd_count, from_len, from, _)) => {
                let mut i = 0;
                while i < fd_count {
                    crate::mm::scm_release(fds[i]);
                    i += 1;
                }
                if addr != 0 && from_len != 0 {
                    if let Err(error) = write_sockaddr(addr, addrlen, &from[..from_len]) {
                        return error;
                    }
                }
                if let Err(error) = copy_to_user(buf, &data[..n]) {
                    return error;
                }
                return n as isize;
            }
            Err(error) if error == EAGAIN => {
                if unsafe { (*as_).is_nonblock(fd) } {
                    return EAGAIN;
                }
                if crate::signal::pending_unblocked(current_task()) {
                    return EINTR;
                }
                crate::cpu::enable_irqs();
                sched::yield_now();
                crate::cpu::disable_irqs();
            }
            Err(error) => return error,
        }
    }
}

fn sys_setsockopt(fd: usize, _level: usize, _opt: usize, _value: usize, _len: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    if unsafe { (*as_).socket_fd(fd) }.is_some() {
        0
    } else {
        EBADF
    }
}

fn sys_getsockopt(fd: usize, level: usize, opt: usize, value: usize, len_ptr: usize) -> isize {
    const SOL_SOCKET: usize = 1;
    const SO_TYPE: usize = 3;
    const SO_ERROR: usize = 4;
    const SO_SNDBUF: usize = 7;
    const SO_RCVBUF: usize = 8;
    const SO_PEERCRED: usize = 17;
    const SO_ACCEPTCONN: usize = 30;
    const SO_PEERPIDFD: usize = 77;
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    if level != SOL_SOCKET {
        return EOPNOTSUPP;
    }
    if opt == SO_PEERPIDFD {
        let (pid, _, _) = crate::unix_socket::peer_cred(index);
        let pid = if pid == 0 {
            unsafe { (*current_task()).tgid.load(Ordering::Acquire) }
        } else {
            pid
        };
        let new_fd = match unsafe { (*as_).install_pidfd(pid) } {
            Ok(fd) => fd,
            Err(error) => return error,
        };
        if value == 0 {
            let _ = unsafe { (*as_).close_fd(new_fd) };
            return EFAULT;
        }
        if let Err(error) = copy_to_user(value, &(new_fd as i32).to_ne_bytes()) {
            let _ = unsafe { (*as_).close_fd(new_fd) };
            return error;
        }
        if len_ptr != 0 {
            if let Err(error) = copy_to_user(len_ptr, &4u32.to_ne_bytes()) {
                let _ = unsafe { (*as_).close_fd(new_fd) };
                return error;
            }
        }
        return 0;
    }
    let mut len = 0u32;
    if len_ptr != 0 {
        let mut raw = [0u8; 4];
        if let Err(error) = copy_from_user(len_ptr, &mut raw) {
            return error;
        }
        len = u32::from_ne_bytes(raw);
    }
    let mut out = [0u8; 16];
    let out_len = match opt {
        SO_TYPE => {
            out[0..4].copy_from_slice(&crate::unix_socket::kind(index).unwrap_or(0).to_ne_bytes());
            4
        }
        SO_ERROR => {
            out[0..4].copy_from_slice(&0i32.to_ne_bytes());
            4
        }
        SO_SNDBUF | SO_RCVBUF => {
            out[0..4].copy_from_slice(&(16 * 1024i32).to_ne_bytes());
            4
        }
        SO_PEERCRED => {
            let (pid, uid, gid) = crate::unix_socket::peer_cred(index);
            out[0..4].copy_from_slice(&pid.to_ne_bytes());
            out[4..8].copy_from_slice(&uid.to_ne_bytes());
            out[8..12].copy_from_slice(&gid.to_ne_bytes());
            12
        }
        SO_ACCEPTCONN => {
            out[0..4].copy_from_slice(&0i32.to_ne_bytes());
            4
        }
        _ => return EOPNOTSUPP,
    };
    if len != 0 && len as usize >= out_len && value != 0 {
        if let Err(error) = copy_to_user(value, &out[..out_len]) {
            return error;
        }
    }
    if len_ptr != 0 {
        if let Err(error) = copy_to_user(len_ptr, &(out_len as u32).to_ne_bytes()) {
            return error;
        }
    }
    0
}

fn sys_shutdown(fd: usize, how: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    match crate::unix_socket::shutdown(index, how) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn parse_send_control(ptr: usize, len: usize) -> Result<([usize; 4], usize), isize> {
    if ptr == 0 || len == 0 {
        return Ok(([0; 4], 0));
    }
    if len > 256 {
        return Err(EINVAL);
    }
    let mut raw = [0u8; 256];
    copy_from_user(ptr, &mut raw[..len])?;
    let mut fds = [0usize; 4];
    let mut count = 0usize;
    let mut off = 0usize;
    while off + 16 <= len {
        let cmsg_len = u64::from_ne_bytes(raw[off..off + 8].try_into().unwrap()) as usize;
        let level = i32::from_ne_bytes(raw[off + 8..off + 12].try_into().unwrap());
        let kind = i32::from_ne_bytes(raw[off + 12..off + 16].try_into().unwrap());
        if cmsg_len < 16 || off + cmsg_len > len {
            break;
        }
        if level == 1 && kind == 1 {
            let fd_bytes = cmsg_len - 16;
            if fd_bytes % 4 != 0 {
                return Err(EINVAL);
            }
            let n = fd_bytes / 4;
            if count + n > fds.len() {
                let mut i = 0;
                while i < count {
                    crate::mm::scm_release(fds[i]);
                    i += 1;
                }
                return Err(EINVAL);
            }
            let mut i = 0;
            while i < n {
                let fd = i32::from_ne_bytes(
                    raw[off + 16 + i * 4..off + 20 + i * 4].try_into().unwrap(),
                ) as usize;
                match crate::mm::scm_retain_fd(fd) {
                    Ok(token) => {
                        fds[count] = token;
                        count += 1;
                    }
                    Err(error) => {
                        let mut j = 0;
                        while j < count {
                            crate::mm::scm_release(fds[j]);
                            j += 1;
                        }
                        return Err(error);
                    }
                }
                i += 1;
            }
        }
        off += (cmsg_len + 7) & !7;
    }
    Ok((fds, count))
}

fn read_msghdr(ptr: usize) -> Result<[u8; 56], isize> {
    let mut raw = [0u8; 56];
    copy_from_user(ptr, &mut raw)?;
    Ok(raw)
}

/// Sum the lengths of a user iovec without touching the buffers.
///
/// Receive paths use this so they can cap a single read at the kernel's
/// staging buffer; a stream socket may legally return fewer bytes than the
/// vector could hold, and the caller will issue another receive.
fn iov_total(iov_ptr: usize, iov_len: usize) -> Result<usize, isize> {
    if iov_len > 64 || (iov_ptr == 0 && iov_len != 0) {
        return Err(EINVAL);
    }
    let mut total = 0usize;
    let mut i = 0;
    while i < iov_len {
        let mut raw = [0u8; 16];
        copy_from_user(iov_ptr + i * 16, &mut raw)?;
        let len = u64::from_ne_bytes(raw[8..16].try_into().unwrap()) as usize;
        total = total.checked_add(len).ok_or(EINVAL)?;
        i += 1;
    }
    Ok(total)
}

fn gather_iov(
    iov_ptr: usize,
    iov_len: usize,
    dst: &mut [u8],
    allow_short: bool,
) -> Result<usize, isize> {
    if iov_len > 64 || (iov_ptr == 0 && iov_len != 0) {
        return Err(EINVAL);
    }
    let mut total = 0usize;
    let mut i = 0;
    while i < iov_len {
        let mut raw = [0u8; 16];
        copy_from_user(iov_ptr + i * 16, &mut raw)?;
        let base = u64::from_ne_bytes(raw[0..8].try_into().unwrap()) as usize;
        let len = u64::from_ne_bytes(raw[8..16].try_into().unwrap()) as usize;
        // `total <= dst.len()` is an invariant here, so the subtraction
        // cannot underflow even when the user supplies a huge iovec length.
        if len > dst.len() - total {
            if !allow_short {
                return Err(EMSGSIZE);
            }
            let room = dst.len() - total;
            if room == 0 {
                break;
            }
            copy_from_user(base, &mut dst[total..total + room])?;
            total = dst.len();
            break;
        }
        copy_from_user(base, &mut dst[total..total + len])?;
        total += len;
        i += 1;
    }
    Ok(total)
}

fn scatter_iov(iov_ptr: usize, iov_len: usize, src: &[u8]) -> Result<(), isize> {
    let mut off = 0usize;
    let mut i = 0;
    while i < iov_len && off < src.len() {
        let mut raw = [0u8; 16];
        copy_from_user(iov_ptr + i * 16, &mut raw)?;
        let base = u64::from_ne_bytes(raw[0..8].try_into().unwrap()) as usize;
        let len = u64::from_ne_bytes(raw[8..16].try_into().unwrap()) as usize;
        let n = core::cmp::min(len, src.len() - off);
        copy_to_user(base, &src[off..off + n])?;
        off += n;
        i += 1;
    }
    Ok(())
}

fn sys_sendmsg(fd: usize, msg_ptr: usize, _flags: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    let datagram = crate::unix_socket::is_datagram(index);
    let hdr = match read_msghdr(msg_ptr) {
        Ok(hdr) => hdr,
        Err(error) => return error,
    };
    let name = u64::from_ne_bytes(hdr[0..8].try_into().unwrap()) as usize;
    let namelen = u32::from_ne_bytes(hdr[8..12].try_into().unwrap()) as usize;
    let iov = u64::from_ne_bytes(hdr[16..24].try_into().unwrap()) as usize;
    let iov_len = u64::from_ne_bytes(hdr[24..32].try_into().unwrap()) as usize;
    let control = u64::from_ne_bytes(hdr[32..40].try_into().unwrap()) as usize;
    let control_len = u64::from_ne_bytes(hdr[40..48].try_into().unwrap()) as usize;
    let mut data = [0u8; MAX_USER_WRITE];
    let n = match gather_iov(iov, iov_len, &mut data, !datagram) {
        Ok(n) => n,
        Err(error) => return error,
    };
    let (fds, fd_count) = match parse_send_control(control, control_len) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let (path_buf, path_len) = if name != 0 && namelen != 0 {
        match read_sockaddr(name, namelen) {
            Ok((path, path_len)) => (path, path_len),
            Err(error) => return error,
        }
    } else {
        ([0u8; 108], 0)
    };
    let path = if name != 0 && namelen != 0 {
        Some(&path_buf[..path_len])
    } else {
        None
    };
    loop {
        match crate::unix_socket::sendto(index, &data[..n], path, &fds, fd_count) {
            Ok(sent) => {
                // The socket now owns the in-flight references.
                return sent as isize;
            }
            Err(error) if error == EAGAIN => {
                if unsafe { (*as_).is_nonblock(fd) } {
                    let mut i = 0;
                    while i < fd_count {
                        crate::mm::scm_release(fds[i]);
                        i += 1;
                    }
                    return EAGAIN;
                }
                if crate::signal::pending_unblocked(current_task()) {
                    let mut i = 0;
                    while i < fd_count {
                        crate::mm::scm_release(fds[i]);
                        i += 1;
                    }
                    return EINTR;
                }
                crate::cpu::enable_irqs();
                sched::yield_now();
                crate::cpu::disable_irqs();
            }
            Err(error) => {
                let mut i = 0;
                while i < fd_count {
                    crate::mm::scm_release(fds[i]);
                    i += 1;
                }
                return error;
            }
        }
    }
}

fn sys_recvmsg(fd: usize, msg_ptr: usize, _flags: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let Some(index) = (unsafe { (*as_).socket_fd(fd) }) else {
        return EBADF;
    };
    let hdr = match read_msghdr(msg_ptr) {
        Ok(hdr) => hdr,
        Err(error) => return error,
    };
    let name = u64::from_ne_bytes(hdr[0..8].try_into().unwrap()) as usize;
    let namelen_ptr = msg_ptr + 8;
    let iov = u64::from_ne_bytes(hdr[16..24].try_into().unwrap()) as usize;
    let iov_len = u64::from_ne_bytes(hdr[24..32].try_into().unwrap()) as usize;
    let control = u64::from_ne_bytes(hdr[32..40].try_into().unwrap()) as usize;
    let control_len = u64::from_ne_bytes(hdr[40..48].try_into().unwrap()) as usize;
    let mut data = [0u8; MAX_USER_READ];
    let total = match iov_total(iov, iov_len) {
        Ok(n) => n,
        Err(error) => return error,
    };
    let capacity = core::cmp::min(total, data.len());
    let mut tokens = [0usize; 4];
    loop {
        match crate::unix_socket::recv(index, &mut data[..capacity], &mut tokens) {
            Ok((n, token_count, from_len, from, _)) => {
                let mut installed = [0usize; 4];
                let mut installed_count = 0usize;
                let mut i = 0;
                while i < token_count {
                    match crate::mm::scm_install(tokens[i]) {
                        Ok(new_fd) => {
                            installed[installed_count] = new_fd;
                            installed_count += 1;
                        }
                        Err(_) => crate::mm::scm_release(tokens[i]),
                    }
                    i += 1;
                }
                let mut flags = 0u32;
                let mut control_out = [0u8; 16 + 4 * 4];
                let mut control_out_len = 0usize;
                if installed_count != 0 {
                    if control != 0 && control_len >= 16 + installed_count * 4 {
                        control_out[0..8].copy_from_slice(
                            &((16 + installed_count * 4) as u64).to_ne_bytes(),
                        );
                        control_out[8..12].copy_from_slice(&1i32.to_ne_bytes());
                        control_out[12..16].copy_from_slice(&1i32.to_ne_bytes());
                        let mut j = 0;
                        while j < installed_count {
                            control_out[16 + j * 4..20 + j * 4]
                                .copy_from_slice(&(installed[j] as i32).to_ne_bytes());
                            j += 1;
                        }
                        control_out_len = 16 + installed_count * 4;
                    } else {
                        flags |= 0x8; // MSG_CTRUNC
                        let mut j = 0;
                        while j < installed_count {
                            let _ = unsafe { (*as_).close_fd(installed[j]) };
                            j += 1;
                        }
                    }
                }
                if control_out_len != 0 {
                    if let Err(error) = copy_to_user(control, &control_out[..control_out_len]) {
                        return error;
                    }
                }
                if let Err(error) = scatter_iov(iov, iov_len, &data[..n]) {
                    return error;
                }
                if name != 0 {
                    if from_len != 0 {
                        if let Err(error) = write_sockaddr(name, namelen_ptr, &from[..from_len]) {
                            return error;
                        }
                    } else if let Err(error) = write_sockaddr(name, namelen_ptr, b"") {
                        return error;
                    }
                }
                if let Err(error) = copy_to_user(msg_ptr + 40, &((control_out_len) as u64).to_ne_bytes()) {
                    return error;
                }
                if let Err(error) = copy_to_user(msg_ptr + 48, &flags.to_ne_bytes()) {
                    return error;
                }
                return n as isize;
            }
            Err(error) if error == EAGAIN => {
                if unsafe { (*as_).is_nonblock(fd) } {
                    return EAGAIN;
                }
                if crate::signal::pending_unblocked(current_task()) {
                    return EINTR;
                }
                crate::cpu::enable_irqs();
                sched::yield_now();
                crate::cpu::disable_irqs();
            }
            Err(error) => return error,
        }
    }
}

fn sys_chdir(ptr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut path = [0u8; 128];
    let len = match copy_resolved_path(as_, AT_FDCWD, ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    if crate::vfs::is_dir(&path[..len]) {
        unsafe { (*as_).set_cwd(&path[..len]) };
        0
    } else {
        ENOENT
    }
}

fn sys_fchdir(fd: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    match unsafe { (*as_).dir_path(fd) } {
        Some((path, len)) => {
            unsafe { (*as_).set_cwd(&path[..len]) };
            0
        }
        None => ENOTDIR,
    }
}

fn sys_openat(dirfd: usize, path_ptr: usize, flags: usize, _mode: usize) -> isize {
    const ALLOWED: usize = O_CLOEXEC
        | O_LARGEFILE
        | O_NONBLOCK
        | O_NOCTTY
        | O_CREAT
        | O_EXCL
        | O_TRUNC
        | O_APPEND
        | O_DIRECTORY
        | O_NOFOLLOW
        | O_PATH
        | 0x3;
    if flags & !ALLOWED != 0
        || canq_common::syscall::access_mode(flags as u32).is_none()
    {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut path = [0u8; 128];
    let len = match copy_resolved_path(as_, dirfd, path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let result = unsafe { (*as_).open_path(&path[..len], flags as u32) };
    match result {
        Ok(fd) => {
            if flags & O_CLOEXEC != 0 {
                let _ = unsafe { (*as_).set_fd_cloexec(fd, true) };
            }
            fd as isize
        }
        Err(error) => error,
    }
}

fn sys_read(fd: usize, ptr: usize, len: usize) -> isize {
    if len > MAX_USER_IO {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    if unsafe { (*as_).is_console_in(fd) } {
        let chunk = core::cmp::min(MAX_USER_READ, len);
        if chunk == 0 {
            return 0;
        }
        let task = current_task();
        let fg = crate::tty::fg_pgrp();
        let pgid = crate::proc::pgid(unsafe { (*task).tgid.load(Ordering::Acquire) });
        if fg != 0 && pgid != fg && !crate::signal::ignored_or_blocked(task, crate::signal::SIGTTIN)
        {
            crate::signal::send_current(crate::signal::SIGTTIN);
            return EINTR;
        }
        let mut buf = [0u8; MAX_USER_READ];
        crate::cpu::enable_irqs();
        let result = crate::console::read_line(&mut buf[..chunk]);
        crate::cpu::disable_irqs();
        let n = match result {
            Ok(n) => n,
            Err(error) => return error,
        };
        if n == 0 {
            return 0;
        }
        return match copy_to_user(ptr, &buf[..n]) {
            Ok(()) => n as isize,
            Err(error) => error,
        };
    }
    let mut buf = [0u8; MAX_USER_READ];
    let mut done = 0;
    while done < len {
        let chunk = core::cmp::min(MAX_USER_READ, len - done);
        let n = match unsafe { (*as_).read_fd(fd, &mut buf[..chunk]) } {
            Ok(n) => n,
            Err(error) if error == EAGAIN => {
                if unsafe { (*as_).is_nonblock(fd) } {
                    return EAGAIN;
                }
                if crate::signal::pending_unblocked(current_task()) {
                    return EINTR;
                }
                crate::cpu::enable_irqs();
                sched::yield_now();
                crate::cpu::disable_irqs();
                continue;
            }
            Err(error) => return error,
        };
        if n == 0 {
            break;
        }
        let dst = match ptr.checked_add(done) {
            Some(dst) => dst,
            None => return EFAULT,
        };
        if let Err(error) = copy_to_user(dst, &buf[..n]) {
            return error;
        }
        done += n;
        if unsafe { (*as_).is_short_read(fd) } {
            break;
        }
    }
    done as isize
}

fn sys_pread64(fd: usize, ptr: usize, len: usize, offset: usize) -> isize {
    if len > MAX_USER_IO {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut buf = [0u8; MAX_USER_READ];
    let mut done = 0;
    while done < len {
        let chunk = core::cmp::min(MAX_USER_READ, len - done);
        let pos = match offset.checked_add(done) {
            Some(pos) => pos,
            None => return EFAULT,
        };
        let n = match unsafe { (*as_).pread_fd(fd, pos, &mut buf[..chunk]) } {
            Ok(n) => n,
            Err(error) => return error,
        };
        if n == 0 {
            break;
        }
        let dst = match ptr.checked_add(done) {
            Some(dst) => dst,
            None => return EFAULT,
        };
        if let Err(error) = copy_to_user(dst, &buf[..n]) {
            return error;
        }
        done += n;
    }
    done as isize
}

/// Linux `struct stat` for riscv64 (128 bytes).

fn stat_bytes(mode: u32, size: u64, ino: u64, dev: u64) -> [u8; 128] {
    let mut out = [0u8; 128];
    out[0..8].copy_from_slice(&dev.to_ne_bytes());
    out[8..16].copy_from_slice(&ino.to_ne_bytes());
    out[16..20].copy_from_slice(&mode.to_ne_bytes());
    out[20..24].copy_from_slice(&1u32.to_ne_bytes());
    out[48..56].copy_from_slice(&size.to_ne_bytes());
    let blksize: u32 = 4096;
    out[56..60].copy_from_slice(&blksize.to_ne_bytes());
    let blocks = (size + 511) / 512;
    out[64..72].copy_from_slice(&blocks.to_ne_bytes());
    out
}

fn sys_ftruncate(fd: usize, len: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    match unsafe { (*as_).truncate_fd(fd, len) } {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_fstat(fd: usize, ptr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let stat = match unsafe { (*as_).stat_fd(fd) } {
        Ok(stat) => stat,
        Err(error) => return error,
    };
    match copy_to_user(
        ptr,
        &stat_bytes(stat.mode, stat.size as u64, stat.ino, stat.dev as u64),
    ) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_fstatat(dirfd: usize, path_ptr: usize, ptr: usize, flags: usize) -> isize {
    const AT_SYMLINK_NOFOLLOW: usize = canq_common::syscall::AT_SYMLINK_NOFOLLOW as usize;
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut path = [0u8; 128];
    let len = match copy_resolved_path(as_, dirfd, path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let stat = match crate::vfs::stat(&path[..len], follow) {
        Ok(stat) => stat,
        Err(error) => return error,
    };
    match copy_to_user(
        ptr,
        &stat_bytes(stat.mode, stat.size, stat.ino, stat.dev),
    ) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_getcwd(ptr: usize, size: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let cwd = unsafe { (*as_).cwd() };
    if size < cwd.len() + 1 {
        return ERANGE;
    }
    let mut out = [0u8; 64];
    out[..cwd.len()].copy_from_slice(cwd);
    match copy_to_user(ptr, &out[..cwd.len() + 1]) {
        Ok(()) => (cwd.len() + 1) as isize,
        Err(error) => error,
    }
}

fn sys_getdents64(fd: usize, ptr: usize, count: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut written = 0usize;
    loop {
        let entry = match unsafe { (*as_).read_dir_entry(fd) } {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => return error,
        };
        let reclen = dirent_reclen(entry.name_len);
        if written + reclen > count {
            let _ = unsafe { (*as_).rewind_dir_entry(fd) };
            if written == 0 {
                return EINVAL;
            }
            break;
        }
        let mut raw = [0u8; 128];
        let encoded = encode_dirent(
            &mut raw,
            &Dirent {
                ino: entry.ino,
                off: 0,
                file_type: dirent_type(entry.mode),
                name: &entry.name[..entry.name_len],
            },
        )
        .expect("dirent does not fit its scratch buffer");
        debug_assert_eq!(encoded, reclen);
        let dst = match ptr.checked_add(written) {
            Some(dst) => dst,
            None => return EFAULT,
        };
        if let Err(error) = copy_to_user(dst, &raw[..reclen]) {
            return error;
        }
        written += reclen;
    }
    written as isize
}

fn sys_readlinkat(dirfd: usize, path_ptr: usize, buf: usize, size: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut path = [0u8; 128];
    let len = match copy_resolved_path(as_, dirfd, path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    if size == 0 {
        return EINVAL;
    }
    let mut target = [0u8; 128];
    let n = match crate::vfs::readlink(&path[..len], &mut target) {
        Ok(n) => n,
        Err(error) => return error,
    };
    let n = core::cmp::min(size, n);
    match copy_to_user(buf, &target[..n]) {
        Ok(()) => n as isize,
        Err(error) => error,
    }
}

fn sys_faccessat(dirfd: usize, path_ptr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut path = [0u8; 128];
    let len = match copy_resolved_path(as_, dirfd, path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    if crate::vfs::exists(&path[..len]) {
        0
    } else {
        ENOENT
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

fn fb_ioctl(request: usize, arg: usize) -> isize {
    const FBIOGET_VSCREENINFO: usize = 0x4600;
    const FBIOPUT_VSCREENINFO: usize = 0x4601;
    const FBIOGET_FSCREENINFO: usize = 0x4602;
    const FBIOGETCMAP: usize = 0x4604;
    const FBIOPUTCMAP: usize = 0x4605;
    const FBIOBLANK: usize = 0x4611;

    if arg == 0 {
        return EFAULT;
    }
    let mut raw = [0u8; 160];
    match request {
        FBIOGET_VSCREENINFO => {
            let put32 = |raw: &mut [u8; 160], off: usize, value: u32| {
                raw[off..off + 4].copy_from_slice(&value.to_ne_bytes());
            };
            put32(&mut raw, 0, crate::ramfb::WIDTH as u32);
            put32(&mut raw, 4, crate::ramfb::HEIGHT as u32);
            put32(&mut raw, 8, crate::ramfb::WIDTH as u32);
            put32(&mut raw, 12, crate::ramfb::HEIGHT as u32);
            put32(&mut raw, 24, 32);
            put32(&mut raw, 32, 16);
            put32(&mut raw, 36, 8);
            put32(&mut raw, 44, 8);
            put32(&mut raw, 48, 8);
            put32(&mut raw, 56, 0);
            put32(&mut raw, 60, 8);
            match copy_to_user(arg, &raw) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        FBIOPUT_VSCREENINFO => 0,
        FBIOGET_FSCREENINFO => {
            raw = [0u8; 160];
            raw[..10].copy_from_slice(b"canq-ramfb");
            raw[16..24].copy_from_slice(&(crate::ramfb::phys_base() as u64).to_ne_bytes());
            raw[24..28].copy_from_slice(&(crate::ramfb::SIZE as u32).to_ne_bytes());
            raw[28..32].copy_from_slice(&0u32.to_ne_bytes()); // FB_TYPE_PACKED_PIXELS
            raw[36..40].copy_from_slice(&2u32.to_ne_bytes()); // FB_VISUAL_TRUECOLOR
            raw[52..56].copy_from_slice(&(crate::ramfb::STRIDE as u32).to_ne_bytes());
            match copy_to_user(arg, &raw[..80]) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        FBIOGETCMAP | FBIOPUTCMAP => 0,
        FBIOBLANK => 0,
        _ => ENOTTY,
    }
}

fn input_ioctl(index: usize, request: usize, arg: usize) -> isize {
    const EVIOCGVERSION: usize = 1;
    const EVIOCGID: usize = 2;
    let size = (request >> 16) & 0x3fff;
    let nr = request & 0xff;
    if arg == 0 && size != 0 {
        return EFAULT;
    }
    match nr {
        EVIOCGVERSION => match copy_to_user(arg, &0x0001_0001u32.to_ne_bytes()) {
            Ok(()) => 0,
            Err(error) => error,
        },
        EVIOCGID => {
            let mut id = [0u8; 8];
            id[0..2].copy_from_slice(&6u16.to_ne_bytes());
            id[2..4].copy_from_slice(&0x0627u16.to_ne_bytes());
            id[4..6].copy_from_slice(&1u16.to_ne_bytes());
            id[6..8].copy_from_slice(&1u16.to_ne_bytes());
            match copy_to_user(arg, &id) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        0x06 => {
            let name = crate::virtio_input::name(index);
            let n = core::cmp::min(size, name.len());
            match copy_to_user(arg, &name[..n]) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        0x07 | 0x08 => 0,
        0x09 => {
            let bitmap = [0u8; 256];
            let n = core::cmp::min(size, bitmap.len());
            match copy_to_user(arg, &bitmap[..n]) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        0x18 | 0x19 | 0x1a | 0x1b => {
            let bitmap = [0u8; 256];
            let n = core::cmp::min(size, bitmap.len());
            match copy_to_user(arg, &bitmap[..n]) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        0x20..=0x3f => {
            let ev = nr - 0x20;
            let mut bitmap = [0u8; 256];
            let n = core::cmp::min(size, bitmap.len());
            if ev == 0 {
                bitmap[0] = 1 << 0 | 1 << 1 | 1 << 4;
                bitmap[2] = 1 << 1;
                if crate::virtio_input::kind(index) == crate::virtio_input::Kind::Tablet {
                    bitmap[0] |= 1 << 3;
                }
            } else if ev == 3 {
                bitmap[0] = 1 << 0 | 1 << 1;
            } else if ev == 1 {
                let mut bit = 1usize;
                while bit <= 0x120 {
                    bitmap[bit / 8] |= 1 << (bit % 8);
                    bit += 1;
                }
            }
            match copy_to_user(arg, &bitmap[..n]) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        0x40..=0x7f => {
            let mut info = [0u8; 24];
            let axis = nr - 0x40;
            // QEMU's virtio-tablet reports ABS_X/ABS_Y in 0..32767.
            let max: i32 = if axis <= 1 { 32767 } else { 0 };
            info[8..12].copy_from_slice(&max.to_ne_bytes());
            let n = core::cmp::min(size, info.len());
            match copy_to_user(arg, &info[..n]) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        0x90 | 0xa0 => 0,
        _ => ENOTTY,
    }
}

fn pty_ioctl(index: usize, master: bool, request: usize, arg: usize) -> isize {
    const TCGETS: usize = 0x5401;
    const TCSETS: usize = 0x5402;
    const TCSETSW: usize = 0x5403;
    const TCSETSF: usize = 0x5404;
    const TCFLSH: usize = 0x540b;
    const TIOCSCTTY: usize = 0x540e;
    const TIOCGPGRP: usize = 0x540f;
    const TIOCSPGRP: usize = 0x5410;
    const TIOCGWINSZ: usize = 0x5413;
    const TIOCSWINSZ: usize = 0x5414;
    const TIOCNOTTY: usize = 0x5422;
    const TIOCGPTN: usize = 0x8004_5430;
    const TIOCSPTLCK: usize = 0x4004_5431;
    const TIOCPKT: usize = 0x5420;

    match request {
        TCGETS => {
            if arg == 0 {
                return EFAULT;
            }
            let raw = termios_bytes(&crate::pty::termios(index));
            match copy_to_user(arg, &raw) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        TCSETS | TCSETSW | TCSETSF => {
            if arg == 0 {
                return EFAULT;
            }
            let mut raw = [0u8; 36];
            if let Err(error) = copy_from_user(arg, &mut raw) {
                return error;
            }
            crate::pty::set_termios(index, termios_from_bytes(&raw));
            0
        }
        TIOCGPGRP => {
            if arg == 0 {
                return EFAULT;
            }
            let pgid = crate::pty::fg_pgrp(index) as u32;
            match copy_to_user(arg, &pgid.to_ne_bytes()) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        TIOCSPGRP => {
            if arg == 0 {
                return EFAULT;
            }
            let mut raw = [0u8; 4];
            if let Err(error) = copy_from_user(arg, &mut raw) {
                return error;
            }
            crate::pty::set_fg_pgrp(index, u32::from_ne_bytes(raw));
            0
        }
        TIOCGWINSZ => {
            if arg == 0 {
                return EFAULT;
            }
            let (rows, cols, xpix, ypix) = crate::pty::winsize(index);
            let mut raw = [0u8; 8];
            raw[0..2].copy_from_slice(&rows.to_ne_bytes());
            raw[2..4].copy_from_slice(&cols.to_ne_bytes());
            raw[4..6].copy_from_slice(&xpix.to_ne_bytes());
            raw[6..8].copy_from_slice(&ypix.to_ne_bytes());
            match copy_to_user(arg, &raw) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        TIOCSWINSZ => {
            if arg == 0 {
                return EFAULT;
            }
            let mut raw = [0u8; 8];
            if let Err(error) = copy_from_user(arg, &mut raw) {
                return error;
            }
            crate::pty::set_winsize(
                index,
                u16::from_ne_bytes(raw[0..2].try_into().unwrap()),
                u16::from_ne_bytes(raw[2..4].try_into().unwrap()),
                u16::from_ne_bytes(raw[4..6].try_into().unwrap()),
                u16::from_ne_bytes(raw[6..8].try_into().unwrap()),
            );
            0
        }
        TIOCGPTN => {
            if arg == 0 {
                return EFAULT;
            }
            match copy_to_user(arg, &(index as u32).to_ne_bytes()) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        TIOCSCTTY => {
            let task = current_task();
            if !task.is_null() {
                let tgid = unsafe { (*task).tgid.load(Ordering::Acquire) };
                crate::pty::set_fg_pgrp(index, crate::proc::pgid(tgid));
            }
            0
        }
        TIOCPKT if master => {
            if arg == 0 {
                return EFAULT;
            }
            let mut raw = [0u8; 4];
            if let Err(error) = copy_from_user(arg, &mut raw) {
                return error;
            }
            match crate::pty::set_packet(index, u32::from_ne_bytes(raw) != 0) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        TIOCSPTLCK | TIOCNOTTY | TCFLSH => 0,
        _ => ENOTTY,
    }
}

fn sys_ioctl(fd: usize, request: usize, arg: usize) -> isize {
    // Some callers pass ioctl numbers through a signed int, which
    // sign-extends to XLEN.  Linux compares the low 32 bits.
    let request = request & 0xffff_ffff;
    const TCGETS: usize = 0x5401;
    const TCSETS: usize = 0x5402;
    const TCSETSW: usize = 0x5403;
    const TCSETSF: usize = 0x5404;
    const TIOCGPGRP: usize = 0x540f;
    const TIOCSPGRP: usize = 0x5410;
    const TIOCGWINSZ: usize = 0x5413;
    const FIONBIO: usize = 0x5421;

    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    // FIONBIO is a generic file/socket ioctl, not a terminal one.  GLib and
    // glycin use it to make their private D-Bus socket non-blocking.
    if request == FIONBIO {
        if arg == 0 {
            return EFAULT;
        }
        let mut raw = [0u8; 4];
        if let Err(error) = copy_from_user(arg, &mut raw) {
            return error;
        }
        let nonblock = u32::from_ne_bytes(raw) != 0;
        return match unsafe { (*as_).set_nonblock(fd, nonblock) } {
            Ok(()) => 0,
            Err(error) => error,
        };
    }
    if let Some(device) = unsafe { (*as_).dev_fd(fd) } {
        return match device {
            crate::devfs::Dev::Fb => fb_ioctl(request, arg),
            crate::devfs::Dev::PtyMaster(index) => pty_ioctl(index, true, request, arg),
            crate::devfs::Dev::PtySlave(index) => pty_ioctl(index, false, request, arg),
            crate::devfs::Dev::Input(index) => input_ioctl(index, request, arg),
            _ => ENOTTY,
        };
    }
    if !unsafe { (*as_).is_tty_fd(fd) } {
        return ENOTTY;
    }
    match request {
        TCGETS => {
            if arg == 0 {
                return EFAULT;
            }
            let raw = termios_bytes(&crate::tty::termios());
            match copy_to_user(arg, &raw) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        TCSETS | TCSETSW | TCSETSF => {
            if arg == 0 {
                return EFAULT;
            }
            let mut raw = [0u8; 36];
            if let Err(error) = copy_from_user(arg, &mut raw) {
                return error;
            }
            crate::tty::set_termios(termios_from_bytes(&raw));
            0
        }
        TIOCGPGRP => {
            if arg == 0 {
                return EFAULT;
            }
            let pgid = crate::tty::fg_pgrp() as u32;
            match copy_to_user(arg, &pgid.to_ne_bytes()) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        TIOCSPGRP => {
            if arg == 0 {
                return EFAULT;
            }
            let mut raw = [0u8; 4];
            if let Err(error) = copy_from_user(arg, &mut raw) {
                return error;
            }
            crate::tty::set_fg_pgrp(u32::from_ne_bytes(raw));
            0
        }
        TIOCGWINSZ => {
            if arg == 0 {
                return EFAULT;
            }
            let mut raw = [0u8; 8];
            raw[0..2].copy_from_slice(&24u16.to_ne_bytes());
            raw[2..4].copy_from_slice(&80u16.to_ne_bytes());
            match copy_to_user(arg, &raw) {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        _ => ENOTTY,
    }
}

fn sys_fcntl(fd: usize, cmd: usize, arg: usize) -> isize {
    use canq_common::syscall::{FcntlCmd, O_NONBLOCK};
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EBADF;
    }
    let command = FcntlCmd::decode(cmd as u32);
    match command {
        FcntlCmd::DupFd | FcntlCmd::DupFdCloexec => {
            match unsafe { (*as_).dup_fd(fd, arg) } {
                Ok(new_fd) => {
                    if matches!(command, FcntlCmd::DupFdCloexec) {
                        let _ = unsafe { (*as_).set_fd_cloexec(new_fd, true) };
                    }
                    new_fd as isize
                }
                Err(error) => error,
            }
        }
        FcntlCmd::GetFd => match unsafe { (*as_).fd_cloexec(fd) } {
            Ok(cloexec) => canq_common::syscall::fcntl_getfd(cloexec) as isize,
            Err(error) => error,
        },
        FcntlCmd::SetFd => match unsafe {
            (*as_).set_fd_cloexec(fd, canq_common::syscall::fcntl_setfd(arg as u32))
        } {
            Ok(()) => 0,
            Err(error) => error,
        },
        FcntlCmd::GetFl => {
            if unsafe { (*as_).stat_fd(fd) }.is_err() {
                return EBADF;
            }
            canq_common::syscall::fcntl_getfl(unsafe { (*as_).is_nonblock(fd) }) as isize
        }
        FcntlCmd::SetFl => {
            let flags = canq_common::syscall::fcntl_setfl(0, arg as u32);
            match unsafe { (*as_).set_nonblock(fd, flags & O_NONBLOCK != 0) } {
                Ok(()) => 0,
                Err(error) => error,
            }
        }
        FcntlCmd::AddSeals => match unsafe { (*as_).mem_fd(fd) } {
            Some((store, index)) => match store.store().add_seals(index, arg as u32) {
                Ok(_) => 0,
                Err(error) => error,
            },
            None => EINVAL,
        },
        FcntlCmd::GetSeals => match unsafe { (*as_).mem_fd(fd) } {
            Some((store, index)) => match store.store().get_seals(index) {
                Ok(seals) => seals as isize,
                Err(error) => error,
            },
            None => EINVAL,
        },
        _ => ENOSYS,
    }
}

fn sys_dup(fd: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EBADF;
    }
    match unsafe { (*as_).dup_fd(fd, 0) } {
        Ok(fd) => fd as isize,
        Err(error) => error,
    }
}

fn sys_dup3(old: usize, new: usize, flags: usize) -> isize {
    if !canq_common::syscall::dup3_flags_valid(old as u64, new as u64, flags as u32) {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EBADF;
    }
    match unsafe { (*as_).dup_fd_at(old, new) } {
        Ok(fd) => {
            if flags & O_CLOEXEC != 0 {
                if let Err(error) = unsafe { (*as_).set_fd_cloexec(fd, true) } {
                    return error;
                }
            }
            fd as isize
        }
        Err(error) => error,
    }
}

fn sys_linux_clone(
    frame: &mut TrapFrame,
    flags: usize,
    stack: usize,
    parent_tid: usize,
    tls: usize,
    child_tid: usize,
) -> isize {
    const CLONE_VM: usize = 0x0000_0100;
    const CLONE_THREAD: usize = 0x0001_0000;
    const CLONE_SETTLS: usize = 0x0008_0000;
    const CLONE_PARENT_SETTID: usize = 0x0010_0000;
    const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
    const CLONE_CHILD_SETTID: usize = 0x0100_0000;

    if flags & CLONE_THREAD == 0 {
        // posix_spawn uses CLONE_VM|CLONE_VFORK.  The child gets a private
        // copy and the parent blocks until it execs; this preserves vfork's
        // ordering without letting child file actions affect the parent.
        // The custom SYS_FORK above keeps its stricter rule.
        const CLONE_VFORK: usize = 0x0000_4000;
        if flags & CLONE_VM != 0 && flags & CLONE_VFORK != 0 {
            return sys_vfork(frame, stack);
        }
        return sys_fork(frame, true);
    }
    if flags & CLONE_VM == 0 {
        return EINVAL;
    }
    let parent = current_task();
    let as_ = unsafe { (*parent).mm };
    if as_.is_null() {
        return EFAULT;
    }
    if stack == 0 || !stack.is_multiple_of(16) {
        return EINVAL;
    }
    let as_ref = unsafe { &*as_ };
    let stack_ok = stack > mm::USER_BASE
        && stack <= mm::USER_LIMIT
        && as_ref
            .translate(stack - 8)
            .is_some_and(|(_, f)| f.user() && f.writable());
    if !stack_ok {
        return EFAULT;
    }

    // A thread shares the address space and resumes after the ecall with
    // a0 = 0, on the stack supplied by musl's __clone.
    as_ref.retain();
    let mut child_frame = *frame;
    child_frame.regs[2] = stack;
    child_frame.regs[10] = 0;
    if flags & CLONE_SETTLS != 0 {
        child_frame.regs[4] = tls;
    }
    child_frame.sepc = frame.sepc + 4;

    let child = spawn_thread_task(
        unsafe { (*parent).cpu.load(Ordering::Acquire) as usize },
        "user-thread",
        PRIO_MED,
        as_,
        UserContext {
            kentry: user_entry,
            id: None,
            entry: 0,
            sp: 0,
            arg: 0,
            frame: Some(child_frame),
            pin: true,
            stealable: false,
            tgid: unsafe { (*parent).tgid.load(Ordering::Acquire) },
            clear_child_tid: if flags & CLONE_CHILD_CLEARTID != 0 {
                child_tid
            } else {
                0
            },
            signal_parent: parent,
            vfork_parent: core::ptr::null_mut(),
        },
    );
    if child.is_null() {
        return EAGAIN;
    }
    unsafe { (*child).fpu = (*parent).fpu };

    let tid = unsafe { (*child).id as u32 };
    if flags & CLONE_PARENT_SETTID != 0 && parent_tid != 0 {
        let _ = copy_to_user(parent_tid, &tid.to_ne_bytes());
    }
    if flags & CLONE_CHILD_SETTID != 0 && child_tid != 0 {
        let _ = copy_to_user(child_tid, &tid.to_ne_bytes());
    }
    sched::task_release(child);
    tid as isize
}

fn sys_getresid(ruid: usize, euid: usize, suid: usize) -> isize {
    for ptr in [ruid, euid, suid] {
        if ptr != 0 {
            if let Err(error) = copy_to_user(ptr, &0u32.to_ne_bytes()) {
                return error;
            }
        }
    }
    0
}

fn sys_unlinkat(dirfd: usize, path_ptr: usize, flags: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut path = [0u8; 128];
    let len = match copy_resolved_path(as_, dirfd, path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    match crate::vfs::unlink(&path[..len], flags as u32) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_mkdirat(dirfd: usize, path_ptr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut path = [0u8; 128];
    let len = match copy_resolved_path(as_, dirfd, path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    match crate::vfs::mkdir(&path[..len]) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_linkat(
    olddirfd: usize,
    old_ptr: usize,
    newdirfd: usize,
    new_ptr: usize,
    flags: usize,
) -> isize {
    const AT_SYMLINK_FOLLOW: usize = 0x400;
    if flags & !AT_SYMLINK_FOLLOW != 0 {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut old = [0u8; 128];
    let old_len = match copy_resolved_path(as_, olddirfd, old_ptr, &mut old) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let mut new = [0u8; 128];
    let new_len = match copy_resolved_path(as_, newdirfd, new_ptr, &mut new) {
        Ok(len) => len,
        Err(error) => return error,
    };
    match crate::vfs::link(&old[..old_len], &new[..new_len]) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_symlinkat(target_ptr: usize, dirfd: usize, path_ptr: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut target = [0u8; 128];
    let target_len = match copy_path(target_ptr, &mut target) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let mut path = [0u8; 128];
    let len = match copy_resolved_path(as_, dirfd, path_ptr, &mut path) {
        Ok(len) => len,
        Err(error) => return error,
    };
    match crate::vfs::symlink(&path[..len], &target[..target_len]) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_renameat2(
    olddirfd: usize,
    old_ptr: usize,
    newdirfd: usize,
    new_ptr: usize,
    flags: usize,
) -> isize {
    if flags != 0 {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let mut old = [0u8; 128];
    let old_len = match copy_resolved_path(as_, olddirfd, old_ptr, &mut old) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let mut new = [0u8; 128];
    let new_len = match copy_resolved_path(as_, newdirfd, new_ptr, &mut new) {
        Ok(len) => len,
        Err(error) => return error,
    };
    let result = crate::vfs::rename(&old[..old_len], &new[..new_len]);
    match result {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_nanosleep(req: usize, rem: usize) -> isize {
    let mut raw = [0u8; 16];
    if let Err(error) = copy_from_user(req, &mut raw) {
        return error;
    }
    let sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let nsec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return EINVAL;
    }
    let mut left_ns = (sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64);
    let task = current_task();
    while left_ns != 0 {
        if let Some(sig) = crate::signal::take_stop_signal(task) {
            crate::signal::stop_now(task, sig);
            continue;
        }
        if crate::signal::pending_unblocked(task) {
            if rem != 0 {
                let mut out = [0u8; 16];
                out[0..8].copy_from_slice(&((left_ns / 1_000_000_000) as i64).to_ne_bytes());
                out[8..16].copy_from_slice(&((left_ns % 1_000_000_000) as i64).to_ne_bytes());
                if let Err(error) = copy_to_user(rem, &out) {
                    return error;
                }
            }
            return EINTR;
        }
        let step = core::cmp::min(left_ns / 1_000_000, 10);
        if step != 0 {
            crate::timer::sleep_ms(step);
            left_ns -= step * 1_000_000;
        } else {
            // Sub-millisecond remainder: round up to one tick.
            crate::timer::sleep_ms(1);
            left_ns = 0;
        }
    }
    0
}

fn write_i64(buf: &mut [u8], off: usize, value: i64) {
    buf[off..off + 8].copy_from_slice(&value.to_ne_bytes());
}

fn sys_clock_gettime(ptr: usize) -> isize {
    let t = crate::trap::rdtime();
    let mut out = [0u8; 16];
    write_i64(&mut out, 0, (t / 10_000_000) as i64);
    write_i64(&mut out, 8, ((t % 10_000_000) * 100) as i64);
    match copy_to_user(ptr, &out) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_gettimeofday(ptr: usize) -> isize {
    let t = crate::trap::rdtime();
    let mut out = [0u8; 16];
    write_i64(&mut out, 0, (t / 10_000_000) as i64);
    write_i64(&mut out, 8, ((t % 10_000_000) / 10) as i64);
    match copy_to_user(ptr, &out) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_uname(ptr: usize) -> isize {
    let mut out = [0u8; 390];
    let fields: [&[u8]; 6] = [
        b"Linux",
        b"canq",
        env!("CARGO_PKG_VERSION").as_bytes(),
        b"canq",
        b"riscv64",
        b"",
    ];
    let mut i = 0;
    while i < fields.len() {
        let start = i * 65;
        out[start..start + fields[i].len()].copy_from_slice(fields[i]);
        i += 1;
    }
    match copy_to_user(ptr, &out) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_zero_user(ptr: usize, len: usize) -> isize {
    if ptr == 0 {
        return 0;
    }
    let zero = [0u8; 144];
    match copy_to_user(ptr, &zero[..len.min(zero.len())]) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_sched_getaffinity(ptr: usize, size: usize) -> isize {
    if ptr == 0 || size == 0 {
        return EINVAL;
    }
    let mut mask = [0u8; 128];
    let n = size.min(mask.len());
    mask[0] = 0x0f; // CPUs 0..3
    match copy_to_user(ptr, &mask[..n]) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_sigaltstack(ptr: usize) -> isize {
    if ptr == 0 {
        return 0;
    }
    // ss_flags = SS_DISABLE (2) at offset 8 of stack_t.
    let mut out = [0u8; 24];
    out[8..12].copy_from_slice(&2u32.to_ne_bytes());
    match copy_to_user(ptr, &out) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_rt_sigaction(sig: usize, act_ptr: usize, old_ptr: usize, sigsetsize: usize) -> isize {
    if sig == 0 || sig >= 32 || sigsetsize != 8 {
        return EINVAL;
    }
    if (sig == crate::signal::SIGKILL as usize || sig == crate::signal::SIGSTOP as usize)
        && act_ptr != 0
    {
        return EINVAL;
    }
    let task = current_task();
    if old_ptr != 0 {
        let action = crate::signal::action(task, sig as u32);
        let mut raw = [0u8; 32];
        raw[0..8].copy_from_slice(&(action.handler as u64).to_ne_bytes());
        raw[8..16].copy_from_slice(&(action.flags as u64).to_ne_bytes());
        raw[16..24].copy_from_slice(&(action.mask as u64).to_ne_bytes());
        if let Err(error) = copy_to_user(old_ptr, &raw) {
            return error;
        }
    }
    if act_ptr != 0 {
        let mut raw = [0u8; 32];
        if let Err(error) = copy_from_user(act_ptr, &mut raw) {
            return error;
        }
        let action = crate::signal::SigAction {
            handler: u64::from_ne_bytes(raw[0..8].try_into().unwrap()) as usize,
            flags: u64::from_ne_bytes(raw[8..16].try_into().unwrap()) as u32,
            mask: u64::from_ne_bytes(raw[16..24].try_into().unwrap()) as u32,
        };
        crate::signal::set_action(task, sig as u32, action);
    }
    0
}

fn sys_rt_sigprocmask(how: usize, set_ptr: usize, old_ptr: usize, sigsetsize: usize) -> isize {
    if sigsetsize != 8 {
        return EINVAL;
    }
    let task = current_task();
    if old_ptr != 0 {
        let old = crate::signal::blocked(task) as u64;
        if let Err(error) = copy_to_user(old_ptr, &old.to_ne_bytes()) {
            return error;
        }
    }
    if set_ptr != 0 {
        let mut raw = [0u8; 8];
        if let Err(error) = copy_from_user(set_ptr, &mut raw) {
            return error;
        }
        let set = u64::from_ne_bytes(raw) as u32;
        if let Err(error) = crate::signal::set_mask(task, how, set) {
            return error;
        }
    }
    0
}

fn sys_kill(pid: isize, sig: usize) -> isize {
    if sig >= 32 {
        return EINVAL;
    }
    if pid == 0 {
        let tgid = unsafe { (*current_task()).tgid.load(Ordering::Acquire) };
        let pgid = crate::proc::pgid(tgid);
        return if crate::signal::send_pgrp(pgid, sig as u32) {
            0
        } else {
            -3
        };
    }
    if pid < 0 {
        return if crate::signal::send_pgrp((-pid) as u32, sig as u32) {
            0
        } else {
            -3
        };
    }
    // A positive pid names a process (thread-group id), not a Linux tid.
    if sig == 0 {
        return if crate::proc::is_live(pid as u32) {
            0
        } else {
            -3
        };
    }
    if crate::signal::send_process(pid as u32, sig as u32) {
        0
    } else {
        -3
    }
}

fn sys_tkill(tid: usize, sig: usize) -> isize {
    if sig >= 32 {
        return EINVAL;
    }
    let target = sched::find_task(tid as u32);
    if target.is_null() {
        return -3;
    }
    if sig != 0 && !crate::signal::send(target, sig as u32) {
        return -3;
    }
    0
}

fn sys_tgkill(tgid: usize, tid: usize, sig: usize) -> isize {
    if sig >= 32 {
        return EINVAL;
    }
    let target = sched::find_task(tid as u32);
    if target.is_null()
        || unsafe { (*target).tgid.load(Ordering::Acquire) } as usize != tgid
    {
        return -3;
    }
    if sig != 0 && !crate::signal::send(target, sig as u32) {
        return -3;
    }
    0
}

fn sys_setpgid(pid: isize, pgid: isize) -> isize {
    let cur = current_task();
    let current_pid = unsafe { (*cur).tgid.load(Ordering::Acquire) };
    let target_pid = if pid == 0 {
        current_pid
    } else {
        pid as u32
    };
    if !crate::proc::is_live(target_pid) {
        return ESRCH;
    }
    if target_pid != current_pid && crate::proc::parent_pid(target_pid) != current_pid {
        return ESRCH;
    }
    let pgid = if pgid == 0 { target_pid } else { pgid as u32 };
    if !crate::proc::set_pgid(target_pid, pgid) {
        return ESRCH;
    }
    0
}

fn sys_getpgid(pid: isize) -> isize {
    let cur = current_task();
    let target_pid = if pid == 0 {
        unsafe { (*cur).tgid.load(Ordering::Acquire) }
    } else {
        pid as u32
    };
    if !crate::proc::is_live(target_pid) {
        return ESRCH;
    }
    crate::proc::pgid(target_pid) as isize
}

fn sys_getsid(pid: isize) -> isize {
    let cur = current_task();
    let target_pid = if pid == 0 {
        unsafe { (*cur).tgid.load(Ordering::Acquire) }
    } else {
        pid as u32
    };
    if !crate::proc::is_live(target_pid) {
        return ESRCH;
    }
    crate::proc::sid(target_pid) as isize
}

fn sys_setsid() -> isize {
    let cur = current_task();
    let pid = unsafe { (*cur).tgid.load(Ordering::Acquire) };
    if !crate::proc::set_sid_pgid(pid, pid, pid) {
        return ESRCH;
    }
    pid as isize
}

fn sys_ppoll(fds_ptr: usize, nfds: usize, timeout_ptr: usize) -> isize {
    // Linux rejects only nfds above RLIMIT_NOFILE.  The old fixed 32-entry
    // cap made desktop processes fail once they polled a few more sources.
    if nfds > crate::mm::MAX_FDS {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let infinite = timeout_ptr == 0;
    let mut timeout_ms = 0u64;
    if !infinite {
        let mut raw = [0u8; 16];
        if let Err(error) = copy_from_user(timeout_ptr, &mut raw) {
            return error;
        }
        let sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
        let nsec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
        if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
            return EINVAL;
        }
        timeout_ms = (sec as u64).saturating_mul(1000) + (nsec as u64) / 1_000_000;
    }

    let scan = |fds_ptr: usize| -> Result<usize, isize> {
        let mut ready = 0usize;
        let mut i = 0;
        while i < nfds {
            let mut raw = [0u8; 8];
            if let Err(error) = copy_from_user(fds_ptr + i * 8, &mut raw) {
                return Err(error);
            }
            let entry = PollFd::from_ne_bytes(raw);
            let revents = if entry.fd >= 0 {
                unsafe { (*as_).poll_fd(entry.fd as usize, entry.events) }
            } else {
                0
            };
            if revents != 0 {
                ready += 1;
            }
            let entry = PollFd {
                revents,
                ..entry
            };
            if let Err(error) = copy_to_user(fds_ptr + i * 8, &entry.to_ne_bytes()) {
                return Err(error);
            }
            i += 1;
        }
        Ok(ready)
    };

    let ready = match scan(fds_ptr) {
        Ok(ready) => ready,
        Err(error) => return error,
    };
    if ready != 0 {
        return ready as isize;
    }
    if !infinite && timeout_ms == 0 {
        return 0;
    }
    let deadline = if infinite {
        u64::MAX
    } else {
        crate::trap::rdtime().saturating_add(timeout_ms * 10_000)
    };
    loop {
        if crate::signal::pending_unblocked(current_task()) {
            return EINTR;
        }
        if crate::trap::rdtime() >= deadline {
            break;
        }
        match scan(fds_ptr) {
            Ok(0) => {}
            Ok(ready) => return ready as isize,
            Err(error) => return error,
        }
        crate::cpu::enable_irqs();
        sched::yield_now();
        crate::cpu::disable_irqs();
    }
    match scan(fds_ptr) {
        Ok(ready) => ready as isize,
        Err(error) => error,
    }
}

fn read_fd_set(ptr: usize, words: usize, out: &mut FdSet) -> Result<(), isize> {
    if ptr == 0 || words == 0 {
        return Ok(());
    }
    if words > FD_SET_WORDS {
        return Err(EINVAL);
    }
    let mut raw = [0u8; FD_SET_WORDS * 8];
    copy_from_user(ptr, &mut raw[..words * 8])?;
    *out = FdSet::from_ne_bytes(&raw[..words * 8]).ok_or(EINVAL)?;
    Ok(())
}

fn write_fd_set(ptr: usize, words: usize, set: &FdSet) -> Result<(), isize> {
    if ptr == 0 || words == 0 {
        return Ok(());
    }
    if words > FD_SET_WORDS {
        return Err(EINVAL);
    }
    let mut raw = [0u8; FD_SET_WORDS * 8];
    if !set.write_ne_bytes(&mut raw[..words * 8]) {
        return Err(EINVAL);
    }
    copy_to_user(ptr, &raw[..words * 8])
}

fn sys_pselect6(
    nfds: usize,
    read_ptr: usize,
    write_ptr: usize,
    except_ptr: usize,
    timeout_ptr: usize,
    _sigmask: usize,
) -> isize {
    if nfds > FD_SETSIZE {
        return EINVAL;
    }
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let words = (nfds + 63) / 64;
    let mut read_set = FdSet::new();
    let mut write_set = FdSet::new();
    let mut except_set = FdSet::new();
    if let Err(error) = read_fd_set(read_ptr, words, &mut read_set) {
        return error;
    }
    if let Err(error) = read_fd_set(write_ptr, words, &mut write_set) {
        return error;
    }
    if let Err(error) = read_fd_set(except_ptr, words, &mut except_set) {
        return error;
    }
    let infinite = timeout_ptr == 0;
    let timeout_ns = if infinite {
        u64::MAX
    } else {
        match read_timespec(timeout_ptr) {
            Ok(ns) => ns,
            Err(error) => return error,
        }
    };
    let start = crate::trap::rdtime().saturating_mul(100);
    let scan = || -> Result<usize, isize> {
        let mut read_out = FdSet::new();
        let mut write_out = FdSet::new();
        let mut except_out = FdSet::new();
        let mut ready = 0usize;
        let mut fd = 0;
        while fd < nfds {
            let read = read_set.contains(fd);
            let write = write_set.contains(fd);
            let except = except_set.contains(fd);
            if read || write || except {
                let events = select_events(read, write, except);
                let revents = unsafe { (*as_).poll_fd(fd, events) };
                if revents & POLLNVAL != 0 {
                    return Err(EBADF);
                }
                let mut counted = false;
                if read && read_ready(revents) {
                    read_out.insert(fd);
                    counted = true;
                }
                if write && write_ready(revents) {
                    write_out.insert(fd);
                    counted = true;
                }
                if except && except_ready(revents) {
                    except_out.insert(fd);
                    counted = true;
                }
                if counted {
                    ready += 1;
                }
            }
            fd += 1;
        }
        write_fd_set(read_ptr, words, &read_out)?;
        write_fd_set(write_ptr, words, &write_out)?;
        write_fd_set(except_ptr, words, &except_out)?;
        Ok(ready)
    };
    loop {
        match scan() {
            Ok(0) => {}
            Ok(ready) => {
                if !infinite {
                    let elapsed = crate::trap::rdtime().saturating_mul(100).saturating_sub(start);
                    let remaining = timeout_ns.saturating_sub(elapsed);
                    let _ = write_timespec(timeout_ptr, remaining);
                }
                return ready as isize;
            }
            Err(error) => return error,
        }
        let elapsed = crate::trap::rdtime().saturating_mul(100).saturating_sub(start);
        if !infinite && elapsed >= timeout_ns {
            if timeout_ptr != 0 {
                let _ = write_timespec(timeout_ptr, 0);
            }
            return 0;
        }
        if crate::signal::pending_unblocked(current_task()) {
            return EINTR;
        }
        crate::cpu::enable_irqs();
        sched::yield_now();
        crate::cpu::disable_irqs();
    }
}

fn sys_getppid() -> isize {
    let task = current_task();
    let tgid = unsafe { (*task).tgid.load(Ordering::Acquire) };
    crate::proc::parent_pid(tgid) as isize
}

fn sys_set_tid_address(ptr: usize) -> isize {
    let task = current_task();
    unsafe { (*task).clear_child_tid.store(ptr, Ordering::Release) };
    unsafe { (*task).id as isize }
}

const ROBUST_LIST_HEAD_SIZE: usize = 24;

/// Mark one robust-list futex owner-dead and wake a normal-futex waiter.
unsafe fn robust_futex_death(tid: u32, addr: usize) {
    if addr == 0 || addr & 3 != 0 {
        return;
    }
    let task = current_task();
    if task.is_null() || (*task).mm.is_null() {
        return;
    }
    let mm = (*task).mm;
    // PI entries are handed off by futex::task_exit.  Handling one here as a
    // normal futex would race with that handoff and lose the next owner.
    if crate::futex::has_pi(mm, addr) {
        return;
    }
    for _ in 0..4 {
        let word = match copy_u32_from_user(addr) {
            Ok(word) => word,
            Err(_) => return,
        };
        if word & canq_common::futex::TID_MASK != tid {
            return;
        }
        let new_word = (word & canq_common::futex::WAITERS)
            | canq_common::futex::OWNER_DIED;
        match user_cmpxchg_u32(addr, word, new_word) {
            Ok(old) if old == word => {
                let _ = crate::futex::wake_addr(mm, addr, 1);
                return;
            }
            Ok(_) => continue,
            Err(_) => return,
        }
    }
}

/// Walk a thread's robust list on exit.  `entry - futex_offset` is the user
/// futex word; entries owned by another thread are skipped.
pub unsafe fn robust_list_exit(tid: u32, head: usize) {
    if head == 0 {
        return;
    }
    let mut raw = [0u8; ROBUST_LIST_HEAD_SIZE];
    if copy_from_user(head, &mut raw).is_err() {
        return;
    }
    let next = usize::from_ne_bytes(raw[0..8].try_into().unwrap());
    let futex_offset = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
    let pending = usize::from_ne_bytes(raw[16..24].try_into().unwrap());
    if pending != 0 {
        robust_futex_death(tid, pending.wrapping_sub(futex_offset as usize));
    }
    let mut entry = next;
    let mut count = 0usize;
    while entry != 0 && entry != head && count < 2048 {
        robust_futex_death(tid, entry.wrapping_sub(futex_offset as usize));
        let mut link = [0u8; 8];
        if copy_from_user(entry, &mut link).is_err() {
            break;
        }
        entry = usize::from_ne_bytes(link);
        count += 1;
    }
}

fn sys_set_robust_list(head: usize, len: usize) -> isize {
    unsafe {
    if head == 0 {
        if len != 0 {
            return EINVAL;
        }
        let task = current_task();
        (*task).robust_list.store(0, Ordering::Release);
        (*task).robust_list_len.store(0, Ordering::Release);
        return 0;
    }
    if len != ROBUST_LIST_HEAD_SIZE || head & 7 != 0 {
        return EINVAL;
    }
    let task = current_task();
    (*task).robust_list.store(head, Ordering::Release);
    (*task).robust_list_len.store(len, Ordering::Release);
    0
    }
}

fn sys_get_robust_list(pid: usize, head_ptr: usize, len_ptr: usize) -> isize {
    unsafe {
    let task = if pid == 0 {
        current_task()
    } else {
        sched::find_task(pid as u32)
    };
    if task.is_null() {
        return ESRCH;
    }
    if head_ptr == 0 || len_ptr == 0 {
        return EFAULT;
    }
    let head = (*task).robust_list.load(Ordering::Acquire);
    let len = (*task).robust_list_len.load(Ordering::Acquire);
    if copy_to_user(head_ptr, &head.to_ne_bytes()).is_err()
        || copy_to_user(len_ptr, &len.to_ne_bytes()).is_err()
    {
        return EFAULT;
    }
    0
    }
}

fn sys_futex(
    uaddr: usize,
    op: usize,
    val: usize,
    timeout: usize,
    uaddr2: usize,
    val3: usize,
) -> isize {
    use canq_common::futex::{
        CMP_REQUEUE as FUTEX_CMP_REQUEUE,
        CMP_REQUEUE_PI as FUTEX_CMP_REQUEUE_PI, LOCK_PI as FUTEX_LOCK_PI,
        LOCK_PI2 as FUTEX_LOCK_PI2, REQUEUE as FUTEX_REQUEUE,
        TRYLOCK_PI as FUTEX_TRYLOCK_PI,
        UNLOCK_PI as FUTEX_UNLOCK_PI, WAIT as FUTEX_WAIT,
        WAIT_BITSET as FUTEX_WAIT_BITSET, WAIT_REQUEUE_PI as FUTEX_WAIT_REQUEUE_PI,
        WAKE as FUTEX_WAKE, WAKE_BITSET as FUTEX_WAKE_BITSET,
    };
    let cmd = canq_common::futex::cmd(op as u32);
    let task = current_task();
    let mm = unsafe { (*task).mm };
    if mm.is_null() {
        return EFAULT;
    }
    let shared = !canq_common::futex::private(op as u32);
    let key = match crate::futex::key(mm, uaddr, shared) {
        Ok(key) => key,
        Err(error) => return error,
    };
    match cmd {
        FUTEX_WAIT => {
            let timeout_ns = if timeout == 0 {
                None
            } else {
                match read_timespec(timeout) {
                    Ok(ns) => Some(ns),
                    Err(error) => return error,
                }
            };
            crate::futex::wait(
                key,
                uaddr,
                val as u32,
                timeout_ns,
                canq_common::futex::BITSET_MATCH_ANY,
            )
        }
        FUTEX_WAIT_BITSET => {
            let bitset = val3 as u32;
            if bitset == 0 {
                return EINVAL;
            }
            let timeout_ns = if timeout == 0 {
                None
            } else {
                let mut raw = [0u8; 16];
                if let Err(error) = copy_from_user(timeout, &mut raw) {
                    return error;
                }
                let sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
                let nsec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
                if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
                    return EINVAL;
                }
                let deadline_ns = (sec as u64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add(nsec as u64);
                let now_ns = (crate::trap::rdtime() as u64).saturating_mul(100);
                Some(deadline_ns.saturating_sub(now_ns))
            };
            crate::futex::wait(key, uaddr, val as u32, timeout_ns, bitset)
        }
        FUTEX_LOCK_PI | FUTEX_LOCK_PI2 | FUTEX_TRYLOCK_PI => {
            let timeout_ns = if timeout == 0 {
                None
            } else {
                match read_timespec(timeout) {
                    Ok(ns) => Some(ns),
                    Err(error) => return error,
                }
            };
            crate::futex::lock_pi(uaddr, cmd == FUTEX_TRYLOCK_PI, timeout_ns, shared)
        }
        FUTEX_UNLOCK_PI => crate::futex::unlock_pi(uaddr, shared),
        FUTEX_WAKE => {
            crate::futex::wake(key, val, canq_common::futex::BITSET_MATCH_ANY) as isize
        }
        FUTEX_WAKE_BITSET => {
            let bitset = val3 as u32;
            if bitset == 0 {
                return EINVAL;
            }
            crate::futex::wake(key, val, bitset) as isize
        }
        FUTEX_REQUEUE => {
            let new_key = match crate::futex::key(mm, uaddr2, shared) {
                Ok(key) => key,
                Err(error) => return error,
            };
            crate::futex::requeue(key, new_key, val, timeout) as isize
        }
        FUTEX_CMP_REQUEUE => {
            let mut raw = [0u8; 4];
            if let Err(error) = copy_from_user(uaddr, &mut raw) {
                return error;
            }
            if u32::from_ne_bytes(raw) != val3 as u32 {
                return EAGAIN;
            }
            let new_key = match crate::futex::key(mm, uaddr2, shared) {
                Ok(key) => key,
                Err(error) => return error,
            };
            crate::futex::requeue(key, new_key, val, timeout) as isize
        }
        FUTEX_CMP_REQUEUE_PI => {
            if uaddr2 & 3 != 0 {
                return EINVAL;
            }
            crate::futex::cmp_requeue_pi(key, uaddr2, val3 as u32, timeout, shared)
        }
        FUTEX_WAIT_REQUEUE_PI => {
            if uaddr2 & 3 != 0 {
                return EINVAL;
            }
            let timeout_ns = if timeout == 0 {
                None
            } else {
                match read_timespec(timeout) {
                    Ok(ns) => Some(ns),
                    Err(error) => return error,
                }
            };
            crate::futex::wait_requeue_pi(key, uaddr, val as u32, timeout_ns)
        }
        _ => ENOSYS,
    }
}

fn sys_prlimit64(resource: usize, _new: usize, old: usize) -> isize {
    const RLIMIT_STACK: usize = 3;
    const RLIMIT_CORE: usize = 4;
    const RLIMIT_NOFILE: usize = 7;
    const RLIMIT_MEMLOCK: usize = 8;

    if old != 0 {
        let value = match resource {
            RLIMIT_STACK => 8 * 1024 * 1024,
            RLIMIT_CORE => 0,
            // Must be finite: Xtrans treats a negative sysconf(_SC_OPEN_MAX)
            // as "every descriptor is too large" and refuses to open sockets.
            RLIMIT_NOFILE => 1024,
            RLIMIT_MEMLOCK => 64 * 1024 * 1024,
            _ => u64::MAX,
        };
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&value.to_ne_bytes());
        out[8..16].copy_from_slice(&value.to_ne_bytes());
        if let Err(error) = copy_to_user(old, &out) {
            return error;
        }
    }
    0
}

fn sys_sysinfo(ptr: usize) -> isize {
    let mut out = [0u8; 112];
    let (free, _, _) = crate::frames::stats();
    let total = crate::frames::N_FRAMES as u64 * PAGE_SIZE as u64;
    let freeram = free as u64 * PAGE_SIZE as u64;
    out[32..40].copy_from_slice(&total.to_ne_bytes());
    out[40..48].copy_from_slice(&freeram.to_ne_bytes());
    out[104..108].copy_from_slice(&(PAGE_SIZE as u32).to_ne_bytes());
    match copy_to_user(ptr, &out) {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_getrandom(ptr: usize, len: usize) -> isize {
    if len > 256 {
        return EINVAL;
    }
    let mut out = [0u8; 256];
    let mut t = crate::trap::rdtime();
    let mut i = 0;
    while i < len {
        t = t.wrapping_mul(6364136223846793005).wrapping_add(1);
        out[i] = (t >> 33) as u8;
        i += 1;
    }
    match copy_to_user(ptr, &out[..len]) {
        Ok(()) => len as isize,
        Err(error) => error,
    }
}

fn sys_setprio(prio: usize) -> isize {
    if prio == 0 || prio > crate::sched::PRIO_MAX as usize {
        return EINVAL;
    }
    let task = current_task();
    let flags = crate::cpu::irq_save();
    unsafe {
        (*task).base_prio = prio as u8;
        crate::sched::recompute_priority(task);
    }
    crate::cpu::irq_restore(flags);
    0
}

fn sys_fsync(fd: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EBADF;
    }
    match unsafe { (*as_).stat_fd(fd) } {
        Ok(_) => 0,
        Err(error) => error,
    }
}

fn sys_close(fd: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    match unsafe { (*as_).close_fd(fd) } {
        Ok(()) => 0,
        Err(error) => error,
    }
}

fn sys_lseek(fd: usize, offset: isize, whence: usize) -> isize {
    let as_ = unsafe { (*current_task()).mm };
    if as_.is_null() {
        return EFAULT;
    }
    match unsafe { (*as_).lseek_fd(fd, offset, whence) } {
        Ok(pos) => pos as isize,
        Err(error) => error,
    }
}

/// Create a thread sharing the caller's address space.
///
/// `entry` is the U-mode function, `stack` its initial sp, `arg` the value in
/// a0, and `cpu` the target hart.  The parent gets the new task id; the child
/// starts directly at `entry`.
fn sys_clone(entry: usize, stack: usize, arg: usize, cpu: usize) -> isize {
    let t = current_task();
    let as_ = unsafe { (*t).mm };
    if as_.is_null() {
        return EFAULT;
    }
    if cpu >= MAX_CPUS || !CPUS[cpu].online.load(Ordering::Acquire) {
        return EINVAL;
    }
    if !stack.is_multiple_of(16) {
        return EINVAL;
    }

    let as_ref = unsafe { &*as_ };
    let entry_ok = as_ref
        .translate(entry)
        .is_some_and(|(_, f)| f.user() && f.executable());
    let stack_ok = stack > mm::USER_BASE
        && stack <= mm::USER_LIMIT
        && as_ref
            .translate(stack - 8)
            .is_some_and(|(_, f)| f.user() && f.writable());
    if !entry_ok || !stack_ok {
        return EFAULT;
    }

    // The child owns a new reference; spawn_user_task takes it over.
    as_ref.retain();
    let child = spawn_process_task(
        cpu,
        "user-thread",
        PRIO_MED,
        as_,
        0,
        UserContext {
            kentry: user_entry,
            id: None,
            entry,
            sp: stack,
            arg,
            frame: None,
            pin: true,
            stealable: false,
            // The legacy Canq clone shares the mm but keeps independent
            // process semantics; Linux CLONE_THREAD uses a shared tgid.
            tgid: 0,
            clear_child_tid: 0,
            signal_parent: t,
            vfork_parent: core::ptr::null_mut(),
        },
    );
    if child.is_null() {
        return EAGAIN;
    }
    let id = unsafe { (*child).id as isize };
    sched::task_release(child);
    id
}

/// vfork: fork a child, then block until it execs or exits.  The child
/// receives its own copy of the address space and descriptor table, so
/// posix_spawn's file actions cannot disturb the parent.  The wait keeps
/// vfork's contract that the parent does not run past the call until the
/// child has committed to its exec.
fn sys_vfork(frame: &mut TrapFrame, stack: usize) -> isize {
    let parent = current_task();
    let as_ = unsafe { (*parent).mm };
    if as_.is_null() {
        return EFAULT;
    }
    let parent_pid = unsafe { (*parent).tgid.load(Ordering::Acquire) };
    if !crate::proc::children_has_room(parent_pid) {
        crate::println!(
            "[user] fork: pid {} child table full ({}/{})",
            parent_pid,
            crate::proc::child_count(parent_pid),
            MAX_CHILDREN
        );
        return EAGAIN;
    }
    unsafe {
        crate::asm::fpu_save((*parent).fpu.as_mut_ptr());
        (*parent).vfork_done.store(false, Ordering::Release);
    }
    crate::cpu::enable_irqs();
    let child_as = unsafe { (*as_).fork_copy() };
    crate::cpu::disable_irqs();
    let child_as = match child_as {
        Some(child_as) => child_as,
        None => return ENOMEM,
    };
    let mut child_frame = *frame;
    if stack != 0 {
        child_frame.regs[2] = stack;
    }
    child_frame.regs[10] = 0;
    child_frame.sepc = frame.sepc + 4;
    let child = spawn_process_task(
        unsafe { (*parent).cpu.load(Ordering::Acquire) as usize },
        "user-vfork",
        PRIO_MED,
        child_as,
        parent_pid,
        UserContext {
            kentry: user_entry,
            id: None,
            entry: 0,
            sp: 0,
            arg: 0,
            frame: Some(child_frame),
            pin: true,
            stealable: false,
            tgid: 0,
            clear_child_tid: 0,
            signal_parent: parent,
            vfork_parent: parent,
        },
    );
    if child.is_null() {
        return EAGAIN;
    }
    unsafe { (*child).fpu = (*parent).fpu };
    crate::cpu::enable_irqs();
    while !unsafe { (*parent).vfork_done.load(Ordering::Acquire) } {
        if unsafe { (*child).state.load(Ordering::Acquire) } == TASK_DEAD {
            break;
        }
        sched::yield_now();
    }
    crate::cpu::disable_irqs();
    unsafe { crate::proc::check_children((*parent).tgid.load(Ordering::Acquire)) };
    let id = unsafe { (*child).id as isize };
    sched::task_release(child);
    id
}

/// Fork the current process.  `allow_shared` permits the vfork path used by
/// `posix_spawn` to copy an address space that other threads still share; a
/// plain fork requires a single-threaded process and otherwise returns
/// `EAGAIN`.  The child gets a deep copy of
/// the address space and resumes after the `ecall` with `a0 = 0`.
fn sys_fork(frame: &mut TrapFrame, allow_shared: bool) -> isize {
    let parent = current_task();
    let as_ = unsafe { (*parent).mm };
    if as_.is_null() {
        return EFAULT;
    }
    if unsafe { (*as_).refs() } != 1 && !allow_shared {
        crate::println!(
            "[user] fork: pid {} shares an mm (refs {})",
            unsafe { (*parent).id },
            unsafe { (*as_).refs() }
        );
        return EAGAIN;
    }
    let parent_pid = unsafe { (*parent).tgid.load(Ordering::Acquire) };
    if !crate::proc::children_has_room(parent_pid) {
        crate::println!(
            "[user] fork: pid {} child table full ({}/{})",
            parent_pid,
            crate::proc::child_count(parent_pid),
            MAX_CHILDREN
        );
        return EAGAIN;
    }

    unsafe { crate::asm::fpu_save((*parent).fpu.as_mut_ptr()) };

    crate::cpu::enable_irqs();
    let child_as = unsafe { (*as_).fork_copy() };
    crate::cpu::disable_irqs();
    let child_as = match child_as {
        Some(child_as) => child_as,
        None => return ENOMEM,
    };

    let mut child_frame = *frame;
    child_frame.regs[10] = 0;
    child_frame.sepc = frame.sepc + 4;

    let child = spawn_process_task(
        unsafe { (*parent).cpu.load(Ordering::Acquire) as usize },
        "user-fork",
        PRIO_MED,
        child_as,
        parent_pid,
        UserContext {
            kentry: user_entry,
            id: None,
            entry: 0,
            sp: 0,
            arg: 0,
            frame: Some(child_frame),
            pin: true,
            stealable: false,
            tgid: 0,
            clear_child_tid: 0,
            signal_parent: parent,
            vfork_parent: core::ptr::null_mut(),
        },
    );
    if child.is_null() {
        return EAGAIN;
    }
    unsafe { (*child).fpu = (*parent).fpu };
    unsafe { crate::proc::check_children((*parent).tgid.load(Ordering::Acquire)) };
    let id = unsafe { (*child).id as isize };
    sched::task_release(child);
    id
}

/// Wait for a child (`pid == -1` for any) and return its raw exit status.
fn sys_wait(pid: isize) -> isize {
    if pid < -1 {
        return ECHILD;
    }
    let parent_pid = unsafe { (*current_task()).tgid.load(Ordering::Acquire) };
    let options = WaitOptions {
        nohang: false,
        untraced: false,
        continued: false,
    };
    loop {
        match crate::proc::try_wait(parent_pid, pid as i64, options) {
            crate::proc::WaitOutcome::Reaped { pid, status, .. } => {
                let parent_pid = unsafe { (*current_task()).tgid.load(Ordering::Acquire) };
                crate::proc::reap_child(parent_pid, pid);
                return status as isize;
            }
            crate::proc::WaitOutcome::Running => sched::yield_now(),
            crate::proc::WaitOutcome::NoChild => return ECHILD,
            crate::proc::WaitOutcome::Stopped { .. }
            | crate::proc::WaitOutcome::Continued { .. } => {
                sched::yield_now();
            }
        }
    }
}

/// `waitpid(pid, &status, options)`.  This kernel reports the raw 8-bit exit
/// status for the non-Linux ABI; `WNOHANG` returns 0 when a matching child is
/// still running.
fn wait_child(pid: isize, status_ptr: usize, options: usize, linux_status: bool) -> isize {
    if pid == 0 || pid < -1 || options & !(WNOHANG | WUNTRACED | WCONTINUED) != 0 {
        return ECHILD;
    }
    let wait_options = WaitOptions {
        nohang: options & WNOHANG != 0,
        untraced: linux_status && options & WUNTRACED != 0,
        continued: linux_status && options & WCONTINUED != 0,
    };
    let parent = current_task();
    let parent_pid = unsafe { (*parent).tgid.load(Ordering::Acquire) };
    loop {
        match crate::proc::try_wait(parent_pid, pid as i64, wait_options) {
            crate::proc::WaitOutcome::Reaped {
                pid,
                status,
                term_signal,
            } => {
                let status = if linux_status {
                    wait_status(status, term_signal)
                } else {
                    status as u32
                };
                if status_ptr != 0 {
                    if let Err(error) = copy_to_user(status_ptr, &status.to_ne_bytes()) {
                        return error;
                    }
                }
                crate::proc::reap_child(parent_pid, pid);
                return pid as isize;
            }
            crate::proc::WaitOutcome::Stopped { pid, signal } => {
                let status = stopped_status(signal as u32);
                if status_ptr != 0 {
                    if let Err(error) = copy_to_user(status_ptr, &status.to_ne_bytes()) {
                        return error;
                    }
                }
                return pid as isize;
            }
            crate::proc::WaitOutcome::Continued { pid } => {
                let status = WAIT_CONTINUED;
                if status_ptr != 0 {
                    if let Err(error) = copy_to_user(status_ptr, &status.to_ne_bytes()) {
                        return error;
                    }
                }
                return pid as isize;
            }
            crate::proc::WaitOutcome::Running => {
                if wait_options.nohang {
                    return 0;
                }
                if linux_status && crate::signal::pending_unblocked(parent) {
                    return EINTR;
                }
                sched::yield_now();
            }
            crate::proc::WaitOutcome::NoChild => return ECHILD,
        }
    }
}

fn sys_waitpid(pid: isize, status_ptr: usize, options: usize) -> isize {
    wait_child(pid, status_ptr, options, false)
}

fn sys_waitpid_linux(pid: isize, status_ptr: usize, options: usize) -> isize {
    wait_child(pid, status_ptr, options, true)
}

pub fn handle_ecall(frame: &mut TrapFrame) {
    debug_assert_eq!(frame.scause, 8);
    USER_ECALLS.fetch_add(1, Ordering::Relaxed);

    let args = canq_common::trap::SyscallArgs::capture(frame);
    let nr = args.number as usize;
    let a0 = args.arg(0) as usize;
    let a1 = args.arg(1) as usize;
    let a2 = args.arg(2) as usize;
    let a3 = args.arg(3) as usize;
    let a4 = args.arg(4) as usize;
    let a5 = args.arg(5) as usize;
    crate::trace::record(
        crate::trace::SYSCALL_ENTER,
        nr as u64,
        a0 as u64,
        0,
    );

    if nr == LINUX_RT_SIGRETURN {
        crate::signal::rt_sigreturn(frame);
        return;
    }
    if is_linux_syscall(nr) {
        linux_ecall(frame, nr, a0, a1, a2, a3, a4, a5);
        return;
    }

    if nr == SYS_EXECVE {
        let ret = sys_execve(frame, a0, a1, a2);
        if ret == 0 {
            return;
        }
        canq_common::trap::apply(
            frame,
            canq_common::trap::SyscallAction::Return(ret as i64),
        );
        return;
    }

    let ret = match nr {
        SYS_WRITE => sys_write(a0, a1),
        SYS_EXIT => {
            let status = a0 & 0xff;
            USER_EXIT_CODE.store(status, Ordering::Release);
            USER_DONE.fetch_add(1, Ordering::Release);
            crate::println!("[user] exit code={status}");
            task_exit_with_status(status);
        }
        SYS_YIELD => {
            sched::yield_now();
            0
        }
        SYS_GETPID => unsafe { (*current_task()).id as isize },
        SYS_TOUCHED => {
            TLB_TOUCHED.store(true, Ordering::Release);
            0
        }
        SYS_MMAP => sys_mmap(a0, a1),
        SYS_MUNMAP => sys_munmap(a0, a1),
        SYS_MPROTECT => sys_mprotect(a0, a1, a2),
        SYS_CLONE => sys_clone(a0, a1, a2, a3),
        SYS_SLEEP => sys_sleep(a0),
        SYS_FORK => sys_fork(frame, false),
        SYS_WAIT => sys_wait(a0 as isize),
        SYS_WAITPID => sys_waitpid(a0 as isize, a1, a2),
        SYS_READ => sys_read(a0, a1, a2),
        SYS_OPENAT => sys_openat(a0, a1, a2, a3),
        SYS_CLOSE => sys_close(a0),
        SYS_LSEEK => sys_lseek(a0, a1 as isize, a2),
        SYS_SETPRIO => sys_setprio(a0),
        _ => ENOSYS,
    };

    let action = if ret == EINTR
        && matches!(nr, SYS_READ | SYS_WRITE)
        && crate::signal::restart_pending(current_task())
    {
        canq_common::trap::SyscallAction::Restart
    } else {
        canq_common::trap::SyscallAction::Return(ret as i64)
    };
    canq_common::trap::apply(frame, action);
}

/// Resolve a user store fault on a COW page.  Returns false when this is
/// not a COW fault, leaving the fatal-fault path to report it.
pub fn handle_cow_fault(stval: usize) -> bool {
    let task = current_task();
    if task.is_null() {
        return false;
    }
    let mm = unsafe { (*task).mm };
    if mm.is_null() {
        return false;
    }
    unsafe { (*mm).cow_fault(stval) }
}

pub fn handle_user_fault(frame: &TrapFrame) -> ! {
    USER_FAULTS.fetch_add(1, Ordering::Relaxed);
    LAST_FAULT_STVAL.store(frame.stval, Ordering::Release);
    USER_DONE.fetch_add(1, Ordering::Release);
    let task = current_task();
    let (id, tgid, name, mm, root, entry, path_buf, path_len) = if task.is_null() {
        (0, 0, "?", core::ptr::null_mut(), 0, 0, [0u8; 64], 0)
    } else {
        unsafe {
            let mm = (*task).mm;
            let root = if mm.is_null() { 0 } else { (*mm).root() };
            let mut path_buf = [0u8; 64];
            let path_len;
            {
                let path_guard = (*task).exec_path.lock();
                let bytes = path_guard.get();
                path_len = bytes.len().min(path_buf.len());
                path_buf[..path_len].copy_from_slice(&bytes[..path_len]);
            }
            (
                (*task).id,
                (*task).tgid.load(Ordering::Acquire),
                (*task).name,
                mm,
                root,
                (*task).user_entry,
                path_buf,
                path_len,
            )
        }
    };
    let path = core::str::from_utf8(&path_buf[..path_len]).unwrap_or("?");
    crate::println!(
        "[user] fatal trap: scause={:#x} sepc={:#x} stval={:#x} sstatus={:#x} id={} tgid={} name={} path={} hart={} mm={:#x} root={:#x} entry={:#x} (task killed)",
        frame.scause,
        frame.sepc,
        frame.stval,
        frame.sstatus,
        id,
        tgid,
        name,
        path,
        crate::cpu::this_cpu().id,
        mm as usize,
        root,
        entry,
    );
    #[cfg(board_vf2)]
    {
        let va = frame.stval & !0xfff;
        if mm.is_null() {
            crate::println!("[user] fault pte va={va:#x}: no address space");
        } else {
            match unsafe { (*mm).debug_pte(va) } {
                Some(pte) => crate::println!(
                    "[user] fault pte va={va:#x} pte={pte:#x} v={} r={} w={} x={} u={}",
                    pte & 1,
                    (pte >> 1) & 1,
                    (pte >> 2) & 1,
                    (pte >> 3) & 1,
                    (pte >> 4) & 1
                ),
                None => crate::println!("[user] fault pte va={va:#x}: unmapped"),
            }
        }
        let satp: usize;
        unsafe {
            asm!("csrr {}, satp", out(reg) satp, options(nomem, nostack));
        }
        let active_root = (satp & ((1usize << 44) - 1)) << 12;
        let active_asid = (satp >> 44) & 0xffff;
        crate::println!(
            "[user] fault satp={satp:#x} active_root={active_root:#x} active_asid={active_asid} mm_root={root:#x}"
        );
    }
    crate::signal::terminate(task, crate::signal::SIGSEGV);
}

// ---- self-tests -----------------------------------------------------------

/// Wait until `n` address spaces have been reaped.  `n` is a cumulative
/// count, not a per-phase delta.  USER_DONE is checked by the callers that
/// care about it; an exec-based phase reaps two mms but only reports one
/// user exit, so the two counters are deliberately not tied together.
fn wait_for_user(n: usize) {
    while mm::reaped_count() < n {
        sched::yield_now();
    }
}

// Overlapping-munmap regression state.
static RACE_MM: AtomicUsize = AtomicUsize::new(0);
static RACE_BASE: AtomicUsize = AtomicUsize::new(0);
static RACE_DONE: AtomicUsize = AtomicUsize::new(0);
static RACE_OK: AtomicUsize = AtomicUsize::new(0);
static RACE_ERR: AtomicUsize = AtomicUsize::new(0);

extern "C" fn overlap_munmap_worker(_arg: usize) {
    let as_ = RACE_MM.load(Ordering::Acquire) as *mut AddressSpace;
    let base = RACE_BASE.load(Ordering::Acquire);
    match unsafe { (*as_).munmap(base, 8 * PAGE_SIZE) } {
        Ok(()) => RACE_OK.fetch_add(1, Ordering::Release),
        Err(_) => RACE_ERR.fetch_add(1, Ordering::Release),
    };
    RACE_DONE.fetch_or(1usize << crate::cpu::this_cpu().id, Ordering::Release);
    task_exit();
}

/// Two harts race to unmap the same eight-page range.  The per-mm range lock
/// must serialize them so exactly one succeeds and the VA extent is returned
/// exactly once.
fn overlapping_munmap_test() {
    let before = frames::stats();
    let as_ = AddressSpace::new().expect("user: load overlap address space");
    let base = unsafe { (*as_).mmap(16 * PAGE_SIZE, 1 << 1) }.expect("user: overlap mmap");
    RACE_MM.store(as_ as usize, Ordering::Release);
    RACE_BASE.store(base, Ordering::Release);
    RACE_DONE.store(0, Ordering::Relaxed);
    RACE_OK.store(0, Ordering::Relaxed);
    RACE_ERR.store(0, Ordering::Relaxed);

    sched::spawn_on(1, "munmap-a", overlap_munmap_worker, 0, PRIO_MED);
    sched::spawn_on(2, "munmap-b", overlap_munmap_worker, 0, PRIO_MED);
    let both = (1usize << 1) | (1usize << 2);
    while RACE_DONE.load(Ordering::Acquire) & both != both {
        sched::yield_now();
    }
    assert_eq!(
        RACE_OK.load(Ordering::Acquire),
        1,
        "user: overlapping munmap did not have exactly one winner"
    );
    assert_eq!(
        RACE_ERR.load(Ordering::Acquire),
        1,
        "user: overlapping munmap did not reject the loser"
    );
    assert!(
        unsafe { (*as_).translate(base) }.is_none(),
        "user: overlapping munmap left the winning range mapped"
    );
    let reuse = unsafe { (*as_).mmap(8 * PAGE_SIZE, 1 << 1) }.expect("user: overlap reuse");
    assert_eq!(reuse, base, "user: overlapping munmap leaked the VA range");

    unsafe { AddressSpace::destroy(as_) };
    // RACE_DONE is published before task_exit(), so the workers' kernel
    // stacks may still be waiting for their CPUs to reap them.  Wait for
    // those frees instead of sampling the frame count in the middle.
    let mut spins = 0;
    while frames::stats() != before {
        assert!(
            spins < 100_000,
            "user: overlapping munmap leaked frames: stats={:?} before={before:?}",
            frames::stats()
        );
        sched::yield_now();
        spins += 1;
    }
    crate::println!("[user] overlapping munmap: serialized, one winner");
}

/// Fault-inject every fork-copy allocation point and verify that the child
/// is rolled back without touching the source or leaking frames.
fn fork_copy_fault_test() {
    let before = frames::stats();
    let as_ = AddressSpace::new().expect("user: fault-copy address space");
    let base = unsafe { (*as_).mmap(4 * PAGE_SIZE, 1 << 1) }.expect("user: fault-copy mmap");
    let mut i = 0;
    while i < 4 {
        let (pa, _) = unsafe { (*as_).translate(base + i * PAGE_SIZE) }.expect("fault-copy map");
        unsafe { (pa as *mut u64).write_volatile(0xC0DE_0000 + i as u64) };
        i += 1;
    }
    let source_stats = frames::stats();
    mm::set_verify_fork_copy(true);
    let mut fail_after = 0;
    while fail_after < 16 {
        if let Some(child) = unsafe { (*as_).fork_copy_with_fail(fail_after) } {
            unsafe { AddressSpace::destroy(child) };
        }
        assert_eq!(
            frames::stats(),
            source_stats,
            "user: fork-copy fault injection leaked at {fail_after}"
        );
        fail_after += 1;
    }
    mm::set_verify_fork_copy(false);
    unsafe { AddressSpace::destroy(as_) };
    assert_eq!(
        frames::stats(),
        before,
        "user: fork-copy fault test leaked frames"
    );
    crate::println!("[user] fork-copy fault injection: all allocation points clean");
}

/// Randomized copy/verify/isolation loop.
fn fork_copy_stress_test() {
    let before = frames::stats();
    let mut seed = 0x5eed_1234_9abc_def0u64;
    mm::set_verify_fork_copy(true);
    let mut round = 0;
    while round < 32 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let pages = 1 + (seed as usize % 6);
        let as_ = AddressSpace::new().expect("user: stress-copy address space");
        let base = unsafe { (*as_).mmap(pages * PAGE_SIZE, 1 << 1) }.expect("user: stress mmap");
        let mut i = 0;
        while i < pages {
            let (pa, _) = unsafe { (*as_).translate(base + i * PAGE_SIZE) }.expect("stress map");
            unsafe { (pa as *mut u64).write_volatile(seed ^ i as u64) };
            i += 1;
        }
        let (parent_before, _) = unsafe { (*as_).translate(base) }.expect("stress parent map");
        let child = unsafe { (*as_).fork_copy() }.expect("user: stress fork_copy");
        let (child_before, _) = unsafe { (*child).translate(base) }.expect("stress child map");
        assert_eq!(
            child_before, parent_before,
            "user: fork did not share the COW page"
        );
        assert!(
            unsafe { (*child).cow_fault(base) },
            "user: child COW fault was not resolved"
        );
        let (child_pa, _) = unsafe { (*child).translate(base) }.expect("stress child map");
        assert_ne!(
            child_pa, parent_before,
            "user: COW fault did not install a private page"
        );
        unsafe { (child_pa as *mut u64).write_volatile(0xdead_beef) };
        let (parent_pa, _) = unsafe { (*as_).translate(base) }.expect("stress parent map");
        assert_eq!(
            parent_pa, parent_before,
            "user: child COW changed the parent page table"
        );
        assert_eq!(
            unsafe { (parent_pa as *const u64).read_volatile() },
            seed,
            "user: child write reached the parent"
        );
        unsafe { AddressSpace::destroy(child) };
        unsafe { AddressSpace::destroy(as_) };
        assert_eq!(
            frames::stats(),
            before,
            "user: fork-copy stress leaked at round {round}"
        );
        round += 1;
    }
    mm::set_verify_fork_copy(false);
    crate::println!("[user] fork-copy stress: 32 verified copies, parent isolated");
}

/// Exercise the VMA table: split/merge, protection changes, partial unmap,
/// first-fit reuse, fork copy and table-full rollback.
fn vma_test() {
    const RW: usize = 1 << 1;
    const RO: usize = 1 << 0;

    let before = frames::stats();
    let as_ = AddressSpace::new().expect("user: VMA address space");
    let base = unsafe { (*as_).mmap(4 * PAGE_SIZE, RW) }.expect("user: VMA mmap");

    unsafe { (*as_).mprotect(base + PAGE_SIZE, 2 * PAGE_SIZE, RO) }
        .expect("user: VMA mprotect split");
    let (_, flags) = unsafe { (*as_).translate(base) }.expect("VMA page 0");
    assert!(flags.writable(), "VMA page 0 lost write permission");
    let (_, flags) = unsafe { (*as_).translate(base + PAGE_SIZE) }.expect("VMA page 1");
    assert!(!flags.writable(), "VMA page 1 stayed writable");
    let (_, flags) = unsafe { (*as_).translate(base + 3 * PAGE_SIZE) }.expect("VMA page 3");
    assert!(flags.writable(), "VMA page 3 lost write permission");
    unsafe { (*as_).check_vmas() };

    unsafe { (*as_).mprotect(base, 4 * PAGE_SIZE, RW) }
        .expect("user: VMA mprotect merge");
    unsafe { (*as_).check_vmas() };

    assert_eq!(
        unsafe { (*as_).mprotect(base, PAGE_SIZE, RW | (1 << 2)) },
        Err(MmapError::Invalid),
        "user: mprotect accepted W|X"
    );
    assert_eq!(
        unsafe { (*as_).mprotect(base, 5 * PAGE_SIZE, RO) },
        Err(MmapError::NotMapped),
        "user: mprotect accepted an unmapped tail"
    );
    assert_eq!(
        unsafe { (*as_).mprotect(base + 1, PAGE_SIZE, RO) },
        Err(MmapError::Invalid),
        "user: mprotect accepted an unaligned address"
    );

    unsafe { (*as_).mprotect(base + PAGE_SIZE, 2 * PAGE_SIZE, RO) }
        .expect("user: VMA fork mprotect");
    mm::set_verify_fork_copy(true);
    let child = unsafe { (*as_).fork_copy() }.expect("user: VMA fork copy");
    unsafe { (*child).check_vmas() };
    unsafe { AddressSpace::destroy(child) };
    mm::set_verify_fork_copy(false);

    unsafe { (*as_).munmap(base + PAGE_SIZE, PAGE_SIZE) }
        .expect("user: VMA partial munmap");
    let reuse = unsafe { (*as_).mmap(PAGE_SIZE, RW) }.expect("user: VMA gap reuse");
    assert_eq!(reuse, base + PAGE_SIZE, "VMA first-fit did not reuse the hole");
    unsafe { (*as_).check_vmas() };
    unsafe { (*as_).munmap(base, 4 * PAGE_SIZE) }.expect("user: VMA cleanup");
    unsafe { AddressSpace::destroy(as_) };
    assert_eq!(frames::stats(), before, "user: VMA test leaked frames");

    // Fill the fixed table with alternating permissions so adjacent VMAs
    // cannot coalesce, then verify that one more mapping rolls back cleanly.
    let as_ = AddressSpace::new().expect("user: VMA full address space");
    let base = unsafe { (*as_).mmap(PAGE_SIZE, RW) }.expect("user: VMA first page");
    let mut i = 1;
    while i < mm::MAX_VMAS {
        let prot = if i % 2 == 0 { RW } else { RO };
        unsafe { (*as_).mmap(PAGE_SIZE, prot) }.expect("user: VMA fill");
        i += 1;
    }
    unsafe { (*as_).check_vmas() };
    let full = frames::stats();
    assert_eq!(
        unsafe { (*as_).mmap(PAGE_SIZE, RW) },
        Err(MmapError::NoSpace),
        "user: VMA table did not reject the extra region"
    );
    assert_eq!(
        frames::stats(),
        full,
        "user: failed VMA insert leaked frames"
    );
    unsafe { (*as_).munmap(base, mm::MAX_VMAS * PAGE_SIZE) }
        .expect("user: VMA full cleanup");
    unsafe { AddressSpace::destroy(as_) };
    assert_eq!(frames::stats(), before, "user: VMA full test leaked frames");
    crate::println!("[user] VMA: mprotect split/merge, fork, reuse and full-table rollback");
}

/// Remote hart holding an mm while the local hart unmaps its last page.
extern "C" fn delayed_reclaim_worker(_arg: usize) {
    P2_READY.store(true, Ordering::Release);
    while !P2_EXIT.load(Ordering::Acquire) {
        sched::yield_now();
    }
    task_exit();
}

/// An empty L0/L1 subtree cannot be freed while a remote hart has the mm
/// loaded; the last switch-out must reclaim it.
fn delayed_reclaim_test() {
    let before = frames::stats();
    let as_ = AddressSpace::new().expect("user: delayed-reclaim address space");
    let root_stats = frames::stats();
    let page = unsafe { (*as_).mmap(PAGE_SIZE, 1 << 1) }.expect("user: delayed-reclaim mmap");
    let mapped = frames::stats();
    assert_eq!(
        mapped.1,
        root_stats.1 + 3,
        "user: expected L1+L0+leaf allocation"
    );

    unsafe { (*as_).retain() };
    P2_READY.store(false, Ordering::Relaxed);
    P2_EXIT.store(false, Ordering::Relaxed);
    let worker = sched::spawn_with_mm_pinned(
        1,
        "p2-reclaim",
        delayed_reclaim_worker,
        0,
        PRIO_MED,
        as_,
    );
    while !P2_READY.load(Ordering::Acquire) {
        sched::yield_now();
    }
    let spawned = frames::stats();

    unsafe { (*as_).munmap(page, PAGE_SIZE) }.expect("user: delayed-reclaim munmap");
    let after_unmap = frames::stats();
    assert_eq!(
        after_unmap.1,
        spawned.1 - 1,
        "user: leaf frame was not freed while L0/L1 were retained"
    );

    P2_EXIT.store(true, Ordering::Release);
    while !unsafe { (*worker).reaped.load(Ordering::Acquire) } {
        sched::yield_now();
    }
    // `reaped` is published before finish_task_switch frees the worker
    // stack, so wait for both the stack and the deferred page tables.
    while frames::stats() != root_stats {
        sched::yield_now();
    }

    sched::task_release(worker);
    assert!(unsafe { AddressSpace::release(as_) });
    unsafe { AddressSpace::destroy(as_) };
    assert_eq!(frames::stats(), before, "user: delayed-reclaim test leaked frames");
    crate::println!("[user] delayed reclaim: last remote switch-out freed L0/L1");
}

/// Check that unmapping the last page of a subtree releases its L0/L1 tables.
fn page_table_reclaim_test() {
    let before = frames::stats();
    let as_ = AddressSpace::new().expect("user: load reclaim address space");
    let after_new = frames::stats();

    let va = unsafe { (*as_).mmap(PAGE_SIZE, 1 << 1) }.expect("user: reclaim mmap");
    assert_eq!(va, mm::USER_MMAP_BASE);
    unsafe { (*as_).munmap(va, PAGE_SIZE) }.expect("user: reclaim munmap");
    assert_eq!(
        frames::stats(),
        after_new,
        "user: empty page-table subtree was not reclaimed"
    );

    unsafe { AddressSpace::destroy(as_) };
    assert_eq!(
        frames::stats(),
        before,
        "user: reclaim test leaked frames"
    );
    crate::println!("[user] page-table reclaim: empty L0/L1 subtree released");
}

/// Force a partial `mmap` failure and check that the pages installed before
/// the error are unmapped, shot down and freed.
fn mmap_rollback_test() {
    let before = frames::stats();
    let as_ = load_image(USER_ELF).expect("user: load rollback image");
    let blocker = frames::alloc_frame().expect("user: rollback blocker");
    unsafe {
        (*as_)
            .map(
                mm::USER_MMAP_BASE + PAGE_SIZE,
                blocker.address(),
                PteFlags::user_rw(),
            )
            .expect("user: map rollback blocker");
    }

    let requests_before = crate::paging::shootdown_requests();
    let result = unsafe { (*as_).mmap(2 * PAGE_SIZE, 1 << 1) };
    assert_eq!(
        result,
        Err(MmapError::AddressInUse),
        "user: mmap rollback did not hit the blocking page"
    );
    assert!(
        unsafe { (*as_).translate(mm::USER_MMAP_BASE) }.is_none(),
        "user: failed mmap left its first page mapped"
    );
    assert!(
        unsafe { (*as_).translate(mm::USER_MMAP_BASE + PAGE_SIZE) }.is_some(),
        "user: failed mmap removed the blocking page"
    );
    let requests = crate::paging::shootdown_requests() - requests_before;
    assert_eq!(
        requests, 1,
        "user: failed mmap did not shoot down its partial range"
    );

    unsafe { AddressSpace::destroy(as_) };
    assert_eq!(
        frames::stats(),
        before,
        "user: mmap rollback leaked frames"
    );
    crate::println!("[user] mmap rollback: partial mapping shot down and freed");
}

fn format_dec(mut value: u64, buf: &mut [u8; 20]) -> usize {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    let len = buf.len() - i;
    buf.copy_within(i.., 0);
    len
}

/// Run the randomized syscall fuzzer once and verify that its address spaces
/// and frames are fully reclaimed.
pub fn run_fuzz(seed: u64, iters: usize) -> isize {
    let before = frames::stats();
    let reaped_before = mm::reaped_count();
    USER_DONE.store(0, Ordering::Release);
    USER_FAULTS.store(0, Ordering::Release);
    USER_EXIT_CODE.store(usize::MAX, Ordering::Release);

    let as_ = load_image(USER_ELF).expect("user: load fuzz image");
    let mut seed_buf = [0u8; 20];
    let seed_len = format_dec(seed, &mut seed_buf);
    let mut iter_buf = [0u8; 20];
    let iter_len = format_dec(iters as u64, &mut iter_buf);
    crate::println!("[user] fuzz: seed={seed} iters={iters}");
    let task = spawn_user_argv_pinned(
        1,
        "user-fuzz",
        as_,
        &[
            b"/bin/canq-user",
            b"6",
            &seed_buf[..seed_len],
            &iter_buf[..iter_len],
        ],
        &[],
        PRIO_MED,
    );
    while !unsafe { (*task).reaped.load(Ordering::Acquire) } {
        sched::yield_now();
    }
    sched::task_release(task);
    // The fuzzer forks four children.  Each child's address space and stack
    // are released by finish_task_switch on its own hart, so wait for all
    // five mms before comparing frame accounting.
    while mm::reaped_count() < reaped_before + 5 {
        sched::yield_now();
    }

    if USER_FAULTS.load(Ordering::Acquire) != 0 {
        return 1;
    }
    let exit = USER_EXIT_CODE.load(Ordering::Acquire) as isize;
    if exit != 0 {
        return exit;
    }
    assert_eq!(
        frames::stats(),
        before,
        "user: syscall fuzz leaked frames"
    );
    crate::paging::check_idle_slots();
    0
}

/// Single-hart VF2 bring-up: run the normal embedded user image on CPU 0.
pub fn run_vf2_smoke() -> isize {
    USER_DONE.store(0, Ordering::Release);
    USER_FAULTS.store(0, Ordering::Release);
    USER_EXIT_CODE.store(usize::MAX, Ordering::Release);
    let as_ = load_image(USER_ELF).expect("user: load VF2 smoke image");
    crate::println!("[user] VF2: starting single-hart U-mode test");
    let task = spawn_user_on_pinned(0, "user-vf2", as_, MODE_NORMAL, PRIO_MED);
    while !unsafe { (*task).reaped.load(Ordering::Acquire) } {
        sched::yield_now();
    }
    let exit = USER_EXIT_CODE.load(Ordering::Acquire) as isize;
    crate::println!(
        "[user] VF2: U-mode exit={exit} faults={} ecalls={}",
        USER_FAULTS.load(Ordering::Acquire),
        USER_ECALLS.load(Ordering::Acquire)
    );
    sched::task_release(task);
    exit
}

/// Start the framebuffer/input test and wait for it to exit.
pub fn run_gfx() -> isize {
    let as_ = load_image(USER_ELF).expect("user: load gfx image");
    crate::println!("[user] gfx: starting framebuffer test");
    let task = spawn_user_on_pinned(1, "user-gfx", as_, MODE_GFX, PRIO_MED);
    while !unsafe { (*task).reaped.load(Ordering::Acquire) } {
        sched::yield_now();
    }
    sched::task_release(task);
    USER_EXIT_CODE.load(Ordering::Acquire) as isize
}

/// Start `/sbin/init` and wait for it to exit.  Returns the low 8 bits of the
/// init process's exit status.
pub fn run_init() -> isize {
    let image = crate::fs::lookup(b"sbin/init").unwrap_or(USER_ELF);
    let as_ = load_image(image).expect("user: load /sbin/init");
    crate::println!("[user] init: starting /sbin/init");
    let task = spawn_user_argv_pinned(
        INIT_CPU,
        "init",
        as_,
        &[b"/sbin/init"],
        &[
            b"PATH=/bin",
            b"HOME=/",
            b"TERM=dumb",
        ],
        PRIO_MED,
    );
    crate::tty::set_fg_pgrp(crate::proc::pgid(unsafe { (*task).tgid.load(Ordering::Acquire) }));
    while !unsafe { (*task).reaped.load(Ordering::Acquire) } {
        sched::yield_now();
    }
    sched::task_release(task);
    USER_EXIT_CODE.load(Ordering::Acquire) as isize
}

/// Start the externally supplied interactive shell and wait for it to exit.
pub fn run_shell() {
    assert!(
        crate::fs::lookup(b"bin/sh").is_some(),
        "shell requested but /bin/sh is missing"
    );
    let as_ = load_image(USER_ELF).expect("user: load interactive shell launcher");
    crate::println!("[user] shell: interactive shell ready");
    let shell = spawn_user_on_pinned(
        SHELL_CPU,
        "user-shell-interactive",
        as_,
        MODE_SHELL_INTERACTIVE,
        PRIO_MED,
    );
    crate::tty::set_fg_pgrp(crate::proc::pgid(unsafe { (*shell).tgid.load(Ordering::Acquire) }));
    // Forks and execs inside the shell also reap address spaces, so wait for
    // this specific task rather than for a global reap count.
    while !unsafe { (*shell).reaped.load(Ordering::Acquire) } {
        sched::yield_now();
    }
    sched::task_release(shell);
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: interactive /bin/sh exited with a failure code"
    );
    crate::println!("[user] shell: interactive /bin/sh exited cleanly");
}

pub fn run_tests() {
    assert!(MAX_CPUS >= 3, "user tests need at least three harts");
    fork_copy_fault_test();
    fork_copy_stress_test();
    vma_test();
    delayed_reclaim_test();
    page_table_reclaim_test();
    overlapping_munmap_test();
    mmap_rollback_test();
    let baseline = frames::stats();
    let task_size = core::mem::size_of::<Task>();
    let task_align = core::mem::align_of::<Task>();
    let task_baseline = crate::slab_kernel::in_use_for(task_size, task_align);
    crate::println!(
        "[user] embedded user ELF: {} bytes; testing U-mode on CPUs 1 and 2",
        USER_ELF.len()
    );

    // ---- normal user program ----
    let as1 = load_image(USER_ELF).expect("user: load normal image");
    spawn_user_on(1, "user-normal", as1, MODE_NORMAL, PRIO_MED);
    wait_for_user(1);
    let exit = USER_EXIT_CODE.load(Ordering::Acquire);
    assert_eq!(exit, 0, "user: normal program exit code {exit}");
    assert_eq!(USER_FAULTS.load(Ordering::Acquire), 0, "user: normal fault");
    let ecalls = USER_ECALLS.load(Ordering::Acquire);
    assert!(ecalls >= 6, "user: expected several syscalls, got {ecalls}");
    crate::println!("[user] normal program exited 0 after {ecalls} syscalls");

    // ---- user page fault ----
    let as2 = load_image(USER_ELF).expect("user: load fault image");
    spawn_user_on(2, "user-fault", as2, MODE_FAULT, PRIO_MED);
    wait_for_user(2);
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        1,
        "user: expected exactly one fault"
    );
    assert_eq!(
        LAST_FAULT_STVAL.load(Ordering::Acquire),
        0x8000_0000,
        "user: wrong fault address"
    );
    crate::println!("[user] kernel-memory store from U-mode trapped and killed the task");

    // ---- per-mm TLB shootdown ----
    let as3 = load_image(USER_ELF).expect("user: load TLB image");
    // The task owns one reference; keep another while test-main probes the
    // address space, so it cannot be destroyed under us when the task faults.
    unsafe { (*as3).retain() };
    let scratch = frames::alloc_frame().expect("user: scratch frame");
    unsafe {
        (scratch.address() as *mut u64).write_volatile(SCRATCH_MAGIC);
        (*as3)
            .map(mm::USER_SCRATCH_VA, scratch.address(), PteFlags::user_rw())
            .expect("user: map scratch");
        (*as3)
            .add_region(mm::USER_SCRATCH_VA, 1, PteFlags::user_rw())
            .expect("user: register scratch VMA");
    }
    TLB_TOUCHED.store(false, Ordering::Release);
    spawn_user_on(1, "user-tlb", as3, MODE_TLB, PRIO_MED);
    while !TLB_TOUCHED.load(Ordering::Acquire) {
        if USER_DONE.load(Ordering::Acquire) >= 3 {
            panic!("user: TLB task exited before touching the scratch page");
        }
        sched::yield_now();
    }

    let old = unsafe { (*as3).unmap(mm::USER_SCRATCH_VA) }.expect("user: unmap scratch");
    assert_eq!(pte_pa(old), scratch.address());
    frames::free_frame(scratch).expect("user: free scratch frame");
    crate::println!("[paging] per-mm TLB shootdown ok (ASID {})", unsafe {
        (*as3).asid()
    });
    if unsafe { AddressSpace::release(as3) } {
        unsafe { AddressSpace::destroy(as3) };
        mm::note_reaped();
    }

    wait_for_user(3);
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        2,
        "user: TLB test did not fault after unmap"
    );
    assert_eq!(
        LAST_FAULT_STVAL.load(Ordering::Acquire),
        mm::USER_SCRATCH_VA,
        "user: TLB test faulted at the wrong address"
    );
    crate::println!("[user] TLB test faulted only after the shootdown");

    // ---- runtime mmap/munmap ----
    let requests_before = crate::paging::shootdown_requests();
    let as4 = load_image(USER_ELF).expect("user: load mmap image");
    spawn_user_on(2, "user-mmap", as4, MODE_MMAP, PRIO_MED);
    wait_for_user(4);
    let mmap_requests = crate::paging::shootdown_requests() - requests_before;
    assert!(
        mmap_requests <= 2,
        "user: 8+4 page munmap used {mmap_requests} shootdown requests"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        3,
        "user: mmap test did not fault after munmap"
    );
    let mmap_va = LAST_MMAP_VA.load(Ordering::Acquire);
    assert!(
        mmap_va >= mm::USER_MMAP_BASE,
        "user: mmap returned {mmap_va:#x}, below the mmap window"
    );
    assert_eq!(
        LAST_FAULT_STVAL.load(Ordering::Acquire),
        mmap_va,
        "user: mmap test faulted at the wrong address"
    );
    crate::println!(
        "[user] mmap/munmap test: mapped 8 pages, reused 4 after munmap, faulted at {mmap_va:#x} ({mmap_requests} shootdown requests)"
    );

    // ---- shared address space / threads ----
    let as5 = load_image(USER_ELF).expect("user: load thread image");
    spawn_user_on(1, "user-thread", as5, MODE_THREAD, PRIO_MED);
    wait_for_user(5);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        7,
        "user: thread test did not finish all three tasks"
    );
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: thread test exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        4,
        "user: thread helper did not fault after the main thread's munmap"
    );
    let shared_va = LAST_MMAP_VA.load(Ordering::Acquire);
    assert!(
        shared_va >= mm::USER_MMAP_BASE,
        "user: thread shared page is outside the mmap window"
    );
    assert_eq!(
        LAST_FAULT_STVAL.load(Ordering::Acquire),
        shared_va,
        "user: thread helper faulted at the wrong address"
    );
    crate::println!(
        "[user] thread test: shared mm survived a thread exit; concurrent munmap shot down the remote helper at {shared_va:#x}"
    );

    // ---- fork/wait/exit status ----
    mm::set_verify_fork_copy(true);
    let as6 = load_image(USER_ELF).expect("user: load fork image");
    spawn_user_on(1, "user-fork", as6, MODE_FORK, PRIO_MED);
    // The child and parent own separate address spaces, so this phase reaps
    // two mms.
    wait_for_user(7);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        9,
        "user: fork test did not finish both tasks"
    );
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: fork test exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        4,
        "user: fork test faulted"
    );
    mm::set_verify_fork_copy(false);
    crate::println!("[user] fork/wait test: child status 42, private address space");

    // ---- deterministic syscall fuzz: 10k seeded operations ----
    let reaped_before = mm::reaped_count();
    let as7 = load_image(USER_ELF).expect("user: load fuzz image");
    spawn_user_on(2, "user-fuzz", as7, MODE_FUZZ, PRIO_MED);
    // The fuzzer performs four fork/wait rounds, so five address spaces are
    // reaped: the parent plus four children.
    wait_for_user(reaped_before + 5);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        14,
        "user: fuzz test did not finish the parent and four children"
    );
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: fuzz test exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        4,
        "user: fuzz test faulted"
    );
    crate::paging::check_idle_slots();
    crate::println!("[user] syscall fuzz: 10k operations, parent and four children reaped");

    // ---- mprotect: legal changes and actual write protection ----
    let reaped_before = mm::reaped_count();
    let as8 = load_image(USER_ELF).expect("user: load mprotect image");
    spawn_user_on(1, "user-mprotect", as8, MODE_MPROTECT, PRIO_MED);
    wait_for_user(reaped_before + 1);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        15,
        "user: mprotect test did not finish"
    );
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: mprotect test exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        4,
        "user: mprotect test faulted"
    );

    let reaped_before = mm::reaped_count();
    let as9 = load_image(USER_ELF).expect("user: load mprotect fault image");
    spawn_user_on(2, "user-mprotect-fault", as9, MODE_MPROTECT_FAULT, PRIO_MED);
    wait_for_user(reaped_before + 1);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        16,
        "user: mprotect fault test did not finish"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        5,
        "user: mprotect read-only page did not fault on write"
    );
    assert_eq!(
        LAST_FAULT_STVAL.load(Ordering::Acquire),
        LAST_MMAP_VA.load(Ordering::Acquire),
        "user: mprotect faulted at the wrong address"
    );
    crate::println!("[user] mprotect: split/merge validated, read-only write trapped");

    // ---- waitpid: status pointer, EFAULT, ECHILD ----
    let reaped_before = mm::reaped_count();
    let as10 = load_image(USER_ELF).expect("user: load waitpid image");
    spawn_user_on(1, "user-waitpid", as10, MODE_WAITPID, PRIO_MED);
    wait_for_user(reaped_before + 3);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        19,
        "user: waitpid test did not finish parent and two children"
    );
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: waitpid test exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        5,
        "user: waitpid test faulted"
    );
    crate::println!("[user] waitpid: pid, status pointer, EFAULT and ECHILD passed");

    // ---- orphan reparenting: parent exits before its sleeping child ----
    let reaped_before = mm::reaped_count();
    let as11 = load_image(USER_ELF).expect("user: load orphan image");
    spawn_user_on(2, "user-orphan", as11, MODE_ORPHAN, PRIO_MED);
    wait_for_user(reaped_before + 2);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        21,
        "user: orphan test did not finish parent and child"
    );
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        42,
        "user: orphan child exit status was lost"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        5,
        "user: orphan test faulted"
    );
    while sched::orphan_count() != 0 {
        crate::timer::sleep_ms(10);
    }
    crate::println!("[user] orphan reparenting: child ran and was reaped by the kernel");

    // ---- execve: replace the current process image ----
    let reaped_before = mm::reaped_count();
    let as12 = load_image(USER_ELF).expect("user: load exec image");
    spawn_user_on(1, "user-exec", as12, MODE_EXEC, PRIO_MED);
    // The old mm is destroyed during exec and the new one when the replaced
    // process exits.
    wait_for_user(reaped_before + 2);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        22,
        "user: exec test did not finish the replaced process"
    );
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: exec test exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        5,
        "user: exec test faulted"
    );
    crate::println!("[user] execve: process image replaced and reaped");

    // ---- static musl hello: Linux ABI startup and TLS ----
    let reaped_before = mm::reaped_count();
    let as_musl = load_image(USER_ELF).expect("user: load musl launcher image");
    spawn_user_on(2, "user-musl", as_musl, MODE_MUSL, PRIO_MED);
    // The launcher mm is replaced by exec; the musl mm is reaped on exit.
    wait_for_user(reaped_before + 2);
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: static musl hello exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        5,
        "user: static musl hello faulted"
    );
    crate::println!("[user] musl: static hello exited cleanly");

    // ---- dynamically linked musl hello: interpreter and ET_DYN ----
    let reaped_before = mm::reaped_count();
    let as_dyn = load_image(USER_ELF).expect("user: load dynamic musl launcher");
    spawn_user_on(2, "user-musl-dyn", as_dyn, MODE_MUSL_DYN, PRIO_MED);
    wait_for_user(reaped_before + 2);
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: dynamic musl hello exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        5,
        "user: dynamic musl hello faulted"
    );
    crate::println!("[user] musl-dyn: ET_DYN interpreter exited cleanly");

    // ---- dynamic shared library: ld.so maps a second file-backed DSO ----
    let reaped_before = mm::reaped_count();
    let as_sh = load_image(USER_ELF).expect("user: load shared-lib launcher");
    spawn_user_on(1, "user-musl-shared", as_sh, MODE_MUSL_SHARED, PRIO_MED);
    wait_for_user(reaped_before + 2);
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: shared-library hello exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        5,
        "user: shared-library hello faulted"
    );
    crate::println!("[user] musl-shared: libfoo.so mapped and called");

    // ---- FPU state across task switches: two tasks alternate on CPU 1 ----
    let reaped_before = mm::reaped_count();
    let as_f1 = load_image(USER_ELF).expect("user: load FPU image 1");
    let as_f2 = load_image(USER_ELF).expect("user: load FPU image 2");
    spawn_user_on(1, "user-fpu-a", as_f1, MODE_FPU, PRIO_MED);
    spawn_user_on(1, "user-fpu-b", as_f2, MODE_FPU, PRIO_MED);
    wait_for_user(reaped_before + 2);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        27,
        "user: FPU test did not finish both tasks"
    );
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: FPU test exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        5,
        "user: FPU test faulted"
    );
    crate::println!("[user] FPU: state survived two tasks sharing CPU 1");

    // ---- initramfs file descriptors: open/read/lseek/close ----
    let reaped_before = mm::reaped_count();
    let as_fs = load_image(USER_ELF).expect("user: load fs image");
    spawn_user_on(2, "user-fs", as_fs, MODE_FS, PRIO_MED);
    wait_for_user(reaped_before + 1);
    assert_eq!(
        USER_DONE.load(Ordering::Acquire),
        28,
        "user: fs test did not finish"
    );
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: fs test exited with a failure code"
    );
    assert_eq!(
        USER_FAULTS.load(Ordering::Acquire),
        5,
        "user: fs test faulted"
    );
    crate::println!("[user] fs: initramfs open/read/lseek/close passed");

    // ---- /persist create/write/read/truncate ----
    let reaped_before = mm::reaped_count();
    let as_persist = load_image(USER_ELF).expect("user: load persist image");
    spawn_user_on(2, "user-persist", as_persist, MODE_PERSIST, PRIO_MED);
    wait_for_user(reaped_before + 1);
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: persist test failed"
    );
    crate::println!("[user] persist: create/write/read passed");

    // ---- optional real Clang smoke test (external initramfs) ----
    if crate::fs::lookup(b"bin/clang").is_some() {
        let reaped_before = mm::reaped_count();
        let as_clang = load_image(USER_ELF).expect("user: load clang launcher");
        spawn_user_on(2, "user-clang", as_clang, MODE_CLANG, PRIO_MED);
        wait_for_user(reaped_before + 2);
        assert_eq!(
            USER_EXIT_CODE.load(Ordering::Acquire),
            0,
            "user: clang --version exited with a failure code"
        );
        assert_eq!(
            USER_FAULTS.load(Ordering::Acquire),
            5,
            "user: clang --version faulted"
        );
        crate::println!("[user] clang: --version exited cleanly");

        let reaped_before = mm::reaped_count();
        let as_compile = load_image(USER_ELF).expect("user: load clang compile launcher");
        spawn_user_on(
            1,
            "user-clang-compile",
            as_compile,
            MODE_CLANG_COMPILE,
            PRIO_MED,
        );
        wait_for_user(reaped_before + 2);
        assert_eq!(
            USER_EXIT_CODE.load(Ordering::Acquire),
            0,
            "user: clang -c exited with a failure code"
        );
        assert_eq!(
            USER_FAULTS.load(Ordering::Acquire),
            5,
            "user: clang -c faulted"
        );
        let index = crate::tmpfs::open(b"tmp/hello.o", 0).expect("clang object missing");
        let len = crate::tmpfs::len(index).expect("clang object length");
        assert!(len > 4, "clang object is too short");
        let mut magic = [0u8; 4];
        crate::tmpfs::read(index, 0, &mut magic).expect("read clang object");
        assert_eq!(&magic, b"\x7fELF", "clang object has no ELF magic");
        crate::println!("[user] clang: -c wrote a {len}-byte ELF object");

        // ---- link the object with ld.lld from the same initramfs ----
        let reaped_before = mm::reaped_count();
        let as_link = load_image(USER_ELF).expect("user: load clang link launcher");
        spawn_user_on(2, "user-clang-link", as_link, MODE_CLANG_LINK, PRIO_MED);
        wait_for_user(reaped_before + 2);
        assert_eq!(
            USER_EXIT_CODE.load(Ordering::Acquire),
            0,
            "user: ld.lld exited with a failure code"
        );
        assert_eq!(
            USER_FAULTS.load(Ordering::Acquire),
            5,
            "user: ld.lld faulted"
        );
        let index = crate::tmpfs::open(b"tmp/hello", 0).expect("hello binary missing");
        let len = crate::tmpfs::len(index).expect("hello binary length");
        assert!(len > 4, "hello binary is too short");
        let mut magic = [0u8; 4];
        crate::tmpfs::read(index, 0, &mut magic).expect("read hello binary");
        assert_eq!(&magic, b"\x7fELF", "hello binary has no ELF magic");
        crate::println!("[user] clang: ld.lld wrote a {len}-byte executable");

        // ---- exec the freshly linked executable from tmpfs ----
        let reaped_before = mm::reaped_count();
        let as_run = load_image(USER_ELF).expect("user: load hello launcher");
        spawn_user_on(1, "user-clang-run", as_run, MODE_CLANG_RUN, PRIO_MED);
        wait_for_user(reaped_before + 2);
        assert_eq!(
            USER_EXIT_CODE.load(Ordering::Acquire),
            0,
            "user: hello_world exited with a failure code"
        );
        assert_eq!(
            USER_FAULTS.load(Ordering::Acquire),
            5,
            "user: hello_world faulted"
        );
        crate::println!("[user] clang: hello_world ran from tmpfs");
    }

    // ---- optional BusyBox /bin/sh smoke test (external initramfs) ----
    if crate::fs::lookup(b"bin/sh").is_some() {
        let reaped_before = mm::reaped_count();
        let as_shell = load_image(USER_ELF).expect("user: load shell launcher");
        spawn_user_on(2, "user-shell", as_shell, MODE_SHELL, PRIO_MED);
        wait_for_user(reaped_before + 2);
        assert_eq!(
            USER_EXIT_CODE.load(Ordering::Acquire),
            0,
            "user: /bin/sh exited with a failure code"
        );
        assert_eq!(
            USER_FAULTS.load(Ordering::Acquire),
            5,
            "user: /bin/sh faulted"
        );
        crate::println!("[user] shell: non-interactive /bin/sh exited cleanly");
    }

    // ---- Linux CLONE_THREAD and futex ----
    let reaped_before = mm::reaped_count();
    let as_thread = load_image(USER_ELF).expect("user: load linux thread image");
    spawn_user_on(
        1,
        "user-linux-thread",
        as_thread,
        MODE_LINUX_THREAD,
        PRIO_MED,
    );
    wait_for_user(reaped_before + 1);
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: linux thread/futex test failed"
    );
    crate::println!("[user] linux thread/futex: passed");

    // ---- POSIX IPC/event layer ----
    let reaped_before = mm::reaped_count();
    let as_ipc = load_image(USER_ELF).expect("user: load ipc image");
    spawn_user_on(1, "user-ipc", as_ipc, MODE_IPC, PRIO_MED);
    // The shared-PI phase forks one child, so this phase reaps two address
    // spaces.  clone()d threads share the parent's mm and do not add one.
    wait_for_user(reaped_before + 2);
    assert_eq!(
        USER_EXIT_CODE.load(Ordering::Acquire),
        0,
        "user: ipc test failed"
    );
    crate::println!("[user] ipc: sockets/eventfd/timerfd/epoll passed");

    let after = frames::stats();
    assert_eq!(after, baseline, "user: frame accounting drifted");
    // User tasks are reaped asynchronously after their mms; wait for the
    // deferred Task frees and verify the slab returns to its baseline.
    let mut spins = 0;
    while crate::slab_kernel::in_use_for(task_size, task_align) > task_baseline {
        sched::yield_now();
        spins += 1;
        assert!(spins < 1_000_000, "user: Task struct reclamation stalled");
    }
    crate::println!(
        "[user] all user-mode tests passed; frames free={} allocated={} reserved={} tasks={}",
        after.0,
        after.1,
        after.2,
        crate::slab_kernel::in_use_for(task_size, task_align)
    );
}
