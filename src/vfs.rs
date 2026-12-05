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

use crate::devfs;
use crate::fs;
use crate::procfs;
use crate::tmpfs;
use crate::unix_socket;

const ENOENT: isize = -2;
const EACCES: isize = -13;
const EINVAL: isize = -22;
const ELOOP: isize = -40;
const ENAMETOOLONG: isize = -36;
const ENOTDIR: isize = -20;
const EISDIR: isize = -21;
const EROFS: isize = -30;
const EEXIST: isize = -17;
const EXDEV: isize = -18;
const EOPNOTSUPP: isize = -95;

const O_WRONLY: u32 = 1;
const O_RDWR: u32 = 2;
const O_CREAT: u32 = 0x40;
const O_EXCL: u32 = 0x80;
const O_TRUNC: u32 = 0x200;
const O_DIRECTORY: u32 = 0x0001_0000;
const O_NOFOLLOW: u32 = 0x0002_0000;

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

#[derive(Clone, Copy)]
pub struct Stat {
    pub mode: u32,
    pub size: usize,
    pub ino: u64,
    pub dev: u32,
}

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

    out[0] = b'/';
    let mut olen = 1usize;
    let mut i = 0usize;
    while i < n {
        while i < n && tmp[i] == b'/' {
            i += 1;
        }
        let start = i;
        while i < n && tmp[i] != b'/' {
            i += 1;
        }
        let comp = &tmp[start..i];
        if comp.is_empty() || comp == b"." {
            continue;
        }
        if comp == b".." {
            while olen > 1 && out[olen - 1] != b'/' {
                olen -= 1;
            }
            if olen > 1 {
                olen -= 1;
            }
            continue;
        }
        if olen > 1 {
            out[olen] = b'/';
            olen += 1;
        }
        if olen + comp.len() > out.len() {
            return Err(ENAMETOOLONG);
        }
        out[olen..olen + comp.len()].copy_from_slice(comp);
        olen += comp.len();
    }
    Ok(olen)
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
    if rel == b"tmp" {
        return Some(Node::Dir(DirKind::Tmp));
    }
    if let Some(rest) = rel.strip_prefix(b"tmp/") {
        return resolve_mem(MemStore::Tmp, DirKind::Tmp, rest);
    }
    if rel == b"run" {
        return Some(Node::Dir(DirKind::Run));
    }
    if let Some(rest) = rel.strip_prefix(b"run/") {
        return resolve_mem(MemStore::Run, DirKind::Run, rest);
    }
    if rel == b"dev/shm" {
        return Some(Node::Dir(DirKind::Shm));
    }
    if let Some(rest) = rel.strip_prefix(b"dev/shm/") {
        return resolve_mem(MemStore::Shm, DirKind::Shm, rest);
    }
    if rel == b"dev" {
        return Some(Node::Dir(DirKind::Dev));
    }
    if rel == b"dev/pts" {
        return Some(Node::Dir(DirKind::Pts));
    }
    if let Some(rest) = rel.strip_prefix(b"dev/") {
        if let Some(dev) = devfs::lookup(rest) {
            return Some(Node::Dev(dev));
        }
    }
    if rel == b"proc" {
        return Some(Node::Dir(DirKind::Proc));
    }
    if let Some(rest) = rel.strip_prefix(b"proc/") {
        return resolve_proc(rest);
    }
    // Minimal sysfs shape needed by Xorg's fbdev driver: it verifies that
    // /sys/class/graphics/fb0 exists and readlinks to a non-PCI device.
    if rel == b"sys" || rel == b"sys/class" || rel == b"sys/class/graphics" {
        return Some(Node::Dir(DirKind::Sys));
    }
    if rel == b"sys/class/graphics/fb0/device" {
        return Some(Node::Dir(DirKind::Sys));
    }
    if rel == b"sys/class/graphics/fb0" {
        return Some(Node::SysLink(SYS_FB_TARGET));
    }
    if rel == b"sys/class/graphics/fb0/device/subsystem" {
        return Some(Node::SysLink(SYS_FB_SUBSYSTEM_TARGET));
    }
    if rel == b"persist" {
        return Some(Node::Dir(DirKind::Persist));
    }
    if let Some(rest) = rel.strip_prefix(b"persist/") {
        return resolve_mem(MemStore::Persist, DirKind::Persist, rest);
    }
    if unix_socket::path_bound(path) {
        return Some(Node::UnixSocket);
    }
    if let Some((data, ino, mode)) = fs::lookup_full(rel) {
        return Some(Node::InitFile { data, ino, mode });
    }
    if fs::is_dir(rel) {
        return Some(Node::Dir(DirKind::Init));
    }
    None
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

/// Resolve `path`, optionally following a final symlink, and report the
/// canonical path (needed when opening a symlinked directory).
pub fn resolve_into(path: &[u8], follow: bool, out: &mut [u8; 64]) -> Result<Node, isize> {
    let mut buf = [0u8; 128];
    let mut len = normalize(b"", path, &mut buf)?;
    // The synthetic sysfs tree is lexical; following its fabricated fb0 link
    // would require the device tree behind it to exist.
    if buf[..len].starts_with(b"/sys/") || buf[..len] == *b"/sys" {
        return resolve_exact(&buf[..len]).ok_or(ENOENT);
    }
    let mut depth = 0;
    'restart: loop {
        let mut i = 1usize;
        let mut last = Node::Dir(DirKind::Init);
        while i <= len {
            let start = i;
            while i < len && buf[i] != b'/' {
                i += 1;
            }
            let end = i;
            if end == start {
                if len <= 1 {
                    copy_path(out, b"/");
                    return Ok(Node::Dir(DirKind::Init));
                }
                i += 1;
                continue;
            }
            let node = resolve_exact(&buf[..end]).ok_or(ENOENT)?;
            if matches!(
                node,
                Node::MemLink { .. } | Node::ProcLink(_) | Node::SysLink(_)
            ) {
                if end == len && !follow {
                    copy_path(out, &buf[..len]);
                    return Ok(node);
                }
                let mut target = [0u8; 128];
                let target_len = readlink_node(node, &mut target)?;
                let mut joined = [0u8; 128];
                let mut j;
                if target[0] == b'/' {
                    joined[..target_len].copy_from_slice(&target[..target_len]);
                    j = target_len;
                } else {
                    let parent_end = if start <= 1 { 0 } else { start - 1 };
                    joined[..parent_end].copy_from_slice(&buf[..parent_end]);
                    j = parent_end;
                    if parent_end > 0 {
                        joined[j] = b'/';
                        j += 1;
                    }
                    joined[j..j + target_len].copy_from_slice(&target[..target_len]);
                    j += target_len;
                }
                let rest = &buf[end..len];
                if j + rest.len() >= joined.len() {
                    return Err(ENAMETOOLONG);
                }
                joined[j..j + rest.len()].copy_from_slice(rest);
                len = normalize(b"", &joined[..j + rest.len()], &mut buf)?;
                depth += 1;
                if depth > 8 {
                    return Err(ELOOP);
                }
                continue 'restart;
            }
            if end < len && !node.is_dir() {
                return Err(ENOTDIR);
            }
            last = node;
            if end == len {
                copy_path(out, &buf[..len]);
                return Ok(last);
            }
            i = end + 1;
        }
        return Ok(last);
    }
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

fn stat_node(node: Node, path: &[u8]) -> Stat {
    match node {
        Node::InitFile { data, ino, mode } => Stat {
            mode,
            size: data.len(),
            ino,
            dev: 1,
        },
        Node::MemFile { store, index } => Stat {
            mode: store.store().mode(index),
            size: store.store().len(index).unwrap_or(0),
            ino: store.store().inode(index).unwrap_or(0x1000 + index as u64),
            dev: match store {
                MemStore::Tmp => 2,
                MemStore::Persist => 5,
                MemStore::Run => 6,
                MemStore::Shm => 7,
            },
        },
        Node::MemLink { store, index } => Stat {
            mode: 0o120777,
            size: store.store().len(index).unwrap_or(0),
            ino: store.store().inode(index).unwrap_or(0x1000 + index as u64),
            dev: match store {
                MemStore::Tmp => 2,
                MemStore::Persist => 5,
                MemStore::Run => 6,
                MemStore::Shm => 7,
            },
        },
        Node::UnixSocket => Stat {
            mode: 0o140777,
            size: 0,
            ino: inode_of(path),
            dev: 2,
        },
        Node::Dev(dev) => Stat {
            mode: devfs::mode(dev),
            size: 0,
            ino: devfs::inode(dev),
            dev: 3,
        },
        Node::ProcFile(file) => Stat {
            mode: 0o100444,
            size: procfs::len(file),
            ino: inode_of(path),
            dev: 4,
        },
        Node::ProcLink(link) => {
            let mut target = [0u8; 128];
            let size = procfs::readlink(link, &mut target).unwrap_or(0);
            Stat {
                mode: 0o120777,
                size,
                ino: inode_of(path),
                dev: 4,
            }
        }
        Node::SysLink(target) => Stat {
            mode: 0o120777,
            size: target.len(),
            ino: inode_of(path),
            dev: 8,
        },
        Node::Dir(kind) => Stat {
            mode: 0o040755,
            size: 4096,
            ino: inode_of(path),
            dev: dev_of(kind),
        },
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
            let mounts: [&[u8]; 5] = [b"tmp", b"dev", b"proc", b"persist", b"run"];
            let slot = index.checked_sub(base)?;
            let name = *mounts.get(slot)?;
            if path != b"/" && !path.is_empty() {
                return None;
            }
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
            if index == devfs::ENTRIES.len() {
                let mut entry = fs::DirEntry {
                    name: [0; 64],
                    name_len: 3,
                    ino: inode_of(b"shm"),
                    mode: 0o040755,
                };
                entry.name[..3].copy_from_slice(b"shm");
                return Some(entry);
            }
            if index == devfs::ENTRIES.len() + 1 {
                let mut entry = fs::DirEntry {
                    name: [0; 64],
                    name_len: 3,
                    ino: inode_of(b"pts"),
                    mode: 0o040755,
                };
                entry.name[..3].copy_from_slice(b"pts");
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
    const AT_REMOVEDIR: u32 = 0x200;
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
