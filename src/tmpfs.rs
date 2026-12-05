//! Tiny in-memory file stores for `/tmp` and `/persist`.
//!
//! The pool is intentionally small and fixed.  Names are relative to the
//! mount and may contain `/`, so nested directories work without allocating
//! inodes: an explicit directory entry creates an empty directory, while a
//! file such as `a/b` also implies the directory `a`.  Symlinks store their
//! target in the same per-entry data slot.
//!
//! `/persist` uses the same in-memory structure and writes the metadata block
//! and changed data pages through to a virtio block device.  The on-disk
//! format has a 4 KiB superblock followed by the fixed 1 MiB data pool.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::IrqSpinLock;

const MAX_FILES: usize = 16;
const NAME_MAX: usize = 64;
const FILE_CAP: usize = 64 * 1024;
const POOL_SIZE: usize = MAX_FILES * FILE_CAP;
const PAGE_SIZE: usize = 4096;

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

const PFS_MAGIC: &[u8; 8] = b"CANQPFS1";
const PFS_VERSION: u32 = 1;
const PFS_META_BYTES: usize = PAGE_SIZE;
const PFS_DATA_SECTOR: u64 = (PFS_META_BYTES / 512) as u64;
const PFS_TOTAL_SECTORS: u64 = PFS_DATA_SECTOR + (POOL_SIZE / 512) as u64;
const PFS_ENTRY_OFF: usize = 16;
const PFS_ENTRY_SIZE: usize = 72;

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

pub struct Store {
    lock: IrqSpinLock<TmpFs>,
    persistent: AtomicBool,
}

impl Store {
    pub const fn new() -> Self {
        Store {
            lock: IrqSpinLock::new(new_fs()),
            persistent: AtomicBool::new(false),
        }
    }

    fn persist_meta(&self, fs: &TmpFs) -> Result<(), isize> {
        if !self.persistent.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut meta = [0u8; PFS_META_BYTES];
        meta[..8].copy_from_slice(PFS_MAGIC);
        meta[8..12].copy_from_slice(&PFS_VERSION.to_le_bytes());
        let mut i = 0;
        while i < MAX_FILES {
            let entry = &fs.entries[i];
            let off = PFS_ENTRY_OFF + i * PFS_ENTRY_SIZE;
            meta[off] = entry.used as u8;
            meta[off + 1] = match entry.kind {
                Kind::File => 0,
                Kind::Dir => 1,
                Kind::Link => 2,
            };
            meta[off + 2..off + 4].copy_from_slice(&(entry.name_len as u16).to_le_bytes());
            meta[off + 4..off + 8].copy_from_slice(&(entry.len as u32).to_le_bytes());
            meta[off + 8..off + 8 + NAME_MAX].copy_from_slice(&entry.name);
            i += 1;
        }
        crate::virtio_blk::write(0, &meta)
    }

    fn persist_data(&self, fs: &TmpFs, index: usize, start: usize, end: usize) -> Result<(), isize> {
        if !self.persistent.load(Ordering::Acquire) || start >= end {
            return Ok(());
        }
        let start = start & !(PAGE_SIZE - 1);
        let end = core::cmp::min(end, FILE_CAP);
        let base = index * FILE_CAP;
        let slot_sector = PFS_DATA_SECTOR + (index * FILE_CAP / 512) as u64;
        let mut off = start;
        while off < end {
            let page_end = core::cmp::min(off + PAGE_SIZE, FILE_CAP);
            crate::virtio_blk::write(
                slot_sector + (off / 512) as u64,
                &fs.data[base + off..base + page_end],
            )?;
            off = page_end;
        }
        Ok(())
    }

    /// Load `/persist` from the block device, formatting an invalid or blank
    /// image.  Returns false when no usable block device is present.
    pub fn load_persistent(&self) -> bool {
        if !crate::virtio_blk::present()
            || crate::virtio_blk::capacity_sectors() < PFS_TOTAL_SECTORS
        {
            return false;
        }
        let mut meta = [0u8; PFS_META_BYTES];
        if crate::virtio_blk::read(0, &mut meta).is_err() {
            return false;
        }
        let valid = &meta[..8] == PFS_MAGIC
            && u32::from_le_bytes(meta[8..12].try_into().unwrap()) == PFS_VERSION;

        let mut fs = self.lock.lock();
        fs.entries = [EMPTY; MAX_FILES];
        if valid {
            let mut i = 0;
            while i < MAX_FILES {
                let off = PFS_ENTRY_OFF + i * PFS_ENTRY_SIZE;
                let used = meta[off];
                let kind = meta[off + 1];
                let name_len = u16::from_le_bytes(meta[off + 2..off + 4].try_into().unwrap()) as usize;
                let len = u32::from_le_bytes(meta[off + 4..off + 8].try_into().unwrap()) as usize;
                if used > 1
                    || kind > 2
                    || name_len > NAME_MAX
                    || len > FILE_CAP
                    || (used == 1 && name_len == 0)
                {
                    return self.format_locked(&mut fs);
                }
                if used == 1 {
                    let mut name = [0u8; NAME_MAX];
                    name.copy_from_slice(&meta[off + 8..off + 8 + NAME_MAX]);
                    let entry = Entry {
                        used: true,
                        kind: match kind {
                            1 => Kind::Dir,
                            2 => Kind::Link,
                            _ => Kind::File,
                        },
                        name_len,
                        name,
                        len,
                    };
                    let mut j = 0;
                    while j < i {
                        if fs.entries[j].used
                            && fs.entries[j].name_len == entry.name_len
                            && fs.entries[j].name[..name_len] == name[..name_len]
                        {
                            return self.format_locked(&mut fs);
                        }
                        j += 1;
                    }
                    fs.entries[i] = entry;
                }
                i += 1;
            }

            let mut chunk = 0;
            while chunk < POOL_SIZE / PAGE_SIZE {
                if crate::virtio_blk::read(
                    PFS_DATA_SECTOR + (chunk * PAGE_SIZE / 512) as u64,
                    &mut fs.data[chunk * PAGE_SIZE..][..PAGE_SIZE],
                )
                .is_err()
                {
                    return self.format_locked(&mut fs);
                }
                chunk += 1;
            }
            self.persistent.store(true, Ordering::Release);
            true
        } else {
            self.format_locked(&mut fs)
        }
    }

    fn format_locked(&self, fs: &mut TmpFs) -> bool {
        fs.entries = [EMPTY; MAX_FILES];
        self.persistent.store(true, Ordering::Release);
        let ok = self.persist_meta(fs).is_ok();
        if !ok {
            self.persistent.store(false, Ordering::Release);
        }
        ok
    }

    /// Look up an entry and its kind without following a final symlink.
    pub fn lookup(&self, path: &[u8]) -> Option<(usize, Kind)> {
        let path = rel(path);
        let fs = self.lock.lock();
        find(&fs.entries, path).map(|index| (index, fs.entries[index].kind))
    }

    pub fn kind(&self, index: usize) -> Option<Kind> {
        let fs = self.lock.lock();
        if index < MAX_FILES && fs.entries[index].used {
            Some(fs.entries[index].kind)
        } else {
            None
        }
    }

    pub fn mode(&self, index: usize) -> u32 {
        match self.kind(index) {
            Some(Kind::Dir) => 0o040755,
            Some(Kind::Link) => 0o120777,
            _ => 0o100644,
        }
    }

    /// Open or create a regular file.  Returns the entry index.
    pub fn open(&self, path: &[u8], flags: u32) -> Result<usize, isize> {
        let path = rel(path);
        if path.is_empty() {
            return Err(EISDIR);
        }
        let writable = flags & (O_WRONLY | O_RDWR) != 0;
        let mut fs = self.lock.lock();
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
                self.persist_meta(&fs)?;
            }
            return Ok(index);
        }
        if flags & O_CREAT == 0 {
            return Err(ENOENT);
        }
        let index = insert(&mut fs, path, Kind::File, 0)?;
        self.persist_meta(&fs)?;
        Ok(index)
    }

    /// Open an already-resolved regular file, applying truncation.
    pub fn open_index(&self, index: usize, flags: u32) -> Result<usize, isize> {
        let writable = flags & (O_WRONLY | O_RDWR) != 0;
        let mut fs = self.lock.lock();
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
            self.persist_meta(&fs)?;
        }
        Ok(index)
    }

    /// Run `f` on an already-resolved regular file.
    pub fn with_file_index<R>(&self, index: usize, f: impl FnOnce(&[u8]) -> R) -> Result<R, isize> {
        let fs = self.lock.lock();
        if index >= MAX_FILES || !fs.entries[index].used {
            return Err(ENOENT);
        }
        if fs.entries[index].kind != Kind::File {
            return Err(EISDIR);
        }
        let len = fs.entries[index].len;
        Ok(f(&fs.data[index * FILE_CAP..][..len]))
    }

    pub fn mkdir(&self, path: &[u8]) -> Result<(), isize> {
        let path = rel(path);
        let mut fs = self.lock.lock();
        insert(&mut fs, path, Kind::Dir, 0)?;
        self.persist_meta(&fs)
    }

    pub fn symlink(&self, path: &[u8], target: &[u8]) -> Result<(), isize> {
        let path = rel(path);
        if target.is_empty() || target.len() > FILE_CAP {
            return Err(EINVAL);
        }
        let mut fs = self.lock.lock();
        let index = insert(&mut fs, path, Kind::Link, target.len())?;
        let base = index * FILE_CAP;
        fs.data[base..base + target.len()].copy_from_slice(target);
        self.persist_data(&fs, index, 0, target.len())?;
        self.persist_meta(&fs)
    }

    pub fn readlink_index(&self, index: usize, out: &mut [u8]) -> Result<usize, isize> {
        let fs = self.lock.lock();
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

    pub fn read(&self, index: usize, offset: usize, dst: &mut [u8]) -> Result<usize, isize> {
        let fs = self.lock.lock();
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

    pub fn write(&self, index: usize, offset: usize, src: &[u8], append: bool) -> Result<usize, isize> {
        let mut fs = self.lock.lock();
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
        let old_len = fs.entries[index].len;
        let base = index * FILE_CAP;
        if start > old_len {
            fs.data[base + old_len..base + start].fill(0);
        }
        fs.data[base + start..][..src.len()].copy_from_slice(src);
        let end = start + src.len();
        if end > old_len {
            fs.entries[index].len = end;
        }
        let flush_start = core::cmp::min(start, old_len);
        self.persist_data(&fs, index, flush_start, end)?;
        if end > old_len {
            self.persist_meta(&fs)?;
        }
        Ok(src.len())
    }

    pub fn truncate(&self, index: usize, len: usize) -> Result<(), isize> {
        if len > FILE_CAP {
            return Err(ENOSPC);
        }
        let mut fs = self.lock.lock();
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
            self.persist_data(&fs, index, old, len)?;
        } else if len < old {
            fs.data[base + len..base + old].fill(0);
        }
        fs.entries[index].len = len;
        self.persist_meta(&fs)
    }

    pub fn len(&self, index: usize) -> Option<usize> {
        let fs = self.lock.lock();
        if index < MAX_FILES && fs.entries[index].used {
            Some(fs.entries[index].len)
        } else {
            None
        }
    }

    /// Return the `index`-th immediate child of a directory.  `path` may
    /// include the mount prefix.
    pub fn dir_entry(&self, path: &[u8], index: usize) -> Option<crate::fs::DirEntry> {
        let dir = rel(path);
        let dir = dir.strip_suffix(b"/").unwrap_or(dir);
        let fs = self.lock.lock();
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

    pub fn rename(&self, old: &[u8], new: &[u8]) -> Result<(), isize> {
        let old = rel(old);
        let new = rel(new);
        if old.is_empty() || new.is_empty() || old.len() > NAME_MAX || new.len() > NAME_MAX {
            return Err(EINVAL);
        }
        if old == new {
            return Ok(());
        }
        let mut fs = self.lock.lock();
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
        self.persist_meta(&fs)
    }

    pub fn unlink(&self, path: &[u8]) -> Result<(), isize> {
        let path = rel(path);
        let mut fs = self.lock.lock();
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
        self.persist_meta(&fs)
    }

    pub fn is_dir(&self, path: &[u8]) -> bool {
        let path = rel(path);
        let fs = self.lock.lock();
        is_dir_locked(&fs, path)
    }
}

pub static TMP: Store = Store::new();
pub static PERSIST: Store = Store::new();

/// Normalize a path below the mount; accepts `/tmp/foo`, `tmp/foo` and `foo`.
fn rel(path: &[u8]) -> &[u8] {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    if path == b"tmp" {
        return b"";
    }
    if let Some(rest) = path.strip_prefix(b"tmp/") {
        return rest;
    }
    if path == b"persist" {
        return b"";
    }
    path.strip_prefix(b"persist/").unwrap_or(path)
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

/// True if `path` is a directory: empty (the store root), an explicit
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

// Compatibility wrappers so existing `/tmp` callers keep using the global
// instance without spelling out `TMP` at every call site.
pub fn lookup(path: &[u8]) -> Option<(usize, Kind)> {
    TMP.lookup(path)
}
pub fn mode(index: usize) -> u32 {
    TMP.mode(index)
}
pub fn open(path: &[u8], flags: u32) -> Result<usize, isize> {
    TMP.open(path, flags)
}
pub fn open_index(index: usize, flags: u32) -> Result<usize, isize> {
    TMP.open_index(index, flags)
}
pub fn with_file_index<R>(index: usize, f: impl FnOnce(&[u8]) -> R) -> Result<R, isize> {
    TMP.with_file_index(index, f)
}
pub fn mkdir(path: &[u8]) -> Result<(), isize> {
    TMP.mkdir(path)
}
pub fn symlink(path: &[u8], target: &[u8]) -> Result<(), isize> {
    TMP.symlink(path, target)
}
pub fn readlink_index(index: usize, out: &mut [u8]) -> Result<usize, isize> {
    TMP.readlink_index(index, out)
}
pub fn read(index: usize, offset: usize, dst: &mut [u8]) -> Result<usize, isize> {
    TMP.read(index, offset, dst)
}
pub fn len(index: usize) -> Option<usize> {
    TMP.len(index)
}
pub fn dir_entry(path: &[u8], index: usize) -> Option<crate::fs::DirEntry> {
    TMP.dir_entry(path, index)
}
pub fn rename(old: &[u8], new: &[u8]) -> Result<(), isize> {
    TMP.rename(old, new)
}
pub fn unlink(path: &[u8]) -> Result<(), isize> {
    TMP.unlink(path)
}
pub fn is_dir(path: &[u8]) -> bool {
    TMP.is_dir(path)
}
