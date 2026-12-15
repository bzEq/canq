//! Shared Linux syscall ABI vocabulary.
//!
//! Syscall *numbers* differ between the RISC-V generic ABI and the x86_64
//! legacy ABI, but the error values, open flags, `fcntl` commands, `lseek`
//! whence values and descriptor flags are the same.  Policy code uses these
//! definitions instead of carrying another copy of the magic numbers.

use crate::vfs::{
    dirent_reclen, encode_dirent, Dirent, FdOps, NodeStat, StatLayout, STAT_BUFFER_SIZE,
};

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
pub const EISCONN: Errno = 106;
pub const ENOTCONN: Errno = 107;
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

pub const OPEN_ALLOWED_FLAGS: u64 = (O_ACCMODE
    | O_CLOEXEC
    | O_LARGEFILE
    | O_NONBLOCK
    | O_NOCTTY
    | O_CREAT
    | O_EXCL
    | O_TRUNC
    | O_APPEND
    | O_DIRECTORY
    | O_NOFOLLOW
    | O_PATH) as u64;

/// Open flags understood by both ports: no unknown bits and a valid access
/// mode.
pub const fn open_flags_valid(flags: u64) -> bool {
    flags & !OPEN_ALLOWED_FLAGS == 0 && access_mode(flags as u32).is_some()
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

/// Validate the full-width syscall `whence` argument and compute the new
/// offset.
pub fn seek_offset(whence: u64, current: u64, end: u64, offset: i64) -> Result<u64, Errno> {
    if whence > u32::MAX as u64 {
        return Err(EINVAL);
    }
    let target = seek_target(whence as u32, current, end, offset).ok_or(EINVAL)?;
    // syscalls return the offset as a signed `off_t`.
    if target > i64::MAX as u64 {
        return Err(EINVAL);
    }
    Ok(target)
}

pub const MAX_USER_IO: usize = 16 * 1024 * 1024;
/// Kernel bounce-buffer size for the shared read/write handler bodies.  It
/// keeps syscall stack frames small on both ports while still amortizing
/// copies for large transfers.
pub const IO_CHUNK: usize = 4096;

/// Shared read handler: copy into a kernel bounce buffer in chunks and retry
/// `EAGAIN` through the descriptor table's wait hook.
pub fn read_fd<O: FdOps>(ops: &O, fd: usize, ptr: usize, len: usize) -> Result<usize, Errno> {
    if len > MAX_USER_IO {
        return Err(EINVAL);
    }
    let mut buf = [0u8; IO_CHUNK];
    let mut done = 0usize;
    while done < len {
        let chunk = core::cmp::min(IO_CHUNK, len - done);
        let n = match ops.read(fd, &mut buf[..chunk]) {
            Ok(n) => n,
            Err(EAGAIN) => {
                if ops.is_nonblock(fd) {
                    return Err(EAGAIN);
                }
                match ops.wait_io(fd, false) {
                    Ok(()) => continue,
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        if n == 0 {
            break;
        }
        let dst = ptr.checked_add(done).ok_or(EFAULT)?;
        ops.copy_out(dst, &buf[..n])?;
        done += n;
        if ops.short_read(fd) {
            break;
        }
    }
    Ok(done)
}

/// Shared write handler: copy from user in chunks and retry `EAGAIN` through
/// the descriptor table's wait hook.
pub fn write_fd<O: FdOps>(ops: &O, fd: usize, ptr: usize, len: usize) -> Result<usize, Errno> {
    if len > MAX_USER_IO {
        return Err(EINVAL);
    }
    let mut buf = [0u8; IO_CHUNK];
    let mut done = 0usize;
    while done < len {
        let chunk = core::cmp::min(IO_CHUNK, len - done);
        let src = ptr.checked_add(done).ok_or(EFAULT)?;
        ops.copy_in(src, &mut buf[..chunk])?;
        match ops.write(fd, &buf[..chunk]) {
            Ok(0) => break,
            Ok(n) => {
                done += n;
                if n < chunk && ops.short_write_stops(fd) {
                    break;
                }
            }
            Err(EAGAIN) => {
                if ops.is_nonblock(fd) {
                    if done > 0 {
                        return Ok(done);
                    }
                    return Err(EAGAIN);
                }
                match ops.wait_io(fd, true) {
                    Ok(()) => continue,
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(done)
}

/// `pread64`: positional reads reuse the read loop without changing the
/// descriptor offset.
pub fn pread_fd<O: FdOps>(
    ops: &O,
    fd: usize,
    ptr: usize,
    len: usize,
    offset: u64,
) -> Result<usize, Errno> {
    if len > MAX_USER_IO {
        return Err(EINVAL);
    }
    let mut buf = [0u8; IO_CHUNK];
    let mut done = 0usize;
    while done < len {
        let chunk = core::cmp::min(IO_CHUNK, len - done);
        let pos = offset.checked_add(done as u64).ok_or(EFAULT)?;
        let n = ops.read_at(fd, pos, &mut buf[..chunk])?;
        if n == 0 {
            break;
        }
        let dst = ptr.checked_add(done).ok_or(EFAULT)?;
        ops.copy_out(dst, &buf[..n])?;
        done += n;
    }
    Ok(done)
}

/// `pwrite64`: positional writes without moving the descriptor offset.
pub fn pwrite_fd<O: FdOps>(
    ops: &O,
    fd: usize,
    ptr: usize,
    len: usize,
    offset: u64,
) -> Result<usize, Errno> {
    if len > MAX_USER_IO {
        return Err(EINVAL);
    }
    let mut buf = [0u8; IO_CHUNK];
    let mut done = 0usize;
    while done < len {
        let chunk = core::cmp::min(IO_CHUNK, len - done);
        let src = ptr.checked_add(done).ok_or(EFAULT)?;
        ops.copy_in(src, &mut buf[..chunk])?;
        let pos = offset.checked_add(done as u64).ok_or(EFAULT)?;
        let n = ops.write_at(fd, pos, &buf[..chunk])?;
        if n == 0 {
            break;
        }
        done += n;
        if n < chunk {
            break;
        }
    }
    Ok(done)
}

/// Shared `lseek` handler.
pub fn lseek_fd<O: FdOps>(ops: &O, fd: usize, offset: i64, whence: u64) -> Result<u64, Errno> {
    ops.seek(fd, offset, whence)
}

/// Encode `stat` with the port's native layout and copy it to user space.
pub fn write_stat<O: FdOps, L: StatLayout>(
    ops: &O,
    ptr: usize,
    stat: &NodeStat,
) -> Result<(), Errno> {
    let mut raw = [0u8; STAT_BUFFER_SIZE];
    L::encode(stat, &mut raw);
    ops.copy_out(ptr, &raw[..L::SIZE])
}

/// Shared `fstat` handler.
pub fn fstat_fd<O: FdOps, L: StatLayout>(ops: &O, fd: usize, ptr: usize) -> Result<(), Errno> {
    let stat = ops.stat(fd)?;
    write_stat::<O, L>(ops, ptr, &stat)
}

/// Shared `getdents64` handler.  Directory iteration stays behind `FdOps`;
/// encoding, short-buffer rewind and user copy are common.
pub fn getdents64<O: FdOps>(ops: &O, fd: usize, ptr: usize, count: usize) -> Result<usize, Errno> {
    let mut written = 0usize;
    loop {
        let entry = match ops.read_dir(fd) {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(error) => return Err(error),
        };
        let reclen = dirent_reclen(entry.name_len);
        if written.checked_add(reclen).map_or(true, |end| end > count) {
            let _ = ops.rewind_dir(fd);
            if written == 0 {
                return Err(EINVAL);
            }
            break;
        }
        let mut raw = [0u8; 280];
        let encoded = encode_dirent(
            &mut raw,
            &Dirent {
                ino: entry.ino,
                off: entry.off,
                file_type: entry.file_type,
                name: entry.name(),
            },
        )
        .expect("dirent does not fit its scratch buffer");
        debug_assert_eq!(encoded, reclen);
        let dst = ptr.checked_add(written).ok_or(EFAULT)?;
        ops.copy_out(dst, &raw[..reclen])?;
        written += reclen;
    }
    Ok(written)
}

/// Descriptor-table operations used by the shared `fcntl`/`dup`/`close`
/// handler bodies.  Each kernel implements this over its own table and
/// object-release rules.
pub trait FdControlOps {
    fn dup_from(&self, fd: usize, min_fd: usize) -> Result<usize, Errno>;
    fn dup_at(&self, old: usize, new: usize) -> Result<usize, Errno>;
    fn cloexec(&self, fd: usize) -> Result<bool, Errno>;
    fn set_cloexec(&self, fd: usize, cloexec: bool) -> Result<(), Errno>;
    fn nonblock(&self, fd: usize) -> Result<bool, Errno>;
    fn set_nonblock(&self, fd: usize, nonblock: bool) -> Result<(), Errno>;
    fn close(&self, fd: usize) -> Result<(), Errno>;
    fn max_fds(&self) -> usize;

    fn add_seals(&self, _fd: usize, _seals: u32) -> Result<(), Errno> {
        Err(EINVAL)
    }

    fn get_seals(&self, _fd: usize) -> Result<u32, Errno> {
        Err(EINVAL)
    }

    fn fcntl_extra(&self, _fd: usize, _cmd: FcntlCmd, _arg: u64) -> Result<i64, Errno> {
        Err(ENOSYS)
    }
}

/// Shared `fcntl(fd, cmd, arg)` policy for duplicates, descriptor flags,
/// status flags, seals and the adapter's residual commands.
pub fn fcntl_fd<O: FdControlOps>(
    ops: &O,
    fd: usize,
    cmd: u64,
    arg: u64,
) -> Result<i64, Errno> {
    let command = FcntlCmd::decode(cmd as u32);
    match command {
        FcntlCmd::DupFd | FcntlCmd::DupFdCloexec => {
            let min_fd = arg as usize;
            if min_fd >= ops.max_fds() {
                return Err(EINVAL);
            }
            let new_fd = ops.dup_from(fd, min_fd)?;
            ops.set_cloexec(new_fd, matches!(command, FcntlCmd::DupFdCloexec))?;
            Ok(new_fd as i64)
        }
        FcntlCmd::GetFd => Ok(fcntl_getfd(ops.cloexec(fd)?)),
        FcntlCmd::SetFd => {
            ops.set_cloexec(fd, fcntl_setfd(arg as u32))?;
            Ok(0)
        }
        FcntlCmd::GetFl => Ok(fcntl_getfl(ops.nonblock(fd)?) as i64),
        FcntlCmd::SetFl => {
            let flags = fcntl_setfl(0, arg as u32);
            ops.set_nonblock(fd, flags & O_NONBLOCK != 0)?;
            Ok(0)
        }
        FcntlCmd::AddSeals => {
            ops.add_seals(fd, arg as u32)?;
            Ok(0)
        }
        FcntlCmd::GetSeals => Ok(ops.get_seals(fd)? as i64),
        _ => ops.fcntl_extra(fd, command, arg),
    }
}

/// Shared `dup(fd)`: always clears `FD_CLOEXEC` on the new descriptor.
pub fn dup_fd<O: FdControlOps>(ops: &O, fd: usize) -> Result<usize, Errno> {
    let new_fd = ops.dup_from(fd, 0)?;
    ops.set_cloexec(new_fd, false)?;
    Ok(new_fd)
}

/// Shared `dup2(old, new)`: `old == new` is a no-op when open; otherwise the
/// target is replaced and its `FD_CLOEXEC` flag cleared.
pub fn dup2_fd<O: FdControlOps>(ops: &O, old: usize, new: usize) -> Result<usize, Errno> {
    if old == new {
        ops.cloexec(old)?;
        return Ok(old);
    }
    let new_fd = ops.dup_at(old, new)?;
    ops.set_cloexec(new_fd, false)?;
    Ok(new_fd)
}

/// Shared `dup3(old, new, flags)` policy.
pub fn dup3_fd<O: FdControlOps>(
    ops: &O,
    old: u64,
    new: u64,
    flags: u64,
) -> Result<usize, Errno> {
    let flags = flags as u32;
    if !dup3_flags_valid(old, new, flags) {
        return Err(EINVAL);
    }
    let new_fd = ops.dup_at(old as usize, new as usize)?;
    ops.set_cloexec(new_fd, flags & O_CLOEXEC != 0)?;
    Ok(new_fd)
}

/// Shared `close(fd)` handler.
pub fn close_fd<O: FdControlOps>(ops: &O, fd: usize) -> Result<(), Errno> {
    ops.close(fd)
}

/// Shared `close_range(first, last, flags)` policy.
pub fn close_range_fd<O: FdControlOps>(
    ops: &O,
    first: u64,
    last: u64,
    flags: u64,
) -> Result<(), Errno> {
    let flags = flags as u32;
    if !close_range_valid(first, last, flags) {
        return Err(EINVAL);
    }
    let max_fds = ops.max_fds();
    if max_fds == 0 || first >= max_fds as u64 {
        return Ok(());
    }
    let last = core::cmp::min(last, max_fds as u64 - 1);
    if flags & CLOSE_RANGE_CLOEXEC != 0 {
        for fd in first..=last {
            let _ = ops.set_cloexec(fd as usize, true);
        }
    } else {
        for fd in first..=last {
            let _ = ops.close(fd as usize);
        }
    }
    Ok(())
}

/// Shared `FIONBIO` ioctl body: decode the user's `int` flag and update the
/// descriptor's nonblocking mode.
pub fn fionbio_fd<O: FdControlOps + crate::vfs::UserMemory>(
    ops: &O,
    fd: usize,
    arg: usize,
) -> Result<(), Errno> {
    if arg == 0 {
        return Err(EFAULT);
    }
    let mut raw = [0u8; 4];
    ops.copy_in(arg, &mut raw)?;
    ops.set_nonblock(fd, u32::from_ne_bytes(raw) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::UserMemory;
    use std::cell::{Cell, RefCell};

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
        assert_eq!(seek_offset(0, 10, 100, 5), Ok(5));
        assert_eq!(seek_offset(1, 10, 100, 5), Ok(15));
        assert_eq!(seek_offset(2, 10, 100, -5), Ok(95));
        assert_eq!(seek_offset(1, 10, 100, -11), Err(EINVAL));
        assert_eq!(seek_offset(3, 10, 100, 0), Err(EINVAL));
        assert_eq!(seek_offset(0x1_0000_0000, 0, 0, 0), Err(EINVAL));
        assert_eq!(seek_offset(1, 10, 100, i64::MAX), Err(EINVAL));
    }

    #[derive(Clone, Copy)]
    struct ControlSlot {
        open: bool,
        cloexec: bool,
        nonblock: bool,
        seals: u32,
    }

    struct ControlMock {
        slots: RefCell<Vec<ControlSlot>>,
        mem: RefCell<[u8; 4]>,
        extra_calls: Cell<u32>,
    }

    impl ControlMock {
        fn new() -> Self {
            Self {
                slots: RefCell::new(vec![
                    ControlSlot {
                        open: false,
                        cloexec: false,
                        nonblock: false,
                        seals: 0,
                    };
                    8
                ]),
                mem: RefCell::new([0; 4]),
                extra_calls: Cell::new(0),
            }
        }

        fn open(&self, fd: usize, cloexec: bool, nonblock: bool) {
            self.slots.borrow_mut()[fd] = ControlSlot {
                open: true,
                cloexec,
                nonblock,
                seals: 0,
            };
        }
    }

    impl UserMemory for ControlMock {
        fn copy_in(&self, _addr: usize, dst: &mut [u8]) -> Result<(), Errno> {
            if dst.len() > 4 {
                return Err(EFAULT);
            }
            dst.copy_from_slice(&self.mem.borrow()[..dst.len()]);
            Ok(())
        }

        fn copy_out(&self, _addr: usize, _src: &[u8]) -> Result<(), Errno> {
            Ok(())
        }
    }

    impl FdControlOps for ControlMock {
        fn dup_from(&self, fd: usize, min_fd: usize) -> Result<usize, Errno> {
            let mut slots = self.slots.borrow_mut();
            let source = *slots.get(fd).filter(|slot| slot.open).ok_or(EBADF)?;
            let target = (min_fd..slots.len())
                .find(|&slot| !slots[slot].open)
                .ok_or(EMFILE)?;
            slots[target] = ControlSlot {
                open: true,
                cloexec: false,
                ..source
            };
            Ok(target)
        }

        fn dup_at(&self, old: usize, new: usize) -> Result<usize, Errno> {
            let mut slots = self.slots.borrow_mut();
            let source = *slots.get(old).filter(|slot| slot.open).ok_or(EBADF)?;
            if new >= slots.len() {
                return Err(EBADF);
            }
            slots[new] = ControlSlot {
                open: true,
                cloexec: false,
                ..source
            };
            Ok(new)
        }

        fn cloexec(&self, fd: usize) -> Result<bool, Errno> {
            let slots = self.slots.borrow();
            slots.get(fd).filter(|slot| slot.open).map(|slot| slot.cloexec).ok_or(EBADF)
        }

        fn set_cloexec(&self, fd: usize, cloexec: bool) -> Result<(), Errno> {
            let mut slots = self.slots.borrow_mut();
            let slot = slots.get_mut(fd).filter(|slot| slot.open).ok_or(EBADF)?;
            slot.cloexec = cloexec;
            Ok(())
        }

        fn nonblock(&self, fd: usize) -> Result<bool, Errno> {
            let slots = self.slots.borrow();
            slots.get(fd).filter(|slot| slot.open).map(|slot| slot.nonblock).ok_or(EBADF)
        }

        fn set_nonblock(&self, fd: usize, nonblock: bool) -> Result<(), Errno> {
            let mut slots = self.slots.borrow_mut();
            let slot = slots.get_mut(fd).filter(|slot| slot.open).ok_or(EBADF)?;
            slot.nonblock = nonblock;
            Ok(())
        }

        fn close(&self, fd: usize) -> Result<(), Errno> {
            let mut slots = self.slots.borrow_mut();
            let slot = slots.get_mut(fd).filter(|slot| slot.open).ok_or(EBADF)?;
            *slot = ControlSlot {
                open: false,
                cloexec: false,
                nonblock: false,
                seals: 0,
            };
            Ok(())
        }

        fn max_fds(&self) -> usize {
            8
        }

        fn add_seals(&self, fd: usize, seals: u32) -> Result<(), Errno> {
            let mut slots = self.slots.borrow_mut();
            let slot = slots.get_mut(fd).filter(|slot| slot.open).ok_or(EBADF)?;
            slot.seals |= seals;
            Ok(())
        }

        fn get_seals(&self, fd: usize) -> Result<u32, Errno> {
            let slots = self.slots.borrow();
            slots.get(fd).filter(|slot| slot.open).map(|slot| slot.seals).ok_or(EBADF)
        }

        fn fcntl_extra(&self, _fd: usize, _cmd: FcntlCmd, _arg: u64) -> Result<i64, Errno> {
            self.extra_calls.set(self.extra_calls.get() + 1);
            Ok(77)
        }
    }

    #[test]
    fn fcntl_and_dup_handlers_share_lifecycle_rules() {
        let ops = ControlMock::new();
        ops.open(3, true, false);
        assert_eq!(fcntl_fd(&ops, 3, F_GETFD as u64, 0), Ok(1));
        assert_eq!(fcntl_fd(&ops, 3, F_SETFD as u64, 0), Ok(0));
        assert_eq!(fcntl_fd(&ops, 3, F_GETFD as u64, 0), Ok(0));
        assert_eq!(fcntl_fd(&ops, 3, F_GETFL as u64, 0), Ok(O_RDWR as i64));
        assert_eq!(fcntl_fd(&ops, 3, F_SETFL as u64, O_NONBLOCK as u64), Ok(0));
        assert_eq!(fcntl_fd(&ops, 3, F_GETFL as u64, 0), Ok((O_RDWR | O_NONBLOCK) as i64));

        // A plain F_DUPFD clears CLOEXEC, while F_DUPFD_CLOEXEC sets it.
        ops.set_cloexec(3, true).unwrap();
        assert_eq!(fcntl_fd(&ops, 3, F_DUPFD as u64, 4), Ok(4));
        assert_eq!(ops.cloexec(4), Ok(false));
        assert_eq!(fcntl_fd(&ops, 3, F_DUPFD_CLOEXEC as u64, 4), Ok(5));
        assert_eq!(ops.cloexec(5), Ok(true));
        assert_eq!(fcntl_fd(&ops, 3, F_DUPFD as u64, 8), Err(EINVAL));
        assert_eq!(fcntl_fd(&ops, 3, F_ADD_SEALS as u64, 3), Ok(0));
        assert_eq!(fcntl_fd(&ops, 3, F_GET_SEALS as u64, 0), Ok(3));
        assert_eq!(fcntl_fd(&ops, 3, 999, 0), Ok(77));
        assert_eq!(ops.extra_calls.get(), 1);
        assert_eq!(fcntl_fd(&ops, 9, F_GETFD as u64, 0), Err(EBADF));

        assert_eq!(dup_fd(&ops, 9), Err(EBADF));
        let target = dup2_fd(&ops, 3, 6).unwrap();
        assert_eq!(target, 6);
        assert_eq!(ops.cloexec(6), Ok(false));
        assert_eq!(ops.nonblock(6), Ok(true));
        assert_eq!(dup2_fd(&ops, 3, 3), Ok(3));
        assert_eq!(ops.cloexec(3), Ok(true));
        assert_eq!(dup3_fd(&ops, 3, 7, O_CLOEXEC as u64), Ok(7));
        assert_eq!(ops.cloexec(7), Ok(true));
        assert_eq!(dup3_fd(&ops, 3, 7, 0), Ok(7));
        assert_eq!(ops.cloexec(7), Ok(false));
        assert_eq!(dup3_fd(&ops, 3, 3, 0), Err(EINVAL));
        assert_eq!(dup3_fd(&ops, 3, 4, O_NONBLOCK as u64), Err(EINVAL));
        // Failed dup2 leaves the target untouched.
        assert_eq!(dup2_fd(&ops, 9, 6), Err(EBADF));
        assert_eq!(ops.cloexec(6), Ok(false));
    }

    #[test]
    fn close_range_and_fionbio_handlers() {
        let ops = ControlMock::new();
        for fd in 2..6 {
            ops.open(fd, false, false);
        }
        assert_eq!(close_range_fd(&ops, 2, 4, CLOSE_RANGE_CLOEXEC as u64), Ok(()));
        for fd in 2..=4 {
            assert_eq!(ops.cloexec(fd), Ok(true));
        }
        assert_eq!(ops.cloexec(5), Ok(false));
        assert_eq!(close_range_fd(&ops, 4, 3, 0), Err(EINVAL));
        assert_eq!(close_range_fd(&ops, 2, 4, 1), Err(EINVAL));
        assert_eq!(close_range_fd(&ops, 2, 4, 0), Ok(()));
        for fd in 2..=4 {
            assert_eq!(ops.cloexec(fd), Err(EBADF));
        }
        assert_eq!(ops.cloexec(5), Ok(false));
        assert_eq!(close_range_fd(&ops, 10, 20, 0), Ok(()));

        ops.open(1, false, false);
        *ops.mem.borrow_mut() = 1i32.to_ne_bytes();
        assert_eq!(fionbio_fd(&ops, 1, 0x1000), Ok(()));
        assert_eq!(ops.nonblock(1), Ok(true));
        *ops.mem.borrow_mut() = 0i32.to_ne_bytes();
        assert_eq!(fionbio_fd(&ops, 1, 0x1000), Ok(()));
        assert_eq!(ops.nonblock(1), Ok(false));
        assert_eq!(fionbio_fd(&ops, 1, 0), Err(EFAULT));
        assert_eq!(fionbio_fd(&ops, 9, 0x1000), Err(EBADF));
    }

    mod handler_mock {
        use super::super::*;
        use crate::vfs::{DirRecord, FdOps, NodeStat, StatLayout, UserMemory, STAT_BUFFER_SIZE};
        use std::cell::{Cell, RefCell};

        const BASE: usize = 0x1000;

        struct MockObj {
            data: Vec<u8>,
            offset: usize,
            writable: bool,
            nonblock: bool,
            short: bool,
            fail_reads: usize,
            fail_write_after: usize,
            wait_ok: bool,
            max_write: usize,
            dir: Vec<DirRecord>,
            cursor: usize,
        }

        impl MockObj {
            fn file(data: &[u8], writable: bool) -> Self {
                Self {
                    data: data.to_vec(),
                    offset: 0,
                    writable,
                    nonblock: false,
                    short: false,
                    fail_reads: 0,
                    fail_write_after: 0,
                    wait_ok: true,
                    max_write: 0,
                    dir: Vec::new(),
                    cursor: 0,
                }
            }
        }

        struct MockFds {
            mem: RefCell<Vec<u8>>,
            objs: RefCell<Vec<Option<MockObj>>>,
            waits: Cell<usize>,
        }

        impl MockFds {
            fn new(len: usize) -> Self {
                Self {
                    mem: RefCell::new(vec![0; len]),
                    objs: RefCell::new(Vec::new()),
                    waits: Cell::new(0),
                }
            }

            fn install(&self, obj: MockObj) -> usize {
                let mut objs = self.objs.borrow_mut();
                objs.push(Some(obj));
                objs.len() - 1
            }

            fn range(&self, addr: usize, len: usize) -> Result<usize, Errno> {
                let mem = self.mem.borrow();
                if addr < BASE {
                    return Err(EFAULT);
                }
                let start = addr - BASE;
                let end = start.checked_add(len).ok_or(EFAULT)?;
                if end > mem.len() {
                    return Err(EFAULT);
                }
                Ok(start)
            }
        }

        impl UserMemory for MockFds {
            fn copy_in(&self, addr: usize, dst: &mut [u8]) -> Result<(), Errno> {
                let start = self.range(addr, dst.len())?;
                let mem = self.mem.borrow();
                dst.copy_from_slice(&mem[start..start + dst.len()]);
                Ok(())
            }

            fn copy_out(&self, addr: usize, src: &[u8]) -> Result<(), Errno> {
                let start = self.range(addr, src.len())?;
                let mut mem = self.mem.borrow_mut();
                mem[start..start + src.len()].copy_from_slice(src);
                Ok(())
            }
        }

        impl FdOps for MockFds {
            fn read(&self, fd: usize, dst: &mut [u8]) -> Result<usize, Errno> {
                let mut objs = self.objs.borrow_mut();
                let obj = objs.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
                if obj.fail_reads != 0 {
                    obj.fail_reads -= 1;
                    return Err(EAGAIN);
                }
                let n = core::cmp::min(dst.len(), obj.data.len().saturating_sub(obj.offset));
                dst[..n].copy_from_slice(&obj.data[obj.offset..obj.offset + n]);
                obj.offset += n;
                Ok(n)
            }

            fn read_at(&self, fd: usize, offset: u64, dst: &mut [u8]) -> Result<usize, Errno> {
                let mut objs = self.objs.borrow_mut();
                let obj = objs.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
                let offset = offset as usize;
                let n = core::cmp::min(dst.len(), obj.data.len().saturating_sub(offset));
                dst[..n].copy_from_slice(&obj.data[offset..offset + n]);
                Ok(n)
            }

            fn write(&self, fd: usize, src: &[u8]) -> Result<usize, Errno> {
                let mut objs = self.objs.borrow_mut();
                let obj = objs.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
                if !obj.writable {
                    return Err(EROFS);
                }
                if obj.fail_write_after != 0 {
                    obj.fail_write_after -= 1;
                    if obj.fail_write_after == 0 {
                        return Err(EAGAIN);
                    }
                }
                let n = if obj.max_write == 0 {
                    src.len()
                } else {
                    core::cmp::min(src.len(), obj.max_write)
                };
                let end = obj.offset + n;
                if end > obj.data.len() {
                    obj.data.resize(end, 0);
                }
                obj.data[obj.offset..end].copy_from_slice(&src[..n]);
                obj.offset = end;
                Ok(n)
            }

            fn write_at(&self, fd: usize, offset: u64, src: &[u8]) -> Result<usize, Errno> {
                let mut objs = self.objs.borrow_mut();
                let obj = objs.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
                if !obj.writable {
                    return Err(EROFS);
                }
                let start = offset as usize;
                let end = start + src.len();
                if end > obj.data.len() {
                    obj.data.resize(end, 0);
                }
                obj.data[start..end].copy_from_slice(src);
                Ok(src.len())
            }

            fn seek(&self, fd: usize, offset: i64, whence: u64) -> Result<u64, Errno> {
                let mut objs = self.objs.borrow_mut();
                let obj = objs.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
                let next = seek_offset(whence, obj.offset as u64, obj.data.len() as u64, offset)?;
                obj.offset = next as usize;
                Ok(next)
            }

            fn stat(&self, fd: usize) -> Result<NodeStat, Errno> {
                let objs = self.objs.borrow();
                let obj = objs.get(fd).and_then(Option::as_ref).ok_or(EBADF)?;
                Ok(NodeStat::new(
                    0o100644,
                    obj.data.len() as u64,
                    fd as u64 + 1,
                    0,
                ))
            }

            fn read_dir(&self, fd: usize) -> Result<Option<DirRecord>, Errno> {
                let mut objs = self.objs.borrow_mut();
                let obj = objs.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
                let entry = obj.dir.get(obj.cursor).copied();
                if entry.is_some() {
                    obj.cursor += 1;
                }
                Ok(entry)
            }

            fn rewind_dir(&self, fd: usize) -> Result<(), Errno> {
                let mut objs = self.objs.borrow_mut();
                let obj = objs.get_mut(fd).and_then(Option::as_mut).ok_or(EBADF)?;
                obj.cursor = obj.cursor.saturating_sub(1);
                Ok(())
            }

            fn is_nonblock(&self, fd: usize) -> bool {
                self.objs
                    .borrow()
                    .get(fd)
                    .and_then(Option::as_ref)
                    .is_some_and(|obj| obj.nonblock)
            }

            fn short_read(&self, fd: usize) -> bool {
                self.objs
                    .borrow()
                    .get(fd)
                    .and_then(Option::as_ref)
                    .is_some_and(|obj| obj.short)
            }

            fn wait_io(&self, _fd: usize, _write: bool) -> Result<(), Errno> {
                self.waits.set(self.waits.get() + 1);
                Ok(())
            }
        }

        struct TestStatLayout;

        impl StatLayout for TestStatLayout {
            const SIZE: usize = 8;

            fn encode(stat: &NodeStat, out: &mut [u8; STAT_BUFFER_SIZE]) {
                out[..8].copy_from_slice(&stat.size.to_ne_bytes());
            }
        }

        fn dirent(ino: u64, off: i64, kind: u8, name: &[u8]) -> DirRecord {
            let mut record = DirRecord {
                ino,
                off,
                file_type: kind,
                name: [0; crate::vfs::DIRENT_NAME_MAX],
                name_len: name.len(),
            };
            record.name[..name.len()].copy_from_slice(name);
            record
        }

        #[test]
        fn read_and_write_chunk_without_truncating() {
            let fds = MockFds::new(32768);
            let data: Vec<u8> = (0..9000).map(|i| (i % 251) as u8).collect();
            let fd = fds.install(MockObj::file(&data, true));
            let rc = read_fd(&fds, fd, BASE, 9000).unwrap();
            assert_eq!(rc, 9000);
            assert_eq!(&fds.mem.borrow()[..9000], &data[..]);

            let mut src = vec![0u8; 5000];
            for (i, byte) in src.iter_mut().enumerate() {
                *byte = (i % 199) as u8;
            }
            fds.mem.borrow_mut()[..src.len()].copy_from_slice(&src);
            assert_eq!(write_fd(&fds, fd, BASE, src.len()).unwrap(), src.len());
            let objs = fds.objs.borrow();
            let obj = objs[fd].as_ref().unwrap();
            assert_eq!(obj.offset, 9000 + src.len());
            assert_eq!(&obj.data[9000..], &src[..]);
        }

        #[test]
        fn read_honors_short_read_eagain_and_nonblock() {
            let fds = MockFds::new(32768);
            let data = vec![0x5a; 5000];
            let fd = fds.install(MockObj::file(&data, false));
            {
                let mut objs = fds.objs.borrow_mut();
                let obj = objs[fd].as_mut().unwrap();
                obj.short = true;
            }
            assert_eq!(read_fd(&fds, fd, BASE, 5000).unwrap(), IO_CHUNK);
            assert_eq!(&fds.mem.borrow()[..IO_CHUNK], &data[..IO_CHUNK]);

            let fd = fds.install(MockObj::file(b"after-wait", false));
            {
                let mut objs = fds.objs.borrow_mut();
                objs[fd].as_mut().unwrap().fail_reads = 1;
            }
            assert_eq!(read_fd(&fds, fd, BASE, 5).unwrap(), 5);
            assert_eq!(&fds.mem.borrow()[..5], b"after");
            assert_eq!(fds.waits.get(), 1);

            let fd = fds.install(MockObj::file(b"nonblock", false));
            {
                let mut objs = fds.objs.borrow_mut();
                let obj = objs[fd].as_mut().unwrap();
                obj.fail_reads = 1;
                obj.nonblock = true;
            }
            assert_eq!(read_fd(&fds, fd, BASE, 8), Err(EAGAIN));
            assert_eq!(fds.waits.get(), 1);
        }

        #[test]
        fn write_reports_short_writes_and_partial_nonblock_progress() {
            let fds = MockFds::new(16384);
            let fd = fds.install(MockObj::file(&[], true));
            {
                let mut objs = fds.objs.borrow_mut();
                objs[fd].as_mut().unwrap().max_write = 100;
            }
            fds.mem.borrow_mut()[..300].fill(b'x');
            assert_eq!(write_fd(&fds, fd, BASE, 300).unwrap(), 100);

            let fd = fds.install(MockObj::file(&[], true));
            {
                let mut objs = fds.objs.borrow_mut();
                let obj = objs[fd].as_mut().unwrap();
                obj.nonblock = true;
                obj.fail_write_after = 2;
            }
            // First full chunk succeeds, then the mock returns EAGAIN; a
            // non-blocking write reports the progress already made.
            fds.mem.borrow_mut()[..9000].fill(b'y');
            assert_eq!(write_fd(&fds, fd, BASE, 9000).unwrap(), IO_CHUNK);
        }

        #[test]
        fn positional_io_preserves_offset_and_seek_updates_it() {
            let fds = MockFds::new(4096);
            let fd = fds.install(MockObj::file(b"0123456789", true));
            fds.mem.borrow_mut()[..3].copy_from_slice(b"xyz");
            assert_eq!(pwrite_fd(&fds, fd, BASE, 3, 4).unwrap(), 3);
            {
                let objs = fds.objs.borrow();
                let obj = objs[fd].as_ref().unwrap();
                assert_eq!(obj.offset, 0);
                assert_eq!(&obj.data[4..7], b"xyz");
            }
            assert_eq!(pread_fd(&fds, fd, BASE, 4, 3).unwrap(), 4);
            assert_eq!(&fds.mem.borrow()[..4], b"3xyz");
            assert_eq!(lseek_fd(&fds, fd, -2, 2).unwrap(), 8);
            assert_eq!(lseek_fd(&fds, fd, -10, 1), Err(EINVAL));
        }

        #[test]
        fn fstat_uses_native_layout_encoder() {
            let fds = MockFds::new(1024);
            let fd = fds.install(MockObj::file(&[1, 2, 3, 4, 5], false));
            fstat_fd::<_, TestStatLayout>(&fds, fd, BASE).unwrap();
            let mem = fds.mem.borrow();
            assert_eq!(u64::from_ne_bytes(mem[..8].try_into().unwrap()), 5);
        }

        #[test]
        fn getdents_encodes_and_rewinds_on_short_buffer() {
            let fds = MockFds::new(1024);
            let mut obj = MockObj::file(&[], false);
            obj.dir = vec![dirent(7, 1, 4, b"alpha"), dirent(9, 2, 8, b"beta")];
            let fd = fds.install(obj);

            let first_len = dirent_reclen(5);
            let second_len = dirent_reclen(4);
            // Room for only the first record: returns it, leaves cursor at 1.
            assert_eq!(getdents64(&fds, fd, BASE, first_len).unwrap(), first_len);
            let mem = fds.mem.borrow();
            assert_eq!(u64::from_ne_bytes(mem[0..8].try_into().unwrap()), 7);
            assert_eq!(mem[18], 4);
            assert_eq!(&mem[19..24], b"alpha");
            drop(mem);

            // Too small even for the next record: rewinds and reports EINVAL.
            assert_eq!(getdents64(&fds, fd, BASE, 8), Err(EINVAL));
            // The rewound second record is still available on retry.
            assert_eq!(
                getdents64(&fds, fd, BASE, first_len + second_len).unwrap(),
                second_len
            );
            let mem = fds.mem.borrow();
            assert_eq!(u64::from_ne_bytes(mem[0..8].try_into().unwrap()), 9);
            assert_eq!(&mem[19..23], b"beta");
            drop(mem);
            assert_eq!(getdents64(&fds, fd, BASE, 64).unwrap(), 0);
        }
    }

    #[test]
    fn open_validation_shared_policy() {
        assert!(open_flags_valid(O_RDONLY as u64));
        assert!(open_flags_valid((O_RDWR | O_CLOEXEC | O_NOFOLLOW) as u64));
        assert!(!open_flags_valid(O_ACCMODE as u64));
        assert!(!open_flags_valid((O_RDWR | 0x4000_0000) as u64));
        assert!(!open_flags_valid(1u64 << 40));

        use crate::vfs::validate_open_node;
        assert_eq!(validate_open_node(O_RDONLY, true, false), Ok(()));
        assert_eq!(validate_open_node(O_WRONLY, true, false), Err(EISDIR));
        assert_eq!(validate_open_node(O_DIRECTORY, false, true), Err(ENOTDIR));
        assert_eq!(validate_open_node(O_RDWR, false, false), Err(EROFS));
        assert_eq!(validate_open_node(O_CREAT, false, false), Err(EROFS));
        assert_eq!(validate_open_node(O_RDONLY | O_EXCL, false, false), Ok(()));
        assert_eq!(validate_open_node(O_RDWR | O_TRUNC, false, true), Ok(()));
    }
}
