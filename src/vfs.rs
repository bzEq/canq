//! Path resolution and the tiny VFS mount table.
//!
//! Mount layout (implicit, configured at boot):
//!
//! | path   | backend                              |
//! |--------|--------------------------------------|
//! | `/`    | read-only newc initramfs             |
//! | `/tmp` | fixed-pool tmpfs                     |
//! | `/dev` | devfs (`null`, `zero`, `console`...) |
//! | `/proc`| generated procfs                     |
//! | `/persist` | disk-backed persistent store     |
//!
//! Resolution is lexical (paths arrive normalized from the syscall layer) but
//! follows symlinks component by component with a fixed depth limit.  A
//! final symlink is returned as-is when `follow == false` for `lstat`,
//! `readlink` and `O_NOFOLLOW`.

use canq_common::vfs::{
    Mount, MountTable, NodeStat, PathOps, ResolveError, MAX_PATH,
};

use crate::devfs;
use crate::fs;
use crate::procfs;
use crate::tmpfs;
use crate::unix_socket;

const ENOENT: isize = -(canq_common::syscall::ENOENT as isize);
const EACCES: isize = -(canq_common::syscall::EACCES as isize);
const EINVAL: isize = -(canq_common::syscall::EINVAL as isize);
const ELOOP: isize = -(canq_common::syscall::ELOOP as isize);
const ENAMETOOLONG: isize = -(canq_common::syscall::ENAMETOOLONG as isize);
const ENOTDIR: isize = -(canq_common::syscall::ENOTDIR as isize);
const EISDIR: isize = -(canq_common::syscall::EISDIR as isize);
const EROFS: isize = -(canq_common::syscall::EROFS as isize);
const EEXIST: isize = -(canq_common::syscall::EEXIST as isize);
const EXDEV: isize = -(canq_common::syscall::EXDEV as isize);
const EOPNOTSUPP: isize = -(canq_common::syscall::EOPNOTSUPP as isize);

const O_WRONLY: u32 = canq_common::syscall::O_WRONLY;
const O_RDWR: u32 = canq_common::syscall::O_RDWR;
const O_CREAT: u32 = canq_common::syscall::O_CREAT;
const O_EXCL: u32 = canq_common::syscall::O_EXCL;
const O_TRUNC: u32 = canq_common::syscall::O_TRUNC;
const O_DIRECTORY: u32 = canq_common::syscall::O_DIRECTORY;
const O_NOFOLLOW: u32 = canq_common::syscall::O_NOFOLLOW;

const SYS_FB_TARGET: &[u8] = b"../../devices/platform/ramfb/graphics/fb0";
const SYS_FB_SUBSYSTEM_TARGET: &[u8] = b"../../../../bus/platform";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirKind {
    Init,
    Tmp,
    Run,
    Shm,
    Dev,
    Pts,
    Proc,
    Persist,
    Sys,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MemStore {
    Tmp,
    Persist,
    Run,
    Shm,
}

impl MemStore {
    pub fn store(self) -> &'static tmpfs::Store {
        match self {
            MemStore::Tmp => &tmpfs::TMP,
            MemStore::Persist => &tmpfs::PERSIST,
            MemStore::Run => &tmpfs::RUN,
            MemStore::Shm => &tmpfs::SHM,
        }
    }
}

fn mem_store(kind: DirKind) -> Option<MemStore> {
    match kind {
        DirKind::Tmp => Some(MemStore::Tmp),
        DirKind::Run => Some(MemStore::Run),
        DirKind::Shm => Some(MemStore::Shm),
        DirKind::Persist => Some(MemStore::Persist),
        _ => None,
    }
}

static MOUNTS: MountTable<DirKind, 9> = MountTable::new([
    Mount::new(b"/tmp", DirKind::Tmp),
    Mount::new(b"/dev/shm", DirKind::Shm),
    Mount::new(b"/dev/pts", DirKind::Pts),
    Mount::new(b"/dev", DirKind::Dev),
    Mount::new(b"/proc", DirKind::Proc),
    Mount::new(b"/persist", DirKind::Persist),
    Mount::new(b"/run", DirKind::Run),
    Mount::new(b"/sys", DirKind::Sys),
    Mount::new(b"/", DirKind::Init),
]);

#[derive(Clone, Copy)]
pub enum Node {
    InitFile {
        data: &'static [u8],
        ino: u64,
        mode: u32,
    },
    MemFile {
        store: MemStore,
        index: usize,
    },
    MemLink {
        store: MemStore,
        index: usize,
    },
    UnixSocket,
    Dev(devfs::Dev),
    ProcFile(procfs::File),
    ProcLink(procfs::Link),
    SysLink(&'static [u8]),
    Dir(DirKind),
}

impl Node {
    pub fn is_dir(self) -> bool {
        matches!(self, Node::Dir(_))
    }

}

pub type Stat = NodeStat;

/// Normalize `path` relative to `base` into an absolute path with no `.` or
/// `..` components and no duplicate slashes.
pub fn normalize(base: &[u8], path: &[u8], out: &mut [u8; 128]) -> Result<usize, isize> {
    let mut tmp = [0u8; 128];
    let n = if path.first() == Some(&b'/') {
        if path.len() > tmp.len() {
            return Err(ENAMETOOLONG);
        }
        tmp[..path.len()].copy_from_slice(path);
        path.len()
    } else {
        let base = if base.is_empty() { b"/" } else { base };
        if base.len() + 1 + path.len() > tmp.len() {
            return Err(ENAMETOOLONG);
        }
        tmp[..base.len()].copy_from_slice(base);
        let mut n = base.len();
        if tmp[n - 1] != b'/' {
            tmp[n] = b'/';
            n += 1;
        }
        tmp[n..n + path.len()].copy_from_slice(path);
        n + path.len()
    };

    canq_common::path::normalize(&tmp[..n], out).ok_or(ENAMETOOLONG)
}

fn inode_of(path: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in path {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    0x6000_0000_0000_0000 | (hash & 0x0fff_ffff)
}

fn dev_of(kind: DirKind) -> u32 {
    match kind {
        DirKind::Init => 1,
        DirKind::Tmp => 2,
        DirKind::Dev => 3,
        DirKind::Proc => 4,
        DirKind::Persist => 5,
        DirKind::Run => 6,
        DirKind::Shm => 7,
        DirKind::Sys => 8,
        DirKind::Pts => 9,
    }
}

fn resolve_mem(store: MemStore, kind: DirKind, rel: &[u8]) -> Option<Node> {
    if rel.is_empty() {
        return Some(Node::Dir(kind));
    }
    let backend = store.store();
    match backend.lookup(rel) {
        Some((index, tmpfs::Kind::File)) => Some(Node::MemFile { store, index }),
        Some((index, tmpfs::Kind::Link)) => Some(Node::MemLink { store, index }),
        Some((_, tmpfs::Kind::Dir)) => Some(Node::Dir(kind)),
        None if backend.is_dir(rel) => Some(Node::Dir(kind)),
        None => None,
    }
}

fn resolve_proc(rel: &[u8]) -> Option<Node> {
    match procfs::lookup(rel) {
        Some(procfs::Node::File(file)) => Some(Node::ProcFile(file)),
        Some(procfs::Node::Link(link)) => Some(Node::ProcLink(link)),
        Some(procfs::Node::Dir) => Some(Node::Dir(DirKind::Proc)),
        None => None,
    }
}

/// Resolve one mount-local path without following a final symlink.
fn resolve_exact(path: &[u8]) -> Option<Node> {
    let rel = path.strip_prefix(b"/").unwrap_or(path);
    if rel.is_empty() {
        return Some(Node::Dir(DirKind::Init));
    }
    if unix_socket::path_bound(path) {
        return Some(Node::UnixSocket);
    }

    let (kind, rest) = MOUNTS.lookup(path)?;
    let local = &path[rest..];
    match kind {
        DirKind::Init => {
            if let Some((data, ino, mode)) = fs::lookup_full(local) {
                return Some(Node::InitFile { data, ino, mode });
            }
            if fs::is_dir(local) {
                return Some(Node::Dir(DirKind::Init));
            }
            None
        }
        DirKind::Tmp | DirKind::Run | DirKind::Shm | DirKind::Persist => {
            resolve_mem(mem_store(kind)?, kind, local)
        }
        DirKind::Dev => {
            if local.is_empty() {
                Some(Node::Dir(DirKind::Dev))
            } else {
                devfs::lookup(local).map(Node::Dev)
            }
        }
        DirKind::Pts => {
            if local.is_empty() {
                return Some(Node::Dir(DirKind::Pts));
            }
            let mut number = 0usize;
            let mut digits = 0usize;
            for &byte in local {
                if !byte.is_ascii_digit() {
                    return None;
                }
                number = number.checked_mul(10)?.checked_add((byte - b'0') as usize)?;
                digits += 1;
            }
            if digits != 0 && number < crate::pty::MAX_PTYS {
                Some(Node::Dev(devfs::Dev::PtySlave(number)))
            } else {
                None
            }
        }
        DirKind::Proc => {
            if local.is_empty() {
                Some(Node::Dir(DirKind::Proc))
            } else {
                resolve_proc(local)
            }
        }
        // Minimal sysfs shape needed by Xorg's fbdev driver: it verifies that
        // /sys/class/graphics/fb0 exists and readlinks to a non-PCI device.
        DirKind::Sys => match path {
            b"/sys" | b"/sys/class" | b"/sys/class/graphics" => Some(Node::Dir(DirKind::Sys)),
            b"/sys/class/graphics/fb0/device" => Some(Node::Dir(DirKind::Sys)),
            b"/sys/class/graphics/fb0" => Some(Node::SysLink(SYS_FB_TARGET)),
            b"/sys/class/graphics/fb0/device/subsystem" => {
                Some(Node::SysLink(SYS_FB_SUBSYSTEM_TARGET))
            }
            _ => None,
        },
    }
}

fn readlink_node(node: Node, out: &mut [u8; 128]) -> Result<usize, isize> {
    match node {
        Node::MemLink { store, index } => store.store().readlink_index(index, out),
        Node::ProcLink(link) => procfs::readlink(link, out),
        Node::SysLink(target) => {
            out[..target.len()].copy_from_slice(target);
            Ok(target.len())
        }
        _ => Err(EISDIR),
    }
}

fn copy_path(out: &mut [u8; 64], path: &[u8]) {
    out.fill(0);
    let n = core::cmp::min(out.len(), path.len());
    out[..n].copy_from_slice(&path[..n]);
}

struct ResolveOps;

fn map_resolve_error(error: ResolveError) -> isize {
    -(error.errno() as isize)
}

impl PathOps for ResolveOps {
    type Node = Node;

    fn lookup_exact(&self, path: &[u8]) -> Option<Node> {
        resolve_exact(path)
    }

    fn is_dir(&self, node: Node) -> bool {
        node.is_dir()
    }

    fn is_symlink(&self, node: Node) -> bool {
        matches!(
            node,
            Node::MemLink { .. } | Node::ProcLink(_) | Node::SysLink(_)
        )
    }

    fn readlink(&self, node: Node, out: &mut [u8; MAX_PATH]) -> Option<usize> {
        let mut target = [0u8; 128];
        let len = readlink_node(node, &mut target).ok()?;
        out[..len].copy_from_slice(&target[..len]);
        Some(len)
    }

    fn lexical_only(&self, path: &[u8]) -> bool {
        path == b"/sys" || path.starts_with(b"/sys/")
    }
}

/// Resolve `path`, optionally following a final symlink, and report the
/// canonical path (needed when opening a symlinked directory).
pub fn resolve_into(path: &[u8], follow: bool, out: &mut [u8; 64]) -> Result<Node, isize> {
    let mut canon = [0u8; MAX_PATH];
    let (node, len) =
        canq_common::vfs::resolve(&ResolveOps, path, follow, &mut canon).map_err(map_resolve_error)?;
    copy_path(out, &canon[..len]);
    Ok(node)
}

pub fn resolve(path: &[u8], follow: bool) -> Result<Node, isize> {
    let mut out = [0u8; 64];
    resolve_into(path, follow, &mut out)
}

pub fn is_dir(path: &[u8]) -> bool {
    matches!(resolve(path, true), Ok(Node::Dir(_)))
}

pub fn exists(path: &[u8]) -> bool {
    resolve(path, true).is_ok()
}

fn mem_dev(store: MemStore) -> u64 {
    match store {
        MemStore::Tmp => 2,
        MemStore::Persist => 5,
        MemStore::Run => 6,
        MemStore::Shm => 7,
    }
}

fn stat_node(node: Node, path: &[u8]) -> Stat {
    match node {
        Node::InitFile { data, ino, mode } => Stat::new(mode, data.len() as u64, ino, 1),
        Node::MemFile { store, index } => Stat::new(
            store.store().mode(index),
            store.store().len(index).unwrap_or(0) as u64,
            store.store().inode(index).unwrap_or(0x1000 + index as u64),
            mem_dev(store),
        ),
        Node::MemLink { store, index } => Stat::new(
            0o120777,
            store.store().len(index).unwrap_or(0) as u64,
            store.store().inode(index).unwrap_or(0x1000 + index as u64),
            mem_dev(store),
        ),
        Node::UnixSocket => Stat::new(0o140777, 0, inode_of(path), 2),
        Node::Dev(dev) => Stat::new(devfs::mode(dev), 0, devfs::inode(dev), 3),
        Node::ProcFile(file) => Stat::new(0o100444, procfs::len(file) as u64, inode_of(path), 4),
        Node::ProcLink(link) => {
            let mut target = [0u8; 128];
            let size = procfs::readlink(link, &mut target).unwrap_or(0);
            Stat::new(0o120777, size as u64, inode_of(path), 4)
        }
        Node::SysLink(target) => Stat::new(0o120777, target.len() as u64, inode_of(path), 8),
        Node::Dir(kind) => Stat::new(0o040755, 4096, inode_of(path), dev_of(kind) as u64),
    }
}

pub fn stat(path: &[u8], follow: bool) -> Result<Stat, isize> {
    let node = resolve(path, follow)?;
    Ok(stat_node(node, path))
}

pub struct Opened {
    pub node: Node,
    pub path: [u8; 64],
    pub path_len: usize,
}

fn opened(node: Node, path: &[u8; 64]) -> Opened {
    let path_len = path.iter().position(|&byte| byte == 0).unwrap_or(path.len());
    Opened {
        node,
        path: *path,
        path_len,
    }
}

/// Open a path, applying `O_CREAT` only inside `/tmp`.
pub fn open(path: &[u8], flags: u32) -> Result<Opened, isize> {
    if flags & O_DIRECTORY != 0 && !is_dir(path) {
        return Err(ENOTDIR);
    }
    if unix_socket::path_bound(path) {
        return Err(EACCES);
    }
    let follow = flags & O_NOFOLLOW == 0;
    let mut resolved = [0u8; 64];
    let node = match resolve_into(path, follow, &mut resolved) {
        Ok(node) => node,
        Err(ENOENT) if flags & O_CREAT != 0 => {
            let create: Option<(MemStore, Result<usize, isize>)> =
                if path.strip_prefix(b"/tmp/").is_some() {
                    Some((MemStore::Tmp, tmpfs::TMP.open(path, flags)))
                } else if path.strip_prefix(b"/persist/").is_some() {
                    Some((MemStore::Persist, tmpfs::PERSIST.open(path, flags)))
                } else if path.strip_prefix(b"/run/").is_some() {
                    Some((MemStore::Run, tmpfs::RUN.open(path, flags)))
                } else if path.strip_prefix(b"/dev/shm/").is_some() {
                    Some((MemStore::Shm, tmpfs::SHM.open(path, flags)))
                } else {
                    None
                };
            if let Some((store, result)) = create {
                let index = result?;
                copy_path(&mut resolved, path);
                return Ok(opened(Node::MemFile { store, index }, &resolved));
            }
            return Err(EROFS);
        }
        Err(error) => return Err(error),
    };
    match node {
        Node::Dir(_) if flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC) != 0 => Err(EISDIR),
        Node::Dir(_) => Ok(opened(node, &resolved)),
        Node::InitFile { .. } if flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC) != 0 => {
            Err(EROFS)
        }
        Node::InitFile { .. } => Ok(opened(node, &resolved)),
        Node::MemFile { store, index } => {
            if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
                return Err(EEXIST);
            }
            let index = store.store().open_index(index, flags)?;
            Ok(opened(Node::MemFile { store, index }, &resolved))
        }
        Node::MemLink { .. } | Node::ProcLink(_) | Node::SysLink(_) => Err(ELOOP),
        Node::UnixSocket => Err(EACCES),
        Node::Dev(dev) => Ok(opened(Node::Dev(dev), &resolved)),
        Node::ProcFile(file) => Ok(opened(Node::ProcFile(file), &resolved)),
    }
}

pub fn dir_entry(path: &[u8], kind: DirKind, index: usize) -> Option<fs::DirEntry> {
    match kind {
        DirKind::Init => {
            if let Some(entry) = fs::dir_entry(path, index) {
                return Some(entry);
            }
            let base = fs::dir_entry_count(path);
            let slot = index.checked_sub(base)?;
            if path != b"/" && !path.is_empty() {
                return None;
            }
            let (name, _) = MOUNTS.children(b"/").nth(slot)?;
            let mut entry = fs::DirEntry {
                name: [0; 64],
                name_len: name.len(),
                ino: inode_of(name),
                mode: 0o040755,
            };
            entry.name[..name.len()].copy_from_slice(name);
            Some(entry)
        }
        DirKind::Tmp => tmpfs::TMP.dir_entry(path, index),
        DirKind::Run => tmpfs::RUN.dir_entry(path, index),
        DirKind::Shm => tmpfs::SHM.dir_entry(path, index),
        DirKind::Persist => tmpfs::PERSIST.dir_entry(path, index),
        DirKind::Dev => {
            if let Some(slot) = index.checked_sub(devfs::ENTRIES.len()) {
                let (name, _) = MOUNTS.children(b"/dev").nth(slot)?;
                let mut entry = fs::DirEntry {
                    name: [0; 64],
                    name_len: name.len(),
                    ino: inode_of(name),
                    mode: 0o040755,
                };
                entry.name[..name.len()].copy_from_slice(name);
                return Some(entry);
            }
            let (name, dev) = devfs::entry(index)?;
            let mut entry = fs::DirEntry {
                name: [0; 64],
                name_len: name.len(),
                ino: devfs::inode(dev),
                mode: devfs::mode(dev),
            };
            entry.name[..name.len()].copy_from_slice(name);
            Some(entry)
        }
        DirKind::Pts => {
            if !crate::pty::exists(index) {
                return None;
            }
            let mut digits = [0u8; 20];
            let mut value = index;
            let mut i = digits.len();
            if value == 0 {
                i -= 1;
                digits[i] = b'0';
            }
            while value != 0 {
                i -= 1;
                digits[i] = b'0' + (value % 10) as u8;
                value /= 10;
            }
            let n = digits.len() - i;
            let mut entry = fs::DirEntry {
                name: [0; 64],
                name_len: n,
                ino: crate::devfs::inode(crate::devfs::Dev::PtySlave(index)),
                mode: 0o020620,
            };
            entry.name[..n].copy_from_slice(&digits[i..]);
            Some(entry)
        }
        DirKind::Proc => {
            let rel = path
                .strip_prefix(b"/proc")
                .unwrap_or(path)
                .strip_prefix(b"/")
                .unwrap_or(b"");
            procfs::dir_entry(rel, index)
        }
        DirKind::Sys => {
            let (name, mode) = match path {
                b"/sys" | b"sys" if index == 0 => (b"class".as_slice(), 0o040755),
                b"/sys/class" | b"sys/class" if index == 0 => (b"graphics".as_slice(), 0o040755),
                b"/sys/class/graphics" | b"sys/class/graphics" if index == 0 => {
                    (b"fb0".as_slice(), 0o120777)
                }
                _ => return None,
            };
            let mut entry = fs::DirEntry {
                name: [0; 64],
                name_len: name.len(),
                ino: inode_of(name),
                mode,
            };
            entry.name[..name.len()].copy_from_slice(name);
            Some(entry)
        }
    }
}

pub fn readlink(path: &[u8], out: &mut [u8]) -> Result<usize, isize> {
    match resolve(path, false)? {
        Node::MemLink { store, index } => store.store().readlink_index(index, out),
        Node::ProcLink(link) => procfs::readlink(link, out),
        Node::SysLink(target) => {
            out[..target.len()].copy_from_slice(target);
            Ok(target.len())
        }
        _ => Err(EINVAL),
    }
}

pub fn with_file<R>(path: &[u8], f: impl FnOnce(&[u8]) -> R) -> Result<R, isize> {
    match resolve(path, true)? {
        Node::InitFile { data, .. } => Ok(f(data)),
        Node::MemFile { store, index } => store.store().with_file_index(index, f),
        Node::Dir(_) => Err(EISDIR),
        _ => Err(EACCES),
    }
}

pub fn unlink(path: &[u8], flags: u32) -> Result<(), isize> {
    const AT_REMOVEDIR: u32 = canq_common::syscall::AT_REMOVEDIR;
    if unix_socket::path_bound(path) {
        if flags & AT_REMOVEDIR != 0 {
            return Err(ENOTDIR);
        }
        unix_socket::unbind(path);
        return Ok(());
    }
    let node = resolve(path, false)?;
    if node.is_dir() && flags & AT_REMOVEDIR == 0 {
        return Err(EISDIR);
    }
    if !node.is_dir() && flags & AT_REMOVEDIR != 0 {
        return Err(ENOTDIR);
    }
    if path.strip_prefix(b"/tmp/").is_some() {
        return tmpfs::unlink(path);
    }
    if path.strip_prefix(b"/persist/").is_some() {
        return tmpfs::PERSIST.unlink(path);
    }
    if path.strip_prefix(b"/run/").is_some() {
        return tmpfs::RUN.unlink(path);
    }
    if path.strip_prefix(b"/dev/shm/").is_some() {
        return tmpfs::SHM.unlink(path);
    }
    Err(EROFS)
}

pub fn link(old: &[u8], new: &[u8]) -> Result<(), isize> {
    let old_tmp = old.strip_prefix(b"/tmp/").is_some();
    let new_tmp = new.strip_prefix(b"/tmp/").is_some();
    if old_tmp && new_tmp {
        return tmpfs::TMP.link(old, new);
    }
    let old_run = old.strip_prefix(b"/run/").is_some();
    let new_run = new.strip_prefix(b"/run/").is_some();
    if old_run && new_run {
        return tmpfs::RUN.link(old, new);
    }
    let old_shm = old.strip_prefix(b"/dev/shm/").is_some();
    let new_shm = new.strip_prefix(b"/dev/shm/").is_some();
    if old_shm && new_shm {
        return tmpfs::SHM.link(old, new);
    }
    if old.strip_prefix(b"/persist/").is_some() && new.strip_prefix(b"/persist/").is_some() {
        return Err(EOPNOTSUPP);
    }
    Err(EXDEV)
}

pub fn rename(old: &[u8], new: &[u8]) -> Result<(), isize> {
    if old.strip_prefix(b"/tmp/").is_some() && new.strip_prefix(b"/tmp/").is_some() {
        return tmpfs::rename(old, new);
    }
    if old.strip_prefix(b"/persist/").is_some() && new.strip_prefix(b"/persist/").is_some() {
        return tmpfs::PERSIST.rename(old, new);
    }
    if old.strip_prefix(b"/run/").is_some() && new.strip_prefix(b"/run/").is_some() {
        return tmpfs::RUN.rename(old, new);
    }
    if old.strip_prefix(b"/dev/shm/").is_some() && new.strip_prefix(b"/dev/shm/").is_some() {
        return tmpfs::SHM.rename(old, new);
    }
    Err(EROFS)
}

pub fn mkdir(path: &[u8]) -> Result<(), isize> {
    // Existing paths return EEXIST even on read-only mounts; tools such as
    // `mkdir -p` probe parents and rely on this.
    if resolve(path, false).is_ok() {
        return Err(EEXIST);
    }
    if path.strip_prefix(b"/tmp/").is_some() {
        return tmpfs::mkdir(path);
    }
    if path.strip_prefix(b"/persist/").is_some() {
        return tmpfs::PERSIST.mkdir(path);
    }
    if path.strip_prefix(b"/run/").is_some() {
        return tmpfs::RUN.mkdir(path);
    }
    if path.strip_prefix(b"/dev/shm/").is_some() {
        return tmpfs::SHM.mkdir(path);
    }
    Err(EROFS)
}

pub fn symlink(path: &[u8], target: &[u8]) -> Result<(), isize> {
    if resolve(path, false).is_ok() {
        return Err(EEXIST);
    }
    if path.strip_prefix(b"/tmp/").is_some() {
        return tmpfs::symlink(path, target);
    }
    if path.strip_prefix(b"/persist/").is_some() {
        return tmpfs::PERSIST.symlink(path, target);
    }
    if path.strip_prefix(b"/run/").is_some() {
        return tmpfs::RUN.symlink(path, target);
    }
    if path.strip_prefix(b"/dev/shm/").is_some() {
        return tmpfs::SHM.symlink(path, target);
    }
    Err(EROFS)
}
