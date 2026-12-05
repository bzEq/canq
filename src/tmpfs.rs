//! Tiny writable in-memory filesystem for compiler output and shell tests.
//!
//! The pool is intentionally small and fixed.  Names are relative to `/tmp`
//! and may contain `/`, so nested directories work without allocating inodes:
//! an explicit directory entry creates an empty directory, while a file such
//! as `a/b` also implies the directory `a`.  Symlinks store their target in
//! the same per-entry data slot.

use crate::sync::IrqSpinLock;

const MAX_FILES: usize = 16;
const NAME_MAX: usize = 64;
const FILE_CAP: usize = 64 * 1024;
const POOL_SIZE: usize = MAX_FILES * FILE_CAP;

const ENOENT: isize = -2;
const EACCES: isize = -13;
const EEXIST: isize = -17;
const EISDIR: isize = -21;
const EINVAL: isize = -22;
const ENOSPC: isize = -28;
const ENOTEMPTY: isize = -39;
const ELOOP: isize = -40;

const O_WRONLY: u32 = 1;
const O_RDWR: u32 = 2;
const O_CREAT: u32 = 0x40;
const O_TRUNC: u32 = 0x200;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Link,
}

#[derive(Clone, Copy)]
struct Entry {
    used: bool,
    kind: Kind,
    name_len: usize,
    name: [u8; NAME_MAX],
    len: usize,
}

const EMPTY: Entry = Entry {
    used: false,
    kind: Kind::File,
    name_len: 0,
    name: [0; NAME_MAX],
    len: 0,
};

struct TmpFs {
    entries: [Entry; MAX_FILES],
    data: [u8; POOL_SIZE],
}

const fn new_fs() -> TmpFs {
    TmpFs {
        entries: [EMPTY; MAX_FILES],
        data: [0; POOL_SIZE],
    }
}

static TMPFS: IrqSpinLock<TmpFs> = IrqSpinLock::new(new_fs());

/// Normalize a path below `/tmp`; accepts `/tmp/foo`, `tmp/foo` and `foo`.
fn rel(path: &[u8]) -> &[u8] {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    if path == b"tmp" {
        return b"";
    }
    path.strip_prefix(b"tmp/").unwrap_or(path)
}

fn find(entries: &[Entry; MAX_FILES], path: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < MAX_FILES {
        if entries[i].used
            && entries[i].name_len == path.len()
            && &entries[i].name[..path.len()] == path
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parent(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&byte| byte == b'/') {
        Some(0) => b"",
        Some(pos) => &name[..pos],
        None => b"",
    }
}


/// True if `path` is a directory: empty (the tmpfs root), an explicit
/// directory entry, or a parent implied by a deeper name.
fn is_dir_locked(fs: &TmpFs, path: &[u8]) -> bool {
    if path.is_empty() {
        return true;
    }
    if let Some(index) = find(&fs.entries, path) {
        return fs.entries[index].kind == Kind::Dir;
    }
    let mut i = 0;
    while i < MAX_FILES {
        if fs.entries[i].used {
            let name = &fs.entries[i].name[..fs.entries[i].name_len];
            if name.len() > path.len() && &name[..path.len()] == path && name[path.len()] == b'/'
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn insert(fs: &mut TmpFs, path: &[u8], kind: Kind, len: usize) -> Result<usize, isize> {
    if path.is_empty() || path.len() > NAME_MAX {
        return Err(EINVAL);
    }
    if find(&fs.entries, path).is_some() {
        return Err(EEXIST);
    }
    if !is_dir_locked(fs, parent(path)) {
        return Err(ENOENT);
    }
    let mut index = 0;
    while index < MAX_FILES && fs.entries[index].used {
        index += 1;
    }
    if index == MAX_FILES {
        return Err(ENOSPC);
    }
    let mut entry = EMPTY;
    entry.used = true;
    entry.kind = kind;
    entry.name_len = path.len();
    entry.name[..path.len()].copy_from_slice(path);
    entry.len = len;
    fs.data[index * FILE_CAP..][..FILE_CAP].fill(0);
    fs.entries[index] = entry;
    Ok(index)
}

/// Look up an entry and its kind without following a final symlink.
pub fn lookup(path: &[u8]) -> Option<(usize, Kind)> {
    let path = rel(path);
    let fs = TMPFS.lock();
    find(&fs.entries, path).map(|index| (index, fs.entries[index].kind))
}

pub fn kind(index: usize) -> Option<Kind> {
    let fs = TMPFS.lock();
    if index < MAX_FILES && fs.entries[index].used {
        Some(fs.entries[index].kind)
    } else {
        None
    }
}

pub fn mode(index: usize) -> u32 {
    match kind(index) {
        Some(Kind::Dir) => 0o040755,
        Some(Kind::Link) => 0o120777,
        _ => 0o100644,
    }
}

/// Open or create a regular file.  Returns the entry index.
pub fn open(path: &[u8], flags: u32) -> Result<usize, isize> {
    let path = rel(path);
    if path.is_empty() {
        return Err(EISDIR);
    }
    let writable = flags & (O_WRONLY | O_RDWR) != 0;
    let mut fs = TMPFS.lock();
    if let Some(index) = find(&fs.entries, path) {
        match fs.entries[index].kind {
            Kind::Dir => return Err(EISDIR),
            Kind::Link => return Err(ELOOP),
            Kind::File => {}
        }
        if flags & O_TRUNC != 0 {
            if !writable {
                return Err(EACCES);
            }
            fs.entries[index].len = 0;
        }
        return Ok(index);
    }
    if flags & O_CREAT == 0 {
        return Err(ENOENT);
    }
    insert(&mut fs, path, Kind::File, 0)
}

/// Open an already-resolved regular file, applying truncation.
pub fn open_index(index: usize, flags: u32) -> Result<usize, isize> {
    let writable = flags & (O_WRONLY | O_RDWR) != 0;
    let mut fs = TMPFS.lock();
    if index >= MAX_FILES || !fs.entries[index].used {
        return Err(ENOENT);
    }
    if fs.entries[index].kind != Kind::File {
        return Err(EISDIR);
    }
    if flags & O_TRUNC != 0 {
        if !writable {
            return Err(EACCES);
        }
        fs.entries[index].len = 0;
    }
    Ok(index)
}

/// Run `f` on an already-resolved regular file.
pub fn with_file_index<R>(index: usize, f: impl FnOnce(&[u8]) -> R) -> Result<R, isize> {
    let fs = TMPFS.lock();
    if index >= MAX_FILES || !fs.entries[index].used {
        return Err(ENOENT);
    }
    if fs.entries[index].kind != Kind::File {
        return Err(EISDIR);
    }
    let len = fs.entries[index].len;
    Ok(f(&fs.data[index * FILE_CAP..][..len]))
}

pub fn mkdir(path: &[u8]) -> Result<(), isize> {
    let path = rel(path);
    let mut fs = TMPFS.lock();
    insert(&mut fs, path, Kind::Dir, 0).map(|_| ())
}

pub fn symlink(path: &[u8], target: &[u8]) -> Result<(), isize> {
    let path = rel(path);
    if target.is_empty() || target.len() > FILE_CAP {
        return Err(EINVAL);
    }
    let mut fs = TMPFS.lock();
    let index = insert(&mut fs, path, Kind::Link, target.len())?;
    let base = index * FILE_CAP;
    fs.data[base..base + target.len()].copy_from_slice(target);
    Ok(())
}

pub fn readlink_index(index: usize, out: &mut [u8]) -> Result<usize, isize> {
    let fs = TMPFS.lock();
    if index >= MAX_FILES || !fs.entries[index].used {
        return Err(ENOENT);
    }
    if fs.entries[index].kind != Kind::Link {
        return Err(EINVAL);
    }
    let len = fs.entries[index].len;
    let n = core::cmp::min(out.len(), len);
    out[..n].copy_from_slice(&fs.data[index * FILE_CAP..][..n]);
    Ok(n)
}


pub fn read(index: usize, offset: usize, dst: &mut [u8]) -> Result<usize, isize> {
    let fs = TMPFS.lock();
    if index >= MAX_FILES || !fs.entries[index].used {
        return Err(ENOENT);
    }
    let len = fs.entries[index].len;
    if offset >= len {
        return Ok(0);
    }
    let n = core::cmp::min(dst.len(), len - offset);
    dst[..n].copy_from_slice(&fs.data[index * FILE_CAP + offset..][..n]);
    Ok(n)
}

pub fn write(index: usize, offset: usize, src: &[u8], append: bool) -> Result<usize, isize> {
    let mut fs = TMPFS.lock();
    if index >= MAX_FILES || !fs.entries[index].used {
        return Err(ENOENT);
    }
    if fs.entries[index].kind != Kind::File {
        return Err(EINVAL);
    }
    let start = if append {
        fs.entries[index].len
    } else {
        offset
    };
    if start
        .checked_add(src.len())
        .map_or(true, |end| end > FILE_CAP)
    {
        return Err(ENOSPC);
    }
    fs.data[index * FILE_CAP + start..][..src.len()].copy_from_slice(src);
    let end = start + src.len();
    if end > fs.entries[index].len {
        fs.entries[index].len = end;
    }
    Ok(src.len())
}

pub fn truncate(index: usize, len: usize) -> Result<(), isize> {
    if len > FILE_CAP {
        return Err(ENOSPC);
    }
    let mut fs = TMPFS.lock();
    if index >= MAX_FILES || !fs.entries[index].used {
        return Err(ENOENT);
    }
    if fs.entries[index].kind != Kind::File {
        return Err(EINVAL);
    }
    let old = fs.entries[index].len;
    let base = index * FILE_CAP;
    if len > old {
        fs.data[base + old..base + len].fill(0);
    } else if len < old {
        fs.data[base + len..base + old].fill(0);
    }
    fs.entries[index].len = len;
    Ok(())
}

pub fn len(index: usize) -> Option<usize> {
    let fs = TMPFS.lock();
    if index < MAX_FILES && fs.entries[index].used {
        Some(fs.entries[index].len)
    } else {
        None
    }
}

pub fn inode(index: usize) -> u64 {
    0x1000 + index as u64
}

fn child_component<'a>(name: &'a [u8], dir: &[u8]) -> Option<&'a [u8]> {
    let rest = if dir.is_empty() {
        name
    } else if name.len() > dir.len() && &name[..dir.len()] == dir && name[dir.len()] == b'/'
    {
        &name[dir.len() + 1..]
    } else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    let end = rest
        .iter()
        .position(|&byte| byte == b'/')
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(&rest[..end])
    }
}

fn child_seen_before(fs: &TmpFs, dir: &[u8], limit: usize, child: &[u8]) -> bool {
    let mut i = 0;
    while i < limit {
        if fs.entries[i].used {
            let name = &fs.entries[i].name[..fs.entries[i].name_len];
            if child_component(name, dir) == Some(child) {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Return the `index`-th immediate child of a tmpfs directory.  `path` may
/// be `/tmp`, `/tmp/subdir`, or the path without the mount prefix.
pub fn dir_entry(path: &[u8], index: usize) -> Option<crate::fs::DirEntry> {
    let dir = rel(path);
    let dir = dir.strip_suffix(b"/").unwrap_or(dir);
    let fs = TMPFS.lock();
    let mut ordinal = 0usize;
    let mut i = 0;
    while i < MAX_FILES {
        if fs.entries[i].used {
            let name = &fs.entries[i].name[..fs.entries[i].name_len];
            if let Some(child) = child_component(name, dir) {
                if !child_seen_before(&fs, dir, i, child) {
                    if ordinal == index {
                        let mut entry = crate::fs::DirEntry {
                            name: [0; 64],
                            name_len: child.len(),
                            ino: 0x2000 + i as u64,
                            mode: 0o040755,
                        };
                        let mut path_buf = [0u8; NAME_MAX];
                        let mut path_len = 0;
                        if !dir.is_empty() {
                            path_buf[..dir.len()].copy_from_slice(dir);
                            path_len = dir.len();
                            path_buf[path_len] = b'/';
                            path_len += 1;
                        }
                        path_buf[path_len..path_len + child.len()].copy_from_slice(child);
                        let full_len = path_len + child.len();
                        if let Some(index) = find(&fs.entries, &path_buf[..full_len]) {
                            entry.ino = inode(index);
                            entry.mode = match fs.entries[index].kind {
                                Kind::Dir => 0o040755,
                                Kind::Link => 0o120777,
                                Kind::File => 0o100644,
                            };
                        }
                        entry.name[..child.len()].copy_from_slice(child);
                        return Some(entry);
                    }
                    ordinal += 1;
                }
            }
        }
        i += 1;
    }
    None
}



pub fn rename(old: &[u8], new: &[u8]) -> Result<(), isize> {
    let old = rel(old);
    let new = rel(new);
    if old.is_empty() || new.is_empty() || old.len() > NAME_MAX || new.len() > NAME_MAX {
        return Err(EINVAL);
    }
    if old == new {
        return Ok(());
    }
    let mut fs = TMPFS.lock();
    let src = find(&fs.entries, old).ok_or(ENOENT)?;
    if fs.entries[src].kind == Kind::Dir {
        return Err(EINVAL);
    }
    if !is_dir_locked(&fs, parent(new)) {
        return Err(ENOENT);
    }
    if let Some(dst) = find(&fs.entries, new) {
        if fs.entries[dst].kind == Kind::Dir {
            return Err(EISDIR);
        }
        fs.entries[dst].used = false;
        fs.entries[dst].len = 0;
    }
    let mut entry = fs.entries[src];
    entry.name_len = new.len();
    entry.name = [0; NAME_MAX];
    entry.name[..new.len()].copy_from_slice(new);
    fs.entries[src] = entry;
    Ok(())
}

pub fn unlink(path: &[u8]) -> Result<(), isize> {
    let path = rel(path);
    let mut fs = TMPFS.lock();
    let index = find(&fs.entries, path).ok_or(ENOENT)?;
    if fs.entries[index].kind == Kind::Dir {
        let mut i = 0;
        while i < MAX_FILES {
            if i != index && fs.entries[i].used {
                let name = &fs.entries[i].name[..fs.entries[i].name_len];
                if name.len() > path.len()
                    && &name[..path.len()] == path
                    && name[path.len()] == b'/'
                {
                    return Err(ENOTEMPTY);
                }
            }
            i += 1;
        }
    }
    fs.entries[index].used = false;
    fs.entries[index].len = 0;
    Ok(())
}

pub fn is_dir(path: &[u8]) -> bool {
    let path = rel(path);
    let fs = TMPFS.lock();
    is_dir_locked(&fs, path)
}
