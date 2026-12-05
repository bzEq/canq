//! Tiny writable in-memory filesystem for compiler output.
//!
//! The first Clang milestone only needs `/tmp/hello.o`; a small fixed pool
//! keeps the allocation and frame-accounting story simple.  Files are
//! shared per boot, not per process.

use crate::sync::IrqSpinLock;

const MAX_FILES: usize = 4;
const NAME_MAX: usize = 64;
const FILE_CAP: usize = 256 * 1024;
const POOL_SIZE: usize = MAX_FILES * FILE_CAP;

const ENOENT: isize = -2;
const ENOSPC: isize = -28;
const EACCES: isize = -13;
const EINVAL: isize = -22;

const O_WRONLY: u32 = 1;
const O_RDWR: u32 = 2;
const O_CREAT: u32 = 0x40;
const O_TRUNC: u32 = 0x200;

#[derive(Clone, Copy)]
struct Entry {
    used: bool,
    name_len: usize,
    name: [u8; NAME_MAX],
    len: usize,
}

const EMPTY: Entry = Entry {
    used: false,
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

/// Tmpfs is mounted at `/tmp`; store only the name below that directory.
fn file_name(path: &[u8]) -> &[u8] {
    let path = path.strip_prefix(b"/").unwrap_or(path);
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

/// Open or create a file.  Returns the entry index.
pub fn open(path: &[u8], flags: u32) -> Result<usize, isize> {
    let path = file_name(path);
    if path.is_empty() || path.len() > NAME_MAX {
        return Err(EINVAL);
    }
    let writable = flags & (O_WRONLY | O_RDWR) != 0;
    let mut fs = TMPFS.lock();
    if let Some(index) = find(&fs.entries, path) {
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
    if !writable {
        return Err(EACCES);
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
    entry.name_len = path.len();
    entry.name[..path.len()].copy_from_slice(path);
    fs.data[index * FILE_CAP..][..FILE_CAP].fill(0);
    fs.entries[index] = entry;
    Ok(index)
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

/// Run `f` on the contents of an existing file while holding the pool lock.
/// The loader copies the bytes into user pages before returning, so the
/// closure must not retain the slice.
pub fn dir_entry(path: &[u8], index: usize) -> Option<crate::fs::DirEntry> {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    let path = path.strip_suffix(b"/").unwrap_or(path);
    if path != b"tmp" {
        return None;
    }
    let fs = TMPFS.lock();
    let mut ordinal = 0usize;
    let mut i = 0;
    while i < MAX_FILES {
        if fs.entries[i].used {
            if ordinal == index {
                let len = fs.entries[i].name_len;
                let mut entry = crate::fs::DirEntry {
                    name: [0; 64],
                    name_len: len,
                    ino: inode(i),
                    mode: 0o100644,
                };
                entry.name[..len].copy_from_slice(&fs.entries[i].name[..len]);
                return Some(entry);
            }
            ordinal += 1;
        }
        i += 1;
    }
    None
}

pub fn with_file<R>(path: &[u8], f: impl FnOnce(&[u8]) -> R) -> Result<R, isize> {
    let path = file_name(path);
    let fs = TMPFS.lock();
    let index = find(&fs.entries, path).ok_or(ENOENT)?;
    let len = fs.entries[index].len;
    Ok(f(&fs.data[index * FILE_CAP..][..len]))
}

pub fn exists(path: &[u8]) -> bool {
    let path = file_name(path);
    let fs = TMPFS.lock();
    find(&fs.entries, path).is_some()
}

pub fn rename(old: &[u8], new: &[u8]) -> Result<(), isize> {
    let old = file_name(old);
    let new = file_name(new);
    if old.is_empty() || new.is_empty() || old.len() > NAME_MAX || new.len() > NAME_MAX {
        return Err(EINVAL);
    }
    if old == new {
        return Ok(());
    }
    let mut fs = TMPFS.lock();
    let src = find(&fs.entries, old).ok_or(ENOENT)?;
    if let Some(dst) = find(&fs.entries, new) {
        fs.entries[dst].len = 0;
        fs.entries[dst].used = false;
    }
    let mut entry = fs.entries[src];
    entry.name_len = new.len();
    entry.name = [0; NAME_MAX];
    entry.name[..new.len()].copy_from_slice(new);
    fs.entries[src] = entry;
    Ok(())
}

pub fn unlink(path: &[u8]) -> Result<(), isize> {
    let path = file_name(path);
    let mut fs = TMPFS.lock();
    let index = find(&fs.entries, path).ok_or(ENOENT)?;
    fs.entries[index].used = false;
    fs.entries[index].len = 0;
    Ok(())
}

pub fn is_dir(path: &[u8]) -> bool {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    if path == b"tmp" || path == b"tmp/" {
        return true;
    }
    let fs = TMPFS.lock();
    let mut i = 0;
    while i < MAX_FILES {
        if fs.entries[i].used {
            let name = &fs.entries[i].name[..fs.entries[i].name_len];
            if name.len() > path.len() && &name[..path.len()] == path && name[path.len()] == b'/' {
                return true;
            }
        }
        i += 1;
    }
    false
}
