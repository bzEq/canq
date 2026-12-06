//! In-memory file stores for `/tmp`, `/run`, `/dev/shm` and `/persist`.
//!
//! Each store owns a fixed maximum backing arena but exposes a smaller
//! per-instance file count and slot size.  `/persist` keeps the original
//! 16 x 64 KiB on-disk image (1 MiB data) while `/tmp` uses 64 x 256 KiB
//! slots and `/dev/shm` uses 32.  Names are relative to the mount, may
//! contain `/`, and symlinks store their target in the slot data.

use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::{IrqSpinLock, IrqSpinLockGuard, Mutex, MutexGuard};

const MAX_ENTRIES: usize = 64;
const MAX_FILE_CAP: usize = 256 * 1024;
const MAX_POOL: usize = MAX_ENTRIES * MAX_FILE_CAP;
const NAME_MAX: usize = 64;
const PAGE_SIZE: usize = 4096;

const EPERM: isize = -1;
const ENOENT: isize = -2;
const EACCES: isize = -13;
const EEXIST: isize = -17;
const EISDIR: isize = -21;
const EINVAL: isize = -22;
const ENOSPC: isize = -28;
const ENOTEMPTY: isize = -39;
const ELOOP: isize = -40;

const F_SEAL_SEAL: u32 = 0x1;
const F_SEAL_SHRINK: u32 = 0x2;
const F_SEAL_GROW: u32 = 0x4;
const F_SEAL_WRITE: u32 = 0x8;
const SEAL_MASK: u32 = F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | 0x10;

const O_WRONLY: u32 = 1;
const O_RDWR: u32 = 2;
const O_CREAT: u32 = 0x40;
const O_TRUNC: u32 = 0x200;

const PFS_MAGIC: &[u8; 8] = b"CANQPFS1";
const PFS_VERSION: u32 = 1;
const PFS_META_BYTES: usize = PAGE_SIZE;
const PFS_DATA_SECTOR: u64 = (PFS_META_BYTES / 512) as u64;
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
    refs: usize,
    anon: bool,
    sealable: bool,
    seals: u32,
    /// Index of the data-owning entry.  A hard link has its own directory
    /// entry but points at the original slot; the link count tracks how many
    /// names refer to it.  Unknown inodes keep this equal to the slot index.
    inode: usize,
    links: usize,
}

const EMPTY: Entry = Entry {
    used: false,
    kind: Kind::File,
    name_len: 0,
    name: [0; NAME_MAX],
    len: 0,
    refs: 0,
    anon: false,
    sealable: false,
    seals: 0,
    inode: 0,
    links: 0,
};

#[repr(align(4096))]
struct Pool([u8; MAX_POOL]);

struct TmpFs {
    entries: [Entry; MAX_ENTRIES],
    data: Pool,
}

const fn new_fs() -> TmpFs {
    TmpFs {
        entries: [EMPTY; MAX_ENTRIES],
        data: Pool([0; MAX_POOL]),
    }
}

/// `/persist` may sleep on a block I/O interrupt while its lock is held, so
/// that store uses a `Mutex`.  The memory-only stores keep the non-blocking
/// spin lock because their critical sections never sleep.
enum StoreLock {
    Spin(IrqSpinLock<TmpFs>),
    Sleep(Mutex<TmpFs>),
}

impl StoreLock {
    const fn spin() -> Self {
        Self::Spin(IrqSpinLock::new(new_fs()))
    }

    const fn sleep() -> Self {
        Self::Sleep(Mutex::new(new_fs()))
    }

    fn lock(&self) -> StoreGuard<'_> {
        match self {
            Self::Spin(lock) => StoreGuard::Spin(lock.lock()),
            Self::Sleep(lock) => StoreGuard::Sleep(lock.lock()),
        }
    }

    fn data_ptr(&self) -> *mut TmpFs {
        match self {
            Self::Spin(lock) => lock.data_ptr(),
            Self::Sleep(lock) => lock.data_ptr(),
        }
    }
}

enum StoreGuard<'a> {
    Spin(IrqSpinLockGuard<'a, TmpFs>),
    Sleep(MutexGuard<'a, TmpFs>),
}

impl Deref for StoreGuard<'_> {
    type Target = TmpFs;

    fn deref(&self) -> &TmpFs {
        match self {
            Self::Spin(guard) => guard,
            Self::Sleep(guard) => guard,
        }
    }
}

impl DerefMut for StoreGuard<'_> {
    fn deref_mut(&mut self) -> &mut TmpFs {
        match self {
            Self::Spin(guard) => guard,
            Self::Sleep(guard) => guard,
        }
    }
}

pub struct Store {
    lock: StoreLock,
    files: usize,
    file_cap: usize,
    mount: &'static [u8],
    persistent: AtomicBool,
}

impl Store {
    pub const fn new(files: usize, file_cap: usize, mount: &'static [u8]) -> Self {
        assert!(files <= MAX_ENTRIES);
        assert!(file_cap <= MAX_FILE_CAP);
        assert!(file_cap.is_multiple_of(PAGE_SIZE));
        Store {
            lock: StoreLock::spin(),
            files,
            file_cap,
            mount,
            persistent: AtomicBool::new(false),
        }
    }

    const fn new_sleeping(files: usize, file_cap: usize, mount: &'static [u8]) -> Self {
        assert!(files <= MAX_ENTRIES);
        assert!(file_cap <= MAX_FILE_CAP);
        assert!(file_cap.is_multiple_of(PAGE_SIZE));
        Store {
            lock: StoreLock::sleep(),
            files,
            file_cap,
            mount,
            persistent: AtomicBool::new(false),
        }
    }

    pub fn file_cap(&self) -> usize {
        self.file_cap
    }

    fn pool_size(&self) -> usize {
        self.files * self.file_cap
    }

    fn pfs_total_sectors(&self) -> u64 {
        PFS_DATA_SECTOR + (self.pool_size() / 512) as u64
    }

    /// Normalize a path below the mount; accepts `/tmp/foo`, `tmp/foo` and
    /// `foo`.
    fn rel<'a>(&self, path: &'a [u8]) -> &'a [u8] {
        let path = path.strip_prefix(b"/").unwrap_or(path);
        if path == self.mount {
            return b"";
        }
        if path.len() > self.mount.len()
            && &path[..self.mount.len()] == self.mount
            && path[self.mount.len()] == b'/'
        {
            return &path[self.mount.len() + 1..];
        }
        path
    }

    fn persist_meta(&self, fs: &TmpFs) -> Result<(), isize> {
        if !self.persistent.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut meta = [0u8; PFS_META_BYTES];
        meta[..8].copy_from_slice(PFS_MAGIC);
        meta[8..12].copy_from_slice(&PFS_VERSION.to_le_bytes());
        let mut i = 0;
        while i < self.files {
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
        let end = core::cmp::min(end, self.file_cap);
        let base = index * self.file_cap;
        let slot_sector = PFS_DATA_SECTOR + (index * self.file_cap / 512) as u64;
        let mut off = start;
        while off < end {
            let page_end = core::cmp::min(off + PAGE_SIZE, self.file_cap);
            crate::virtio_blk::write(
                slot_sector + (off / 512) as u64,
                &fs.data.0[base + off..base + page_end],
            )?;
            off = page_end;
        }
        Ok(())
    }

    /// Load `/persist` from the block device, formatting an invalid or blank
    /// image.  Returns false when no usable block device is present.
    pub fn load_persistent(&self) -> bool {
        if !crate::virtio_blk::present()
            || crate::virtio_blk::capacity_sectors() < self.pfs_total_sectors()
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
        fs.entries = [EMPTY; MAX_ENTRIES];
        if valid {
            let mut i = 0;
            while i < self.files {
                let off = PFS_ENTRY_OFF + i * PFS_ENTRY_SIZE;
                let used = meta[off];
                let kind = meta[off + 1];
                let name_len = u16::from_le_bytes(meta[off + 2..off + 4].try_into().unwrap()) as usize;
                let len = u32::from_le_bytes(meta[off + 4..off + 8].try_into().unwrap()) as usize;
                if used > 1
                    || kind > 2
                    || name_len > NAME_MAX
                    || len > self.file_cap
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
                        refs: 0,
                        anon: false,
                        sealable: false,
                        seals: 0,
                        inode: i,
                        links: 1,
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
            while chunk < self.pool_size() / PAGE_SIZE {
                if crate::virtio_blk::read(
                    PFS_DATA_SECTOR + (chunk * PAGE_SIZE / 512) as u64,
                    &mut fs.data.0[chunk * PAGE_SIZE..][..PAGE_SIZE],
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
        fs.entries = [EMPTY; MAX_ENTRIES];
        self.persistent.store(true, Ordering::Release);
        let ok = self.persist_meta(fs).is_ok();
        if !ok {
            self.persistent.store(false, Ordering::Release);
        }
        ok
    }

    /// Look up an entry and its kind without following a final symlink.
    pub fn lookup(&self, path: &[u8]) -> Option<(usize, Kind)> {
        let path = self.rel(path);
        let fs = self.lock.lock();
        find(&fs.entries, self.files, path).map(|index| (index, fs.entries[index].kind))
    }

    pub fn kind(&self, index: usize) -> Option<Kind> {
        let fs = self.lock.lock();
        if index < self.files && fs.entries[index].used {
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

    /// Create an anonymous regular file, used by `memfd_create`.
    pub fn create_anon(&self) -> Result<usize, isize> {
        let mut fs = self.lock.lock();
        let mut index = 0;
        while index < self.files && fs.entries[index].used {
            index += 1;
        }
        if index == self.files {
            return Err(ENOSPC);
        }
        fs.entries[index] = Entry {
            used: true,
            kind: Kind::File,
            name_len: 0,
            name: [0; NAME_MAX],
            len: 0,
            refs: 1,
            anon: true,
            sealable: true,
            seals: 0,
            inode: index,
            links: 0,
        };
        fs.data.0[index * self.file_cap..][..self.file_cap].fill(0);
        Ok(index)
    }

    pub fn get_seals(&self, index: usize) -> Result<u32, isize> {
        let fs = self.lock.lock();
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        let index = fs.entries[index].inode;
        if !fs.entries[index].sealable {
            return Err(EINVAL);
        }
        Ok(fs.entries[index].seals)
    }

    pub fn add_seals(&self, index: usize, seals: u32) -> Result<u32, isize> {
        if seals & !SEAL_MASK != 0 {
            return Err(EINVAL);
        }
        let mut fs = self.lock.lock();
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        let index = fs.entries[index].inode;
        if !fs.entries[index].sealable {
            return Err(EINVAL);
        }
        if fs.entries[index].seals & F_SEAL_SEAL != 0 && seals != 0 {
            return Err(EPERM);
        }
        fs.entries[index].seals |= seals;
        Ok(fs.entries[index].seals)
    }

    pub fn retain_index(&self, index: usize) {
        let mut fs = self.lock.lock();
        if index < self.files && fs.entries[index].used && fs.entries[index].anon {
            fs.entries[index].refs += 1;
        }
    }

    pub fn release_index(&self, index: usize) {
        let mut fs = self.lock.lock();
        if index < self.files && fs.entries[index].used && fs.entries[index].anon {
            fs.entries[index].refs = fs.entries[index].refs.saturating_sub(1);
            if fs.entries[index].refs == 0 {
                fs.entries[index] = EMPTY;
            }
        }
    }

    /// Physical address of a byte in a file slot.  The store arena is inside
    /// the identity-mapped kernel image, so this can back a shared mmap.
    pub fn shared_base(&self, index: usize, offset: usize) -> Result<usize, isize> {
        let fs = self.lock.lock();
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        let index = fs.entries[index].inode;
        if fs.entries[index].kind != Kind::File || offset > self.file_cap {
            return Err(EINVAL);
        }
        Ok(unsafe {
            (core::ptr::addr_of!(fs.data.0) as *const u8).add(index * self.file_cap + offset)
                as usize
        })
    }

    /// True when `pa` points into this store's backing arena.
    pub fn is_phys(&self, pa: usize) -> bool {
        // The arena address is stable and this runs during page-table
        // teardown, where taking the sleeping /persist lock is not allowed.
        let fs = self.lock.data_ptr();
        let base = unsafe { core::ptr::addr_of!((*fs).data.0) as usize };
        pa >= base && pa < base + self.pool_size()
    }

    /// Open or create a regular file.  Returns the entry index.
    pub fn open(&self, path: &[u8], flags: u32) -> Result<usize, isize> {
        let path = self.rel(path);
        if path.is_empty() {
            return Err(EISDIR);
        }
        let writable = flags & (O_WRONLY | O_RDWR) != 0;
        let mut fs = self.lock.lock();
        if let Some(index) = find(&fs.entries, self.files, path) {
            match fs.entries[index].kind {
                Kind::Dir => return Err(EISDIR),
                Kind::Link => return Err(ELOOP),
                Kind::File => {}
            }
            if flags & O_TRUNC != 0 {
                if !writable {
                    return Err(EACCES);
                }
                let inode = fs.entries[index].inode;
                fs.entries[inode].len = 0;
                self.persist_meta(&fs)?;
            }
            return Ok(index);
        }
        if flags & O_CREAT == 0 {
            return Err(ENOENT);
        }
        let index = insert(&mut fs, self.files, self.file_cap, path, Kind::File, 0)?;
        self.persist_meta(&fs)?;
        Ok(index)
    }

    /// Open an already-resolved regular file, applying truncation.
    pub fn open_index(&self, index: usize, flags: u32) -> Result<usize, isize> {
        let writable = flags & (O_WRONLY | O_RDWR) != 0;
        let mut fs = self.lock.lock();
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        let index = fs.entries[index].inode;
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
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        let index = fs.entries[index].inode;
        if fs.entries[index].kind != Kind::File {
            return Err(EISDIR);
        }
        let len = fs.entries[index].len;
        Ok(f(&fs.data.0[index * self.file_cap..][..len]))
    }

    pub fn mkdir(&self, path: &[u8]) -> Result<(), isize> {
        let path = self.rel(path);
        let mut fs = self.lock.lock();
        insert(&mut fs, self.files, self.file_cap, path, Kind::Dir, 0)?;
        self.persist_meta(&fs)
    }

    pub fn symlink(&self, path: &[u8], target: &[u8]) -> Result<(), isize> {
        let path = self.rel(path);
        if target.is_empty() || target.len() > self.file_cap {
            return Err(EINVAL);
        }
        let mut fs = self.lock.lock();
        let index = insert(&mut fs, self.files, self.file_cap, path, Kind::Link, target.len())?;
        let base = index * self.file_cap;
        fs.data.0[base..base + target.len()].copy_from_slice(target);
        self.persist_data(&fs, index, 0, target.len())?;
        self.persist_meta(&fs)
    }

    pub fn readlink_index(&self, index: usize, out: &mut [u8]) -> Result<usize, isize> {
        let fs = self.lock.lock();
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        let index = fs.entries[index].inode;
        if fs.entries[index].kind != Kind::Link {
            return Err(EINVAL);
        }
        let len = fs.entries[index].len;
        let n = core::cmp::min(out.len(), len);
        out[..n].copy_from_slice(&fs.data.0[index * self.file_cap..][..n]);
        Ok(n)
    }

    pub fn read(&self, index: usize, offset: usize, dst: &mut [u8]) -> Result<usize, isize> {
        let fs = self.lock.lock();
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        let index = fs.entries[index].inode;
        let len = fs.entries[index].len;
        if offset >= len {
            return Ok(0);
        }
        let n = core::cmp::min(dst.len(), len - offset);
        dst[..n].copy_from_slice(&fs.data.0[index * self.file_cap + offset..][..n]);
        Ok(n)
    }

    pub fn write(&self, index: usize, offset: usize, src: &[u8], append: bool) -> Result<usize, isize> {
        let mut fs = self.lock.lock();
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        let index = fs.entries[index].inode;
        if fs.entries[index].kind != Kind::File {
            return Err(EINVAL);
        }
        if fs.entries[index].seals & F_SEAL_WRITE != 0 {
            return Err(EPERM);
        }
        let start = if append {
            fs.entries[index].len
        } else {
            offset
        };
        if start
            .checked_add(src.len())
            .map_or(true, |end| end > self.file_cap)
        {
            return Err(ENOSPC);
        }
        let old_len = fs.entries[index].len;
        let base = index * self.file_cap;
        if start > old_len {
            fs.data.0[base + old_len..base + start].fill(0);
        }
        fs.data.0[base + start..][..src.len()].copy_from_slice(src);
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
        if len > self.file_cap {
            return Err(ENOSPC);
        }
        let mut fs = self.lock.lock();
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        let index = fs.entries[index].inode;
        if fs.entries[index].kind != Kind::File {
            return Err(EINVAL);
        }
        let old = fs.entries[index].len;
        if len > old && fs.entries[index].seals & F_SEAL_GROW != 0 {
            return Err(EPERM);
        }
        if len < old && fs.entries[index].seals & F_SEAL_SHRINK != 0 {
            return Err(EPERM);
        }
        let base = index * self.file_cap;
        if len > old {
            fs.data.0[base + old..base + len].fill(0);
            self.persist_data(&fs, index, old, len)?;
        } else if len < old {
            fs.data.0[base + len..base + old].fill(0);
        }
        fs.entries[index].len = len;
        self.persist_meta(&fs)
    }

    pub fn len(&self, index: usize) -> Option<usize> {
        let fs = self.lock.lock();
        if index < self.files && fs.entries[index].used {
            let index = fs.entries[index].inode;
            Some(fs.entries[index].len)
        } else {
            None
        }
    }

    /// Inode number shared by every hard link to the same file.
    pub fn inode(&self, index: usize) -> Result<u64, isize> {
        let fs = self.lock.lock();
        if index >= self.files || !fs.entries[index].used {
            return Err(ENOENT);
        }
        Ok(0x1000 + fs.entries[index].inode as u64)
    }

    /// Return the `index`-th immediate child of a directory.  `path` may
    /// include the mount prefix.
    pub fn dir_entry(&self, path: &[u8], index: usize) -> Option<crate::fs::DirEntry> {
        let dir = self.rel(path);
        let dir = dir.strip_suffix(b"/").unwrap_or(dir);
        let fs = self.lock.lock();
        let mut ordinal = 0usize;
        let mut i = 0;
        while i < self.files {
            if fs.entries[i].used && fs.entries[i].name_len != 0 {
                let name = &fs.entries[i].name[..fs.entries[i].name_len];
                if let Some(child) = child_component(name, dir) {
                    if !child_seen_before(&fs.entries, self.files, dir, i, child) {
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
                            if let Some(index) = find(&fs.entries, self.files, &path_buf[..full_len])
                            {
                                let index = fs.entries[index].inode;
                                entry.ino = 0x1000 + index as u64;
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
        let old = self.rel(old);
        let new = self.rel(new);
        if old.is_empty() || new.is_empty() || old.len() > NAME_MAX || new.len() > NAME_MAX {
            return Err(EINVAL);
        }
        if old == new {
            return Ok(());
        }
        let mut fs = self.lock.lock();
        let src = find(&fs.entries, self.files, old).ok_or(ENOENT)?;
        if fs.entries[src].kind == Kind::Dir {
            return Err(EINVAL);
        }
        if !is_dir_locked(&fs.entries, self.files, parent(new)) {
            return Err(ENOENT);
        }
        if let Some(dst) = find(&fs.entries, self.files, new) {
            if fs.entries[dst].kind == Kind::Dir {
                return Err(EISDIR);
            }
            if fs.entries[dst].inode == fs.entries[src].inode {
                return Ok(());
            }
            remove_name(&mut fs, self.files, dst);
        }
        let mut entry = fs.entries[src];
        entry.name_len = new.len();
        entry.name = [0; NAME_MAX];
        entry.name[..new.len()].copy_from_slice(new);
        fs.entries[src] = entry;
        self.persist_meta(&fs)
    }

    /// Create another directory entry for an existing file.
    pub fn link(&self, old: &[u8], new: &[u8]) -> Result<(), isize> {
        let old = self.rel(old);
        let new = self.rel(new);
        if old.is_empty() || new.is_empty() || old.len() > NAME_MAX || new.len() > NAME_MAX {
            return Err(EINVAL);
        }
        let mut fs = self.lock.lock();
        let src = find(&fs.entries, self.files, old).ok_or(ENOENT)?;
        if fs.entries[src].kind == Kind::Dir {
            return Err(EPERM);
        }
        if find(&fs.entries, self.files, new).is_some() {
            return Err(EEXIST);
        }
        if !is_dir_locked(&fs.entries, self.files, parent(new)) {
            return Err(ENOENT);
        }
        let mut index = 0;
        while index < self.files && fs.entries[index].used {
            index += 1;
        }
        if index == self.files {
            return Err(ENOSPC);
        }
        let inode = fs.entries[src].inode;
        let mut entry = fs.entries[src];
        entry.name_len = new.len();
        entry.name = [0; NAME_MAX];
        entry.name[..new.len()].copy_from_slice(new);
        entry.inode = inode;
        fs.entries[inode].links += 1;
        fs.entries[index] = entry;
        Ok(())
    }

    pub fn unlink(&self, path: &[u8]) -> Result<(), isize> {
        let path = self.rel(path);
        let mut fs = self.lock.lock();
        let index = find(&fs.entries, self.files, path).ok_or(ENOENT)?;
        if fs.entries[index].kind == Kind::Dir {
            let mut i = 0;
            while i < self.files {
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
        remove_name(&mut fs, self.files, index);
        self.persist_meta(&fs)
    }

    pub fn is_dir(&self, path: &[u8]) -> bool {
        let path = self.rel(path);
        let fs = self.lock.lock();
        is_dir_locked(&fs.entries, self.files, path)
    }
}

pub static TMP: Store = Store::new(64, 256 * 1024, b"tmp");
pub static PERSIST: Store = Store::new_sleeping(16, 64 * 1024, b"persist");
pub static RUN: Store = Store::new(16, 64 * 1024, b"run");
pub static SHM: Store = Store::new(32, 256 * 1024, b"dev/shm");

fn find(entries: &[Entry; MAX_ENTRIES], files: usize, path: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < files {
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

/// Drop one directory entry.  The data slot survives while other hard links
/// still name it; a nameless canonical entry is freed by its last unlink.
fn remove_name(fs: &mut TmpFs, files: usize, index: usize) {
    let inode = fs.entries[index].inode;
    if inode == index {
        if fs.entries[index].links > 1 {
            fs.entries[index].links -= 1;
            fs.entries[index].name_len = 0;
            return;
        }
        fs.entries[index] = EMPTY;
        return;
    }
    fs.entries[index] = EMPTY;
    if inode < files && fs.entries[inode].used {
        fs.entries[inode].links = fs.entries[inode].links.saturating_sub(1);
        if fs.entries[inode].links == 0 {
            fs.entries[inode] = EMPTY;
        }
    }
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
fn is_dir_locked(entries: &[Entry; MAX_ENTRIES], files: usize, path: &[u8]) -> bool {
    if path.is_empty() {
        return true;
    }
    if let Some(index) = find(entries, files, path) {
        return entries[index].kind == Kind::Dir;
    }
    let mut i = 0;
    while i < files {
        if entries[i].used {
            let name = &entries[i].name[..entries[i].name_len];
            if name.len() > path.len() && &name[..path.len()] == path && name[path.len()] == b'/'
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn insert(
    fs: &mut TmpFs,
    files: usize,
    file_cap: usize,
    path: &[u8],
    kind: Kind,
    len: usize,
) -> Result<usize, isize> {
    if path.is_empty() || path.len() > NAME_MAX {
        return Err(EINVAL);
    }
    if find(&fs.entries, files, path).is_some() {
        return Err(EEXIST);
    }
    if !is_dir_locked(&fs.entries, files, parent(path)) {
        return Err(ENOENT);
    }
    let mut index = 0;
    while index < files && fs.entries[index].used {
        index += 1;
    }
    if index == files {
        return Err(ENOSPC);
    }
    let mut entry = EMPTY;
    entry.used = true;
    entry.kind = kind;
    entry.name_len = path.len();
    entry.name[..path.len()].copy_from_slice(path);
    entry.len = len;
    entry.inode = index;
    entry.links = 1;
    fs.data.0[index * file_cap..][..file_cap].fill(0);
    fs.entries[index] = entry;
    Ok(index)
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

fn child_seen_before(
    entries: &[Entry; MAX_ENTRIES],
    files: usize,
    dir: &[u8],
    limit: usize,
    child: &[u8],
) -> bool {
    let mut i = 0;
    while i < limit && i < files {
        if entries[i].used {
            let name = &entries[i].name[..entries[i].name_len];
            if child_component(name, dir) == Some(child) {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// True when `pa` is inside one of the in-memory stores.
pub fn is_phys(pa: usize) -> bool {
    TMP.is_phys(pa) || RUN.is_phys(pa) || SHM.is_phys(pa) || PERSIST.is_phys(pa)
}

/// Exercise the hard-link path before any user task runs.
pub fn self_test() {
    let a = b"/tmp/hl-a";
    let b = b"/tmp/hl-b";
    let c = b"/tmp/hl-c";
    let index = TMP
        .open(a, O_CREAT | O_RDWR | O_TRUNC)
        .expect("tmpfs: create hard-link source");
    TMP.write(index, 0, b"one", false)
        .expect("tmpfs: write hard-link source");
    TMP.link(a, b).expect("tmpfs: link");
    let linked = TMP.lookup(b).expect("tmpfs: look up hard link").0;
    assert!(linked != index, "tmpfs: link reused the source slot");
    assert_eq!(
        TMP.inode(index).unwrap(),
        TMP.inode(linked).unwrap(),
        "tmpfs: hard links report different inode numbers"
    );
    let mut buf = [0u8; 16];
    let n = TMP.read(linked, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"one", "tmpfs: hard link lost the data");
    TMP.write(index, 3, b"-two", false)
        .expect("tmpfs: write through the original name");
    let n = TMP.read(linked, 0, &mut buf).unwrap();
    assert_eq!(
        &buf[..n],
        b"one-two",
        "tmpfs: writes are not shared through hard links"
    );
    assert_eq!(TMP.link(b, a), Err(EEXIST), "tmpfs: link replaced a name");

    TMP.mkdir(b"/tmp/hl-dir").expect("tmpfs: make link test dir");
    assert_eq!(
        TMP.link(b"/tmp/hl-dir", b"/tmp/hl-dir2"),
        Err(EPERM),
        "tmpfs: linked a directory"
    );
    TMP.unlink(b"/tmp/hl-dir").expect("tmpfs: remove link test dir");

    TMP.unlink(a).expect("tmpfs: unlink the original name");
    assert!(TMP.lookup(a).is_none(), "tmpfs: original name survived");
    let n = TMP.read(linked, 0, &mut buf).unwrap();
    assert_eq!(
        &buf[..n],
        b"one-two",
        "tmpfs: unlinking one name destroyed the data"
    );
    TMP.rename(b, c).expect("tmpfs: rename the remaining link");
    assert!(TMP.lookup(b).is_none(), "tmpfs: old link name survived rename");
    let renamed = TMP.lookup(c).expect("tmpfs: renamed link missing").0;
    assert_eq!(
        TMP.inode(index).unwrap(),
        TMP.inode(renamed).unwrap(),
        "tmpfs: rename changed the inode"
    );
    TMP.unlink(c).expect("tmpfs: unlink the last name");
    let again = TMP
        .open(a, O_CREAT | O_RDWR)
        .expect("tmpfs: recreate after last unlink");
    assert_eq!(again, index, "tmpfs: data slot leaked after last unlink");
    TMP.unlink(a).expect("tmpfs: remove recreated file");
    crate::println!("[tmpfs] self-test ok: hard links share data and free the slot");
}

// Compatibility wrappers so existing `/tmp` callers keep using the global
// instance without spelling out `TMP` at every call site.
pub fn open(path: &[u8], flags: u32) -> Result<usize, isize> {
    TMP.open(path, flags)
}
pub fn mkdir(path: &[u8]) -> Result<(), isize> {
    TMP.mkdir(path)
}
pub fn symlink(path: &[u8], target: &[u8]) -> Result<(), isize> {
    TMP.symlink(path, target)
}
pub fn read(index: usize, offset: usize, dst: &mut [u8]) -> Result<usize, isize> {
    TMP.read(index, offset, dst)
}
pub fn len(index: usize) -> Option<usize> {
    TMP.len(index)
}
pub fn rename(old: &[u8], new: &[u8]) -> Result<(), isize> {
    TMP.rename(old, new)
}
pub fn unlink(path: &[u8]) -> Result<(), isize> {
    TMP.unlink(path)
}
