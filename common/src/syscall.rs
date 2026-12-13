//! Shared Linux syscall ABI vocabulary.
//!
//! Syscall *numbers* differ between the RISC-V generic ABI and the x86_64
//! legacy ABI, but the error values, open flags, `fcntl` commands, `lseek`
//! whence values and descriptor flags are the same.  Policy code uses these
//! definitions instead of carrying another copy of the magic numbers.

pub type Errno = i32;

pub const EPERM: Errno = 1;
pub const ENOENT: Errno = 2;
pub const ESRCH: Errno = 3;
pub const EINTR: Errno = 4;
pub const EIO: Errno = 5;
pub const ENXIO: Errno = 6;
pub const E2BIG: Errno = 7;
pub const ENOEXEC: Errno = 8;
pub const EBADF: Errno = 9;
pub const ECHILD: Errno = 10;
pub const EAGAIN: Errno = 11;
pub const ENOMEM: Errno = 12;
pub const EACCES: Errno = 13;
pub const EFAULT: Errno = 14;
pub const EBUSY: Errno = 16;
pub const EEXIST: Errno = 17;
pub const EXDEV: Errno = 18;
pub const ENODEV: Errno = 19;
pub const ENOTDIR: Errno = 20;
pub const EISDIR: Errno = 21;
pub const EINVAL: Errno = 22;
pub const ENFILE: Errno = 23;
pub const EMFILE: Errno = 24;
pub const ENOTTY: Errno = 25;
pub const ENOSPC: Errno = 28;
pub const ESPIPE: Errno = 29;
pub const EROFS: Errno = 30;
pub const EPIPE: Errno = 32;
pub const ERANGE: Errno = 34;
pub const EDEADLK: Errno = 35;
pub const ENAMETOOLONG: Errno = 36;
pub const ENOSYS: Errno = 38;
pub const ENOTEMPTY: Errno = 39;
pub const ELOOP: Errno = 40;
pub const ENOTSOCK: Errno = 88;
pub const EMSGSIZE: Errno = 90;
pub const EOPNOTSUPP: Errno = 95;
pub const EAFNOSUPPORT: Errno = 97;
pub const EADDRINUSE: Errno = 98;
pub const EADDRNOTAVAIL: Errno = 99;
pub const ECONNREFUSED: Errno = 111;
pub const ETIMEDOUT: Errno = 110;
pub const EALREADY: Errno = 114;
pub const EINPROGRESS: Errno = 115;
pub const EOWNERDEAD: Errno = 130;

/// Linux `AT_FDCWD`; the native syscall ABI passes it as a signed `-100`.
pub const AT_FDCWD: i32 = -100;
pub const AT_REMOVEDIR: u32 = 0x200;
pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
pub const AT_EACCESS: u32 = 0x200;
pub const AT_EMPTY_PATH: u32 = 0x1000;

pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_ACCMODE: u32 = 3;
pub const O_CREAT: u32 = 0x40;
pub const O_EXCL: u32 = 0x80;
pub const O_NOCTTY: u32 = 0x100;
pub const O_TRUNC: u32 = 0x200;
pub const O_APPEND: u32 = 0x400;
pub const O_NONBLOCK: u32 = 0x800;
pub const O_DSYNC: u32 = 0x1000;
pub const O_LARGEFILE: u32 = 0x8000;
pub const O_DIRECTORY: u32 = 0x1_0000;
pub const O_NOFOLLOW: u32 = 0x2_0000;
pub const O_CLOEXEC: u32 = 0x8_0000;
pub const O_SYNC: u32 = 0x101000;
pub const O_PATH: u32 = 0x20_0000;

/// Returns the access mode when the two low flag bits are valid.
pub const fn access_mode(flags: u32) -> Option<u32> {
    match flags & O_ACCMODE {
        O_RDONLY => Some(O_RDONLY),
        O_WRONLY => Some(O_WRONLY),
        O_RDWR => Some(O_RDWR),
        _ => None,
    }
}

pub const fn is_readable(flags: u32) -> bool {
    match access_mode(flags) {
        Some(O_RDONLY) | Some(O_RDWR) => true,
        _ => false,
    }
}

pub const fn is_writable(flags: u32) -> bool {
    match access_mode(flags) {
        Some(O_WRONLY) | Some(O_RDWR) => true,
        _ => false,
    }
}

pub const F_DUPFD: u32 = 0;
pub const F_GETFD: u32 = 1;
pub const F_SETFD: u32 = 2;
pub const F_GETFL: u32 = 3;
pub const F_SETFL: u32 = 4;
pub const F_GETLK: u32 = 5;
pub const F_SETLK: u32 = 6;
pub const F_SETLKW: u32 = 7;
pub const F_SETOWN: u32 = 8;
pub const F_GETOWN: u32 = 9;
pub const F_GETSIG: u32 = 10;
pub const F_SETSIG: u32 = 11;
pub const F_DUPFD_CLOEXEC: u32 = 1030;
pub const F_ADD_SEALS: u32 = 1033;
pub const F_GET_SEALS: u32 = 1034;
pub const FD_CLOEXEC: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FcntlCmd {
    DupFd,
    DupFdCloexec,
    GetFd,
    SetFd,
    GetFl,
    SetFl,
    GetLk,
    SetLk,
    SetLkW,
    SetOwn,
    GetOwn,
    GetSig,
    SetSig,
    AddSeals,
    GetSeals,
    Unknown,
}

impl FcntlCmd {
    pub const fn decode(cmd: u32) -> Self {
        match cmd {
            F_DUPFD => Self::DupFd,
            F_DUPFD_CLOEXEC => Self::DupFdCloexec,
            F_GETFD => Self::GetFd,
            F_SETFD => Self::SetFd,
            F_GETFL => Self::GetFl,
            F_SETFL => Self::SetFl,
            F_GETLK => Self::GetLk,
            F_SETLK => Self::SetLk,
            F_SETLKW => Self::SetLkW,
            F_SETOWN => Self::SetOwn,
            F_GETOWN => Self::GetOwn,
            F_GETSIG => Self::GetSig,
            F_SETSIG => Self::SetSig,
            F_ADD_SEALS => Self::AddSeals,
            F_GET_SEALS => Self::GetSeals,
            _ => Self::Unknown,
        }
    }
}

pub const fn fcntl_getfd(cloexec: bool) -> i64 {
    cloexec as i64
}

pub const fn fcntl_setfd(arg: u32) -> bool {
    arg & FD_CLOEXEC != 0
}

/// Linux reports `O_RDWR` plus the status flags the kernel understands.
pub const fn fcntl_getfl(nonblock: bool) -> u32 {
    O_RDWR | if nonblock { O_NONBLOCK } else { 0 }
}

pub const fn fcntl_setfl(current: u32, arg: u32) -> u32 {
    (current & !O_NONBLOCK) | (arg & O_NONBLOCK)
}

/// `dup3` accepts only `O_CLOEXEC`, and the two descriptors must differ.
pub const fn dup3_flags_valid(old: u64, new: u64, flags: u32) -> bool {
    old != new && flags & !O_CLOEXEC == 0
}

pub const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;

pub const fn close_range_valid(first: u64, last: u64, flags: u32) -> bool {
    flags & !CLOSE_RANGE_CLOEXEC == 0 && first <= last && first <= u32::MAX as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekWhence {
    Set,
    Current,
    End,
}

impl SeekWhence {
    pub const fn decode(whence: u32) -> Option<Self> {
        match whence {
            0 => Some(Self::Set),
            1 => Some(Self::Current),
            2 => Some(Self::End),
            _ => None,
        }
    }
}

/// Compute the new file offset, rejecting negative results and overflow.
pub fn seek_target(whence: u32, current: u64, end: u64, offset: i64) -> Option<u64> {
    let base = match SeekWhence::decode(whence)? {
        SeekWhence::Set => 0,
        SeekWhence::Current => current as i128,
        SeekWhence::End => end as i128,
    };
    let target = base + offset as i128;
    if target < 0 || target > u64::MAX as i128 {
        None
    } else {
        Some(target as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_values_match_linux() {
        assert_eq!(EBADF, 9);
        assert_eq!(EFAULT, 14);
        assert_eq!(EINVAL, 22);
        assert_eq!(EMFILE, 24);
        assert_eq!(ELOOP, 40);
        assert_eq!(EOWNERDEAD, 130);
    }

    #[test]
    fn open_access_modes_and_flags() {
        assert_eq!(access_mode(O_RDONLY), Some(O_RDONLY));
        assert_eq!(access_mode(O_WRONLY | O_CREAT), Some(O_WRONLY));
        assert_eq!(access_mode(O_RDWR | O_CLOEXEC), Some(O_RDWR));
        assert_eq!(access_mode(O_ACCMODE), None);
        assert!(is_readable(O_RDONLY));
        assert!(!is_readable(O_WRONLY));
        assert!(is_writable(O_RDWR));
        assert_eq!(O_CLOEXEC, 0x8_0000);
        assert_eq!(O_DIRECTORY, 0x1_0000);
    }

    #[test]
    fn fcntl_commands_and_flags() {
        assert_eq!(FcntlCmd::decode(F_GETFD), FcntlCmd::GetFd);
        assert_eq!(FcntlCmd::decode(F_DUPFD_CLOEXEC), FcntlCmd::DupFdCloexec);
        assert_eq!(FcntlCmd::decode(999), FcntlCmd::Unknown);
        assert_eq!(fcntl_getfd(true), 1);
        assert!(fcntl_setfd(FD_CLOEXEC));
        assert!(!fcntl_setfd(0));
        assert_eq!(fcntl_getfl(true), O_RDWR | O_NONBLOCK);
        assert_eq!(fcntl_setfl(O_RDWR, O_NONBLOCK), O_RDWR | O_NONBLOCK);
        assert_eq!(fcntl_setfl(O_RDWR | O_NONBLOCK, 0), O_RDWR);
    }

    #[test]
    fn dup3_and_close_range_validation() {
        assert!(dup3_flags_valid(3, 4, O_CLOEXEC));
        assert!(dup3_flags_valid(3, 4, 0));
        assert!(!dup3_flags_valid(3, 3, 0));
        assert!(!dup3_flags_valid(3, 4, O_NONBLOCK));
        assert!(close_range_valid(3, 9, CLOSE_RANGE_CLOEXEC));
        assert!(close_range_valid(3, 9, 0));
        assert!(!close_range_valid(9, 3, 0));
        assert!(!close_range_valid(3, 9, 1));
    }

    #[test]
    fn seek_target_handles_all_whence_values() {
        assert_eq!(seek_target(0, 10, 100, 5), Some(5));
        assert_eq!(seek_target(1, 10, 100, 5), Some(15));
        assert_eq!(seek_target(2, 10, 100, -5), Some(95));
        assert_eq!(seek_target(1, 10, 100, -11), None);
        assert_eq!(seek_target(3, 10, 100, 0), None);
        assert_eq!(seek_target(0, 0, 0, i64::MAX), Some(i64::MAX as u64));
    }
}
