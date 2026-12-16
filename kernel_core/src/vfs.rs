//! Architecture-independent VFS path resolution.
//!
//! The filesystem supplies exact-path lookup and node predicates; this module
//! walks path components, follows symlinks, bounds the expansion depth and
//! reports the canonical path.  Mount tables, directory indexes and file data
//! stay with the filesystem.

use canq_common::path;
use crate::syscall::{self, Errno, O_CREAT, O_DIRECTORY, O_RDWR, O_TRUNC, O_WRONLY};

pub const MAX_PATH: usize = 256;
pub const MAX_SYMLINK_DEPTH: usize = 8;
pub const DIRENT_NAME_MAX: usize = 255;
/// Largest native `struct stat` on the supported ports (x86_64 uses 144
/// bytes; riscv64 uses 128).
pub const STAT_BUFFER_SIZE: usize = 144;

/// Owned directory entry exchanged with the shared `getdents64` handler.
#[derive(Clone, Copy)]
pub struct DirRecord {
    pub ino: u64,
    pub off: i64,
    pub file_type: u8,
    pub name: [u8; DIRENT_NAME_MAX],
    pub name_len: usize,
}

impl DirRecord {
    pub fn name(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
}

/// User-memory access needed by the shared syscall handler bodies.
pub trait UserMemory {
    fn copy_in(&self, addr: usize, dst: &mut [u8]) -> Result<(), Errno>;
    fn copy_out(&self, addr: usize, src: &[u8]) -> Result<(), Errno>;
}

/// Descriptor-object operations used by the shared syscall handlers.
///
/// Each kernel implements this over its own descriptor table (RISC-V
/// `FdKind`/`AddressSpace`, x86 `FileDesc`/process table) so read, write,
/// positional I/O, seek, stat and directory iteration share the same handler
/// bodies.  Blocking policy, overlay/mount backends, device dispatch and
/// object release remain architecture-specific.
pub trait FdOps: UserMemory {
    /// Read from the current descriptor offset.
    fn read(&self, fd: usize, dst: &mut [u8]) -> Result<usize, Errno>;

    /// Read at an explicit offset without changing the descriptor offset.
    fn read_at(&self, fd: usize, offset: u64, dst: &mut [u8]) -> Result<usize, Errno>;

    /// Write at the current descriptor offset.
    fn write(&self, fd: usize, src: &[u8]) -> Result<usize, Errno>;

    /// Write at an explicit offset without changing the descriptor offset.
    fn write_at(&self, _fd: usize, _offset: u64, _src: &[u8]) -> Result<usize, Errno> {
        Err(syscall::ESPIPE)
    }

    /// Seek `fd` and return the new offset.
    fn seek(&self, fd: usize, offset: i64, whence: u64) -> Result<u64, Errno>;

    /// Return metadata for `fd`.
    fn stat(&self, fd: usize) -> Result<NodeStat, Errno>;

    /// Return the next directory entry and advance the directory cursor.
    fn read_dir(&self, fd: usize) -> Result<Option<DirRecord>, Errno>;

    /// Move the directory cursor back one entry after the last entry did not
    /// fit in the caller's buffer.
    fn rewind_dir(&self, fd: usize) -> Result<(), Errno>;

    /// Whether the descriptor was opened with `O_NONBLOCK`.
    fn is_nonblock(&self, fd: usize) -> bool {
        let _ = fd;
        false
    }

    /// Whether a read should stop after the first transfer (pipes, sockets,
    /// devices and event objects) instead of filling the whole user buffer.
    fn short_read(&self, fd: usize) -> bool {
        let _ = fd;
        false
    }

    /// Whether a write that accepted fewer bytes than requested should end
    /// the syscall instead of continuing with the rest of the user buffer.
    /// Stream-like backends on RISC-V retry; x86 object helpers report the
    /// transfer they completed.
    fn short_write_stops(&self, fd: usize) -> bool {
        let _ = fd;
        true
    }

    /// Resolve an `EAGAIN` from read/write: wait and return `Ok(())` to
    /// retry, or return the errno to report.
    fn wait_io(&self, fd: usize, write: bool) -> Result<(), Errno>;
}

/// Native `struct stat` layout encoder.  The handler owns the syscall body;
/// each architecture supplies only its ABI field layout.
pub trait StatLayout {
    const SIZE: usize;
    fn encode(stat: &NodeStat, out: &mut [u8; STAT_BUFFER_SIZE]);
}

/// Open-time node validation shared by both VFS cores.  Callers handle
/// path resolution, creation and truncation side effects; this owns the
/// directory/read-only policy that must agree across ports.
pub fn validate_open_node(flags: u32, is_dir: bool, is_writable: bool) -> Result<(), Errno> {
    if flags & O_DIRECTORY != 0 && !is_dir {
        return Err(syscall::ENOTDIR);
    }
    if is_dir {
        if flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC) != 0 {
            return Err(syscall::EISDIR);
        }
        return Ok(());
    }
    if is_writable {
        return Ok(());
    }
    if flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC) != 0 {
        return Err(syscall::EROFS);
    }
    // O_EXCL only has an effect together with O_CREAT, which already took
    // the read-only branch above.
    Ok(())
}

/// Architecture-independent node metadata.  Each kernel encodes its own
/// `struct stat` layout from these fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeStat {
    pub mode: u32,
    pub size: u64,
    pub ino: u64,
    pub dev: u64,
    pub rdev: u64,
    pub nlink: u32,
}

impl NodeStat {
    pub const fn new(mode: u32, size: u64, ino: u64, dev: u64) -> Self {
        Self {
            mode,
            size,
            ino,
            dev,
            rdev: 0,
            nlink: 1,
        }
    }

    pub const fn blocks(&self) -> u64 {
        (self.size + 511) / 512
    }
}

/// One mount-table entry.  Paths are absolute and have no trailing slash.
#[derive(Clone, Copy)]
pub struct Mount<M: Copy> {
    pub path: &'static [u8],
    pub value: M,
}

impl<M: Copy> Mount<M> {
    pub const fn new(path: &'static [u8], value: M) -> Self {
        Self { path, value }
    }
}

/// Fixed-size mount table with longest-prefix lookup.
pub struct MountTable<M: Copy, const N: usize> {
    mounts: [Mount<M>; N],
}

impl<M: Copy, const N: usize> MountTable<M, N> {
    pub const fn new(mounts: [Mount<M>; N]) -> Self {
        Self { mounts }
    }

    /// Iterate the mount points whose immediate parent is `parent`.
    pub fn children<'a>(
        &'a self,
        parent: &'a [u8],
    ) -> impl Iterator<Item = (&'static [u8], M)> + 'a {
        self.mounts.iter().filter_map(move |mount| {
            let path = mount.path;
            if path == parent {
                return None;
            }
            let rest = if parent == b"/" {
                path.strip_prefix(b"/")?
            } else {
                path.strip_prefix(parent)?.strip_prefix(b"/")?
            };
            if rest.is_empty() || rest.contains(&b'/') {
                return None;
            }
            Some((rest, mount.value))
        })
    }

    /// Find the longest mount containing `path`.  Returns the mount value and
    /// the offset of the mount-local remainder (past the separating slash).
    pub fn lookup(&self, path: &[u8]) -> Option<(M, usize)> {
        let mut best = None;
        let mut best_len = 0usize;
        for mount in &self.mounts {
            let prefix = mount.path;
            let matches = if prefix == b"/" {
                path.first() == Some(&b'/')
            } else {
                path == prefix
                    || (path.len() > prefix.len()
                        && path.starts_with(prefix)
                        && path[prefix.len()] == b'/')
            };
            if !matches {
                continue;
            }
            let boundary = if prefix == b"/" {
                1
            } else if path.len() == prefix.len() {
                path.len()
            } else {
                prefix.len() + 1
            };
            if best.is_none() || prefix.len() > best_len {
                best = Some((mount.value, boundary));
                best_len = prefix.len();
            }
        }
        best
    }
}

pub const DT_UNKNOWN: u8 = 0;
pub const DT_FIFO: u8 = 1;
pub const DT_CHR: u8 = 2;
pub const DT_DIR: u8 = 4;
pub const DT_BLK: u8 = 6;
pub const DT_REG: u8 = 8;
pub const DT_LNK: u8 = 10;
pub const DT_SOCK: u8 = 12;

/// Linux `linux_dirent64` record length, including the trailing NUL and
/// 8-byte alignment.
pub fn dirent_reclen(name_len: usize) -> usize {
    (19 + name_len + 1 + 7) & !7
}

/// Map a POSIX file-type/mode word to a `d_type` value.
pub fn dirent_type(mode: u32) -> u8 {
    match mode & 0o170000 {
        0o040000 => DT_DIR,
        0o120000 => DT_LNK,
        0o020000 => DT_CHR,
        0o060000 => DT_BLK,
        0o010000 => DT_FIFO,
        0o140000 => DT_SOCK,
        0o100000 => DT_REG,
        _ => DT_UNKNOWN,
    }
}

#[derive(Clone, Copy)]
pub struct Dirent<'a> {
    pub ino: u64,
    pub off: i64,
    pub file_type: u8,
    pub name: &'a [u8],
}

/// Encode one `linux_dirent64` record into `dst`, zeroing the padding.
/// Returns the record length, or `None` when the destination is too small.
pub fn encode_dirent(dst: &mut [u8], entry: &Dirent<'_>) -> Option<usize> {
    let reclen = dirent_reclen(entry.name.len());
    if dst.len() < reclen {
        return None;
    }
    dst[..reclen].fill(0);
    dst[0..8].copy_from_slice(&entry.ino.to_ne_bytes());
    dst[8..16].copy_from_slice(&entry.off.to_ne_bytes());
    dst[16..18].copy_from_slice(&(reclen as u16).to_ne_bytes());
    dst[18] = entry.file_type;
    dst[19..19 + entry.name.len()].copy_from_slice(entry.name);
    // dst[19 + name.len()] is the NUL; the rest is alignment padding.
    Some(reclen)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResolveError {
    NotFound,
    NotDir,
    Loop,
    NameTooLong,
}

impl ResolveError {
    /// Positive Linux errno for this resolution failure.
    pub const fn errno(self) -> crate::syscall::Errno {
        match self {
            Self::NotFound => crate::syscall::ENOENT,
            Self::NotDir => crate::syscall::ENOTDIR,
            Self::Loop => crate::syscall::ELOOP,
            Self::NameTooLong => crate::syscall::ENAMETOOLONG,
        }
    }
}

pub trait PathOps {
    type Node: Copy;

    /// Look up an absolute, lexically-normalized path.
    fn lookup_exact(&self, path: &[u8]) -> Option<Self::Node>;
    fn is_dir(&self, node: Self::Node) -> bool;
    fn is_symlink(&self, node: Self::Node) -> bool;
    /// Read a symlink target into `out`, returning its length.
    fn readlink(&self, node: Self::Node, out: &mut [u8; MAX_PATH]) -> Option<usize>;

    /// Trees with fabricated links (the synthetic sysfs shape) are resolved
    /// lexically instead of following their targets.
    fn lexical_only(&self, _path: &[u8]) -> bool {
        false
    }
}

/// Resolve `path` and write its canonical form to `canon`.
///
/// `follow` controls only a trailing symlink; intermediate symlinks are
/// always expanded.  The returned length is the canonical path length.
pub fn resolve<O: PathOps>(
    ops: &O,
    path: &[u8],
    follow: bool,
    canon: &mut [u8; MAX_PATH],
) -> Result<(O::Node, usize), ResolveError> {
    let mut buf = [0u8; MAX_PATH];
    let mut len = path::normalize(path, &mut buf).ok_or(ResolveError::NameTooLong)?;

    if ops.lexical_only(&buf[..len]) {
        let node = ops
            .lookup_exact(&buf[..len])
            .ok_or(ResolveError::NotFound)?;
        canon[..len].copy_from_slice(&buf[..len]);
        return Ok((node, len));
    }
    if len == 1 {
        let node = ops.lookup_exact(b"/").ok_or(ResolveError::NotFound)?;
        canon[0] = b'/';
        return Ok((node, 1));
    }

    let mut depth = 0usize;
    loop {
        let mut i = 1usize;
        let mut last = None;
        let mut restarted = false;

        while i <= len {
            let start = i;
            while i < len && buf[i] != b'/' {
                i += 1;
            }
            let end = i;
            if end == start {
                i += 1;
                continue;
            }

            let node = ops
                .lookup_exact(&buf[..end])
                .ok_or(ResolveError::NotFound)?;
            if ops.is_symlink(node) {
                if end == len && !follow {
                    canon[..len].copy_from_slice(&buf[..len]);
                    return Ok((node, len));
                }

                let mut target = [0u8; MAX_PATH];
                let target_len = ops
                    .readlink(node, &mut target)
                    .ok_or(ResolveError::NotFound)?;
                if target_len > MAX_PATH {
                    return Err(ResolveError::NameTooLong);
                }

                let mut joined = [0u8; MAX_PATH];
                let parent_len = if start <= 1 { 1 } else { start - 1 };
                joined[..parent_len].copy_from_slice(&buf[..parent_len]);
                let mut j = parent_len;
                if joined[j - 1] != b'/' {
                    joined[j] = b'/';
                    j += 1;
                }
                if target_len != 0 && target[0] == b'/' {
                    j = 0;
                }
                if j + target_len > joined.len() {
                    return Err(ResolveError::NameTooLong);
                }
                joined[j..j + target_len].copy_from_slice(&target[..target_len]);
                j += target_len;

                let rest = &buf[end..len];
                if j + rest.len() > joined.len() {
                    return Err(ResolveError::NameTooLong);
                }
                joined[j..j + rest.len()].copy_from_slice(rest);
                len = path::normalize(&joined[..j + rest.len()], &mut buf)
                    .ok_or(ResolveError::NameTooLong)?;

                depth += 1;
                if depth > MAX_SYMLINK_DEPTH {
                    return Err(ResolveError::Loop);
                }
                restarted = true;
                break;
            }

            if end < len && !ops.is_dir(node) {
                return Err(ResolveError::NotDir);
            }
            last = Some(node);
            if end == len {
                canon[..len].copy_from_slice(&buf[..len]);
                return Ok((node, len));
            }
            i = end + 1;
        }

        if restarted {
            continue;
        }
        if let Some(node) = last {
            canon[..len].copy_from_slice(&buf[..len]);
            return Ok((node, len));
        }
        return Err(ResolveError::NotFound);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Node {
        Dir,
        File,
        Link(&'static [u8]),
    }

    struct Mock;

    impl PathOps for Mock {
        type Node = Node;

        fn lookup_exact(&self, path: &[u8]) -> Option<Node> {
            match path {
                b"/" | b"/a" | b"/a/b" => Some(Node::Dir),
                b"/a/b/file" => Some(Node::File),
                b"/link" => Some(Node::Link(b"/a")),
                b"/filelink" => Some(Node::Link(b"/a/b/file")),
                b"/dangling" => Some(Node::Link(b"missing")),
                b"/loop" => Some(Node::Link(b"/loop")),
                _ => None,
            }
        }

        fn is_dir(&self, node: Node) -> bool {
            node == Node::Dir
        }

        fn is_symlink(&self, node: Node) -> bool {
            matches!(node, Node::Link(_))
        }

        fn readlink(&self, node: Node, out: &mut [u8; MAX_PATH]) -> Option<usize> {
            let Node::Link(target) = node else {
                return None;
            };
            out[..target.len()].copy_from_slice(target);
            Some(target.len())
        }
    }

    fn check(path: &[u8], follow: bool, expected: Node, canonical: &[u8]) {
        let mut canon = [0u8; MAX_PATH];
        let (node, len) = resolve(&Mock, path, follow, &mut canon).unwrap();
        assert_eq!(node, expected);
        assert_eq!(&canon[..len], canonical);
    }

    #[test]
    fn walks_components_and_normalizes() {
        check(b"/a/b/file", true, Node::File, b"/a/b/file");
        check(b"/a/./b/../b/file", true, Node::File, b"/a/b/file");
        check(b"//a///b/file", true, Node::File, b"/a/b/file");
        check(b"/", true, Node::Dir, b"/");
    }

    #[test]
    fn follows_intermediate_and_final_links() {
        check(b"/link/b/file", true, Node::File, b"/a/b/file");
        check(b"/filelink", true, Node::File, b"/a/b/file");
        check(b"/filelink", false, Node::Link(b"/a/b/file"), b"/filelink");
    }

    #[test]
    fn mount_table_longest_prefix() {
        const MOUNTS: MountTable<u8, 5> = MountTable::new([
            Mount::new(b"/", 1),
            Mount::new(b"/tmp", 2),
            Mount::new(b"/dev", 3),
            Mount::new(b"/dev/shm", 4),
            Mount::new(b"/persist", 5),
        ]);
        assert_eq!(MOUNTS.lookup(b"/"), Some((1, 1)));
        assert_eq!(MOUNTS.lookup(b"/tmp"), Some((2, 4)));
        assert_eq!(MOUNTS.lookup(b"/tmp/file"), Some((2, 5)));
        assert_eq!(MOUNTS.lookup(b"/tmpfoo"), Some((1, 1)));
        assert_eq!(MOUNTS.lookup(b"/dev/shm/x"), Some((4, 9)));
        assert_eq!(MOUNTS.lookup(b"/dev/tty"), Some((3, 5)));
        assert_eq!(MOUNTS.lookup(b"/persist/a"), Some((5, 9)));

        let roots: Vec<&[u8]> = MOUNTS.children(b"/").map(|(name, _)| name).collect();
        assert_eq!(roots, vec![b"tmp".as_slice(), b"dev", b"persist"]);
        let dev: Vec<&[u8]> = MOUNTS.children(b"/dev").map(|(name, _)| name).collect();
        assert_eq!(dev, vec![b"shm".as_slice()]);
    }

    #[test]
    fn node_stat_defaults() {
        let stat = NodeStat::new(0o100644, 513, 7, 2);
        assert_eq!(stat.mode, 0o100644);
        assert_eq!(stat.size, 513);
        assert_eq!(stat.ino, 7);
        assert_eq!(stat.dev, 2);
        assert_eq!(stat.rdev, 0);
        assert_eq!(stat.nlink, 1);
        assert_eq!(stat.blocks(), 2);
    }

    #[test]
    fn dirent_encoding() {
        assert_eq!(dirent_reclen(0), 24);
        assert_eq!(dirent_reclen(3), 24);
        assert_eq!(dirent_reclen(12), 32);
        assert_eq!(dirent_type(0o040755), DT_DIR);
        assert_eq!(dirent_type(0o120777), DT_LNK);
        assert_eq!(dirent_type(0o100644), DT_REG);
        assert_eq!(dirent_type(0o020600), DT_CHR);

        let mut raw = [0xaau8; 64];
        let reclen = encode_dirent(
            &mut raw,
            &Dirent {
                ino: 7,
                off: 9,
                file_type: DT_REG,
                name: b"abc",
            },
        )
        .unwrap();
        assert_eq!(reclen, 24);
        assert_eq!(u64::from_ne_bytes(raw[0..8].try_into().unwrap()), 7);
        assert_eq!(i64::from_ne_bytes(raw[8..16].try_into().unwrap()), 9);
        assert_eq!(u16::from_ne_bytes(raw[16..18].try_into().unwrap()), 24);
        assert_eq!(raw[18], DT_REG);
        assert_eq!(&raw[19..22], b"abc");
        assert_eq!(&raw[22..24], &[0, 0]);

        let mut short = [0u8; 8];
        assert!(encode_dirent(
            &mut short,
            &Dirent {
                ino: 1,
                off: 0,
                file_type: DT_DIR,
                name: b"x",
            }
        )
        .is_none());
    }

    #[test]
    fn resolve_errors_map_to_errno() {
        assert_eq!(ResolveError::NotFound.errno(), 2);
        assert_eq!(ResolveError::NotDir.errno(), 20);
        assert_eq!(ResolveError::Loop.errno(), 40);
        assert_eq!(ResolveError::NameTooLong.errno(), 36);
    }

    #[test]
    fn rejects_missing_files_loops_and_non_dirs() {
        let mut canon = [0u8; MAX_PATH];
        assert_eq!(
            resolve(&Mock, b"/dangling", true, &mut canon),
            Err(ResolveError::NotFound)
        );
        assert_eq!(
            resolve(&Mock, b"/loop", true, &mut canon),
            Err(ResolveError::Loop)
        );
        assert_eq!(
            resolve(&Mock, b"/a/b/file/child", true, &mut canon),
            Err(ResolveError::NotDir)
        );
    }
}
