//! Read-only newc cpio initramfs.
//!
//! `build.rs` creates a tiny archive containing `/bin/canq-user` and
//! `/hello.txt`.  The lookup is intentionally small; a later stage can point
//! the same parser at a QEMU `-initrd` blob loaded from the DTB.  The
//! external archive, when present, replaces the embedded one.

/// The freestanding test/init program embedded by `build.rs`.
pub static USER_ELF: &[u8] = include_bytes!(env!("USER_ELF"));
/// The build-time newc archive.
pub static INITRAMFS: &[u8] = include_bytes!(env!("INITRAMFS"));
/// QEMU-loaded initrd, parsed from the DTB before the first user exec.
static INITRD_START: AtomicUsize = AtomicUsize::new(0);
static INITRD_END: AtomicUsize = AtomicUsize::new(0);
static DTB_SIZE: AtomicUsize = AtomicUsize::new(0);
static SHELL_REQUESTED: AtomicBool = AtomicBool::new(false);
static INIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static GFX_REQUESTED: AtomicBool = AtomicBool::new(false);

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn be32(base: usize, off: usize) -> Option<u32> {
    let mut bytes = [0u8; 4];
    let mut i = 0;
    while i < 4 {
        bytes[i] = unsafe { *(base.checked_add(off + i)? as *const u8) };
        i += 1;
    }
    Some(u32::from_be_bytes(bytes))
}

fn cstr(base: usize, off: usize) -> Option<&'static [u8]> {
    let mut len = 0;
    loop {
        let b = unsafe { *(base.checked_add(off + len)? as *const u8) };
        if b == 0 {
            break;
        }
        len += 1;
        if len > 256 {
            return None;
        }
    }
    Some(unsafe { core::slice::from_raw_parts((base + off) as *const u8, len) })
}

fn be_value(base: usize, len: usize) -> Option<usize> {
    match len {
        4 => be32(base, 0).map(|v| v as usize),
        8 => {
            let hi = be32(base, 0)? as usize;
            let lo = be32(base, 4)? as usize;
            Some((hi << 32) | lo)
        }
        _ => None,
    }
}

/// Parse `/chosen`'s initrd range from the DTB.  Returns the physical range
/// so the boot path can reserve it before the frame allocator hands it out.
pub fn init_from_dtb(dtb: usize) -> Option<(usize, usize)> {
    if be32(dtb, 0)? != 0xd00d_feed {
        return None;
    }
    let totalsize = be32(dtb, 4)? as usize;
    let off_struct = be32(dtb, 8)? as usize;
    let off_strings = be32(dtb, 12)? as usize;
    let size_struct = be32(dtb, 36)? as usize;
    DTB_SIZE.store(totalsize, Ordering::Release);

    let strings = dtb.checked_add(off_strings)?;
    let mut p = dtb.checked_add(off_struct)?;
    let end = p.checked_add(size_struct)?;
    let mut initrd_start = None;
    let mut initrd_end = None;
    while p + 4 <= end {
        let token = be32(p, 0)?;
        p += 4;
        match token {
            1 => {
                // Skip the NUL-terminated node name and its alignment.
                while p < end && unsafe { *(p as *const u8) } != 0 {
                    p += 1;
                }
                p = (p + 1 + 3) & !3;
            }
            2 | 4 => {}
            3 => {
                let len = be32(p, 0)? as usize;
                let nameoff = be32(p, 4)? as usize;
                p += 8;
                let name = cstr(strings, nameoff)?;
                if name == b"linux,initrd-start" {
                    initrd_start = be_value(p, len);
                } else if name == b"linux,initrd-end" {
                    initrd_end = be_value(p, len);
                } else if name == b"bootargs" && len != 0 {
                    let bytes = unsafe { core::slice::from_raw_parts(p as *const u8, len) };
                    if bytes.windows(10).any(|w| w == b"canq.shell") {
                        SHELL_REQUESTED.store(true, Ordering::Release);
                    }
                    if bytes.windows(9).any(|w| w == b"canq.init") {
                        INIT_REQUESTED.store(true, Ordering::Release);
                    }
                    if bytes.windows(8).any(|w| w == b"canq.gfx") {
                        GFX_REQUESTED.store(true, Ordering::Release);
                    }
                }
                p = p.checked_add((len + 3) & !3)?;
            }
            9 => break,
            _ => return None,
        }
    }
    let start = initrd_start?;
    let end = initrd_end?;
    if start >= end {
        return None;
    }
    INITRD_START.store(start, Ordering::Release);
    INITRD_END.store(end, Ordering::Release);
    Some((start, end))
}

pub fn dtb_size() -> usize {
    DTB_SIZE.load(Ordering::Acquire)
}

pub fn shell_requested() -> bool {
    SHELL_REQUESTED.load(Ordering::Acquire)
}

pub fn init_requested() -> bool {
    INIT_REQUESTED.load(Ordering::Acquire)
}

pub fn gfx_requested() -> bool {
    GFX_REQUESTED.load(Ordering::Acquire)
}

fn archive() -> &'static [u8] {
    let start = INITRD_START.load(Ordering::Acquire);
    let end = INITRD_END.load(Ordering::Acquire);
    if start != 0 && end > start {
        unsafe { core::slice::from_raw_parts(start as *const u8, end - start) }
    } else {
        INITRAMFS
    }
}

fn hex8(data: &[u8], off: usize) -> Option<usize> {
    let mut value = 0usize;
    let mut i = 0;
    while i < 8 {
        let b = *data.get(off + i)?;
        let nibble = match b {
            b'0'..=b'9' => (b - b'0') as usize,
            b'a'..=b'f' => (b - b'a' + 10) as usize,
            b'A'..=b'F' => (b - b'A' + 10) as usize,
            _ => return None,
        };
        value = (value << 4) | nibble;
        i += 1;
    }
    Some(value)
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

/// Resolve a path to a file and its newc inode.  The loader uses the inode
/// to detect the same library reached through two paths (for example the
/// interpreter and `/lib/libc.so`).
pub fn lookup_full(path: &[u8]) -> Option<(&'static [u8], u64, u32)> {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    let data = archive();
    let mut off = 0;
    while off + 110 <= data.len() {
        if &data[off..off + 6] != b"070701" {
            return None;
        }
        let ino = hex8(data, off + 6)? as u64;
        let mode = (hex8(data, off + 14)? & 0o7777) as u32;
        let filesize = hex8(data, off + 54)?;
        let namesize = hex8(data, off + 94)?;
        let name_start = off + 110;
        let name_end = name_start.checked_add(namesize)?;
        if name_end > data.len() || namesize == 0 {
            return None;
        }
        let name = &data[name_start..name_end - 1];
        let data_start = align4(name_end);
        let data_end = data_start.checked_add(filesize)?;
        if data_end > data.len() {
            return None;
        }
        if name == path {
            return Some((&data[data_start..data_end], ino, 0o100000 | mode));
        }
        off = align4(data_end);
    }
    None
}

/// One immediate child of an archive-implied directory.
pub struct DirEntry {
    pub name: [u8; 64],
    pub name_len: usize,
    pub ino: u64,
    pub mode: u32,
}

fn child_component<'a>(name: &'a [u8], dir: &[u8]) -> Option<&'a [u8]> {
    let rest = if dir.is_empty() {
        name
    } else if name.len() > dir.len() && &name[..dir.len()] == dir && name[dir.len()] == b'/' {
        &name[dir.len() + 1..]
    } else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    let end = rest.iter().position(|&byte| byte == b'/').unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(&rest[..end])
    }
}

fn child_seen_before(data: &[u8], dir: &[u8], limit: usize, child: &[u8]) -> bool {
    let mut off = 0;
    while off + 110 <= limit {
        if &data[off..off + 6] != b"070701" {
            return false;
        }
        let Some(filesize) = hex8(data, off + 54) else {
            return false;
        };
        let Some(namesize) = hex8(data, off + 94) else {
            return false;
        };
        let name_start = off + 110;
        let Some(name_end) = name_start.checked_add(namesize) else {
            return false;
        };
        if name_end > data.len() || namesize == 0 {
            return false;
        }
        let name = &data[name_start..name_end - 1];
        if let Some(other) = child_component(name, dir) {
            if other == child {
                return true;
            }
        }
        off = align4(align4(name_end).saturating_add(filesize));
    }
    false
}

fn archive_dir_entry(dir: &[u8], index: usize) -> Option<DirEntry> {
    let data = archive();
    let mut ordinal = 0usize;
    let mut off = 0usize;
    while off + 110 <= data.len() {
        if &data[off..off + 6] != b"070701" {
            return None;
        }
        let ino = hex8(data, off + 6)? as u64;
        let filesize = hex8(data, off + 54)?;
        let namesize = hex8(data, off + 94)?;
        let name_start = off + 110;
        let name_end = name_start.checked_add(namesize)?;
        if name_end > data.len() || namesize == 0 {
            return None;
        }
        let name = &data[name_start..name_end - 1];
        if name == b"TRAILER!!!" {
            off = align4(align4(name_end).saturating_add(filesize));
            continue;
        }
        if let Some(child) = child_component(name, dir) {
            if !child_seen_before(data, dir, off, child) {
                if ordinal == index {
                    if child.len() > 64 {
                        return None;
                    }
                    let mut path = [0u8; 256];
                    let mut path_len = 0;
                    if !dir.is_empty() {
                        if dir.len() + 1 + child.len() > path.len() {
                            return None;
                        }
                        path[..dir.len()].copy_from_slice(dir);
                        path_len = dir.len();
                        path[path_len] = b'/';
                        path_len += 1;
                    } else if child.len() > path.len() {
                        return None;
                    }
                    path[path_len..path_len + child.len()].copy_from_slice(child);
                    let path_len = path_len + child.len();
                    let (entry_mode, entry_ino) = if let Some((_, full_ino, full_mode)) =
                        lookup_full(&path[..path_len])
                    {
                        (full_mode, full_ino)
                    } else {
                        (0o040755, 0x4000 + ino)
                    };
                    let mut entry = DirEntry {
                        name: [0; 64],
                        name_len: child.len(),
                        ino: entry_ino,
                        mode: entry_mode,
                    };
                    entry.name[..child.len()].copy_from_slice(child);
                    return Some(entry);
                }
                ordinal += 1;
            }
        }
        off = align4(align4(name_end).saturating_add(filesize));
    }
    None
}

/// Number of archived entries in a directory.  The VFS appends its mount
/// points after these entries when listing `/`.
pub fn dir_entry_count(path: &[u8]) -> usize {
    let mut n = 0;
    while dir_entry(path, n).is_some() {
        n += 1;
    }
    n
}

/// Return the `index`-th immediate child of an archive directory.
pub fn dir_entry(path: &[u8], index: usize) -> Option<DirEntry> {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    let path = path.strip_suffix(b"/").unwrap_or(path);
    if path == b"tmp" || path.starts_with(b"tmp/") {
        return None;
    }
    archive_dir_entry(path, index)
}

pub fn lookup_with_ino(path: &[u8]) -> Option<(&'static [u8], u64)> {
    lookup_full(path).map(|(data, ino, _)| (data, ino))
}

pub fn lookup(path: &[u8]) -> Option<&'static [u8]> {
    lookup_with_ino(path).map(|(data, _)| data)
}

/// True if `path` names a directory implied by the archive's file names.
pub fn is_dir(path: &[u8]) -> bool {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    if path.is_empty() {
        return true;
    }
    let data = archive();
    let mut off = 0;
    while off + 110 <= data.len() {
        if &data[off..off + 6] != b"070701" {
            return false;
        }
        let filesize = match hex8(data, off + 54) {
            Some(v) => v,
            None => return false,
        };
        let namesize = match hex8(data, off + 94) {
            Some(v) => v,
            None => return false,
        };
        let name_start = off + 110;
        let name_end = match name_start.checked_add(namesize) {
            Some(v) => v,
            None => return false,
        };
        if name_end > data.len() || namesize == 0 {
            return false;
        }
        let name = &data[name_start..name_end - 1];
        if name.len() > path.len() && &name[..path.len()] == path && name[path.len()] == b'/' {
            return true;
        }
        off = align4(align4(name_end).saturating_add(filesize));
    }
    false
}
