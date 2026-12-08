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
static FUZZ_REQUESTED: AtomicBool = AtomicBool::new(false);
static TRACE_REQUESTED: AtomicBool = AtomicBool::new(false);
static TRACE_ALL_REQUESTED: AtomicBool = AtomicBool::new(false);
static FUZZ_SEED: AtomicU64 = AtomicU64::new(0);
static FUZZ_ITERS: AtomicUsize = AtomicUsize::new(0);

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::sync::IrqSpinLock;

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

/// Parse the boot command line.  Tokens are whitespace (or NUL) separated;
/// unknown arguments are ignored.
fn parse_bootargs(bytes: &[u8]) {
    fn separator(b: u8) -> bool {
        matches!(b, 0 | b' ' | b'\t' | b'\n' | b'\r')
    }

    fn decimal(bytes: &[u8]) -> Option<u64> {
        if bytes.is_empty() {
            return None;
        }
        let mut value = 0u64;
        for &byte in bytes {
            if !byte.is_ascii_digit() {
                return None;
            }
            value = value.checked_mul(10)?.checked_add((byte - b'0') as u64)?;
        }
        Some(value)
    }

    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && separator(bytes[i]) {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && !separator(bytes[i]) {
            i += 1;
        }
        let token = &bytes[start..i];
        if token == b"canq.shell" {
            SHELL_REQUESTED.store(true, Ordering::Release);
        } else if token == b"canq.init" {
            INIT_REQUESTED.store(true, Ordering::Release);
        } else if token == b"canq.gfx" {
            GFX_REQUESTED.store(true, Ordering::Release);
        } else if token == b"canq.trace" {
            TRACE_REQUESTED.store(true, Ordering::Release);
        } else if token == b"canq.trace.all" {
            TRACE_REQUESTED.store(true, Ordering::Release);
            TRACE_ALL_REQUESTED.store(true, Ordering::Release);
        } else if let Some(value) = token.strip_prefix(b"canq.fuzz=") {
            if let Some(seed) = decimal(value) {
                FUZZ_SEED.store(seed, Ordering::Release);
                FUZZ_REQUESTED.store(true, Ordering::Release);
            }
        } else if let Some(value) = token.strip_prefix(b"canq.fuzz_iters=") {
            if let Some(iters) = decimal(value) {
                let iters = core::cmp::min(iters, 1_000_000) as usize;
                if iters != 0 {
                    FUZZ_ITERS.store(iters, Ordering::Release);
                }
            }
        }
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
                    parse_bootargs(bytes);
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

pub fn trace_requested() -> bool {
    TRACE_REQUESTED.load(Ordering::Acquire)
}

pub fn trace_all_requested() -> bool {
    TRACE_ALL_REQUESTED.load(Ordering::Acquire)
}

pub fn fuzz_requested() -> bool {
    FUZZ_REQUESTED.load(Ordering::Acquire)
}

pub fn fuzz_seed() -> u64 {
    FUZZ_SEED.load(Ordering::Acquire)
}

pub fn fuzz_iters() -> usize {
    match FUZZ_ITERS.load(Ordering::Acquire) {
        0 => 10_000,
        iters => iters,
    }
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

const INDEX_CAP: usize = 16384;

#[derive(Clone, Copy)]
struct IndexEntry {
    hash: u64,
    name_off: u32,
    name_len: u32,
    data_off: u32,
    size: u32,
    ino: u64,
    mode: u32,
    first_child: u32,
    last_child: u32,
    next_sibling: u32,
    flags: u8,
}

const INDEX_NONE: u32 = u32::MAX;

const EMPTY_INDEX_ENTRY: IndexEntry = IndexEntry {
    hash: 0,
    name_off: 0,
    name_len: 0,
    data_off: 0,
    size: 0,
    ino: 0,
    mode: 0,
    first_child: INDEX_NONE,
    last_child: INDEX_NONE,
    next_sibling: INDEX_NONE,
    flags: 0,
};

const INDEX_USED: u8 = 1;
const INDEX_DIR: u8 = 2;

struct IndexTable {
    entries: [IndexEntry; INDEX_CAP],
    len: usize,
    full: bool,
    ready: bool,
    root_first: u32,
    root_last: u32,
}

impl IndexTable {
    const fn new() -> Self {
        Self {
            entries: [EMPTY_INDEX_ENTRY; INDEX_CAP],
            len: 0,
            full: false,
            ready: false,
            root_first: INDEX_NONE,
            root_last: INDEX_NONE,
        }
    }
}

static INDEX: IrqSpinLock<IndexTable> = IrqSpinLock::new(IndexTable::new());

fn path_hash(path: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in path {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn index_insert(
    table: &mut IndexTable,
    data: &[u8],
    path: &[u8],
    data_off: usize,
    size: usize,
    ino: u64,
    mode: u32,
    is_dir: bool,
) -> bool {
    if path.is_empty() || path.len() > u32::MAX as usize {
        return true;
    }
    let hash = path_hash(path);
    let mut slot = (hash as usize) & (INDEX_CAP - 1);
    let mut probes = 0;
    while probes < INDEX_CAP {
        let entry = &table.entries[slot];
        if entry.flags & INDEX_USED == 0 {
            let start = path.as_ptr() as usize - data.as_ptr() as usize;
            if start > u32::MAX as usize || start + path.len() > data.len() {
                return true;
            }
            table.entries[slot] = IndexEntry {
                hash,
                name_off: start as u32,
                name_len: path.len() as u32,
                data_off: data_off as u32,
                size: size as u32,
                ino,
                mode,
                first_child: INDEX_NONE,
                last_child: INDEX_NONE,
                next_sibling: INDEX_NONE,
                flags: INDEX_USED | if is_dir { INDEX_DIR } else { 0 },
            };
            table.len += 1;
            return true;
        }
        if entry.hash == hash {
            let start = entry.name_off as usize;
            let end = start + entry.name_len as usize;
            if end <= data.len() && &data[start..end] == path {
                return true;
            }
        }
        slot = (slot + 1) & (INDEX_CAP - 1);
        probes += 1;
    }
    false
}

fn build_index(table: &mut IndexTable) {
    table.len = 0;
    table.full = false;
    table.root_first = INDEX_NONE;
    table.root_last = INDEX_NONE;
    let data = archive();
    let mut off = 0usize;
    while off + 110 <= data.len() {
        if &data[off..off + 6] != b"070701" {
            table.full = true;
            break;
        }
        let ino = match hex8(data, off + 6) {
            Some(value) => value as u64,
            None => break,
        };
        let mode = match hex8(data, off + 14) {
            Some(value) => (value & 0o7777) as u32,
            None => break,
        };
        let filesize = match hex8(data, off + 54) {
            Some(value) => value,
            None => break,
        };
        let namesize = match hex8(data, off + 94) {
            Some(value) => value,
            None => break,
        };
        let name_start = off + 110;
        let name_end = match name_start.checked_add(namesize) {
            Some(value) => value,
            None => break,
        };
        if name_end > data.len() || namesize == 0 {
            break;
        }
        let name = &data[name_start..name_end - 1];
        let data_start = align4(name_end);
        let data_end = match data_start.checked_add(filesize) {
            Some(value) => value,
            None => break,
        };
        if data_end > data.len() {
            break;
        }
        if name != b"TRAILER!!!" {
            if !index_insert(table, data, name, data_start, filesize, ino, mode, false) {
                table.full = true;
                break;
            }
            let mut i = 0;
            while i < name.len() {
                if name[i] == b'/' {
                    if !index_insert(table, data, &name[..i], 0, 0, 0, 0o040755, true) {
                        table.full = true;
                        break;
                    }
                }
                i += 1;
            }
            if table.full {
                break;
            }
        }
        off = align4(data_end);
    }
    if !table.full {
        link_children(table);
    }
    table.ready = true;
}

fn index_find_slot(table: &IndexTable, data: &[u8], path: &[u8]) -> Option<usize> {
    if path.is_empty() {
        return None;
    }
    let hash = path_hash(path);
    let mut slot = (hash as usize) & (INDEX_CAP - 1);
    let mut probes = 0;
    while probes < INDEX_CAP {
        let entry = &table.entries[slot];
        if entry.flags & INDEX_USED == 0 {
            return None;
        }
        if entry.hash == hash {
            let start = entry.name_off as usize;
            let end = start + entry.name_len as usize;
            if end <= data.len() && &data[start..end] == path {
                return Some(slot);
            }
        }
        slot = (slot + 1) & (INDEX_CAP - 1);
        probes += 1;
    }
    None
}

fn link_children(table: &mut IndexTable) {
    let data = archive();
    let mut slot = 0usize;
    while slot < INDEX_CAP {
        let entry = table.entries[slot];
        if entry.flags & INDEX_USED == 0 {
            slot += 1;
            continue;
        }
        let start = entry.name_off as usize;
        let end = start + entry.name_len as usize;
        if end > data.len() {
            slot += 1;
            continue;
        }
        let path = &data[start..end];
        let parent = if let Some(pos) = path.iter().rposition(|&byte| byte == b'/') {
            index_find_slot(table, data, &path[..pos])
        } else {
            None
        };
        match parent {
            Some(parent) => {
                if table.entries[parent].flags & INDEX_DIR != 0 {
                    let last = table.entries[parent].last_child;
                    if last == INDEX_NONE {
                        table.entries[parent].first_child = slot as u32;
                    } else {
                        table.entries[last as usize].next_sibling = slot as u32;
                    }
                    table.entries[parent].last_child = slot as u32;
                }
            }
            None => {
                let last = table.root_last;
                if last == INDEX_NONE {
                    table.root_first = slot as u32;
                } else {
                    table.entries[last as usize].next_sibling = slot as u32;
                }
                table.root_last = slot as u32;
            }
        }
        slot += 1;
    }
}

fn index_dir_entry(path: &[u8], index: usize) -> Option<DirEntry> {
    let data = archive();
    let mut table = INDEX.lock();
    if !table.ready {
        build_index(&mut table);
    }
    if table.full {
        return None;
    }
    let first = if path.is_empty() {
        table.root_first
    } else {
        let slot = index_find_slot(&table, data, path)?;
        if table.entries[slot].flags & INDEX_DIR == 0 {
            return None;
        }
        table.entries[slot].first_child
    };
    let mut child = first;
    let mut i = 0usize;
    while child != INDEX_NONE && i < index {
        child = table.entries[child as usize].next_sibling;
        i += 1;
    }
    if child == INDEX_NONE {
        return None;
    }
    let entry = table.entries[child as usize];
    let name_start = entry.name_off as usize
        + if path.is_empty() { 0 } else { path.len() + 1 };
    let name_end = entry.name_off as usize + entry.name_len as usize;
    if name_start > name_end || name_end > data.len() || name_end - name_start > 64 {
        return None;
    }
    let mut name = [0u8; 64];
    name[..name_end - name_start].copy_from_slice(&data[name_start..name_end]);
    let is_dir = entry.flags & INDEX_DIR != 0;
    Some(DirEntry {
        name,
        name_len: name_end - name_start,
        ino: if is_dir {
            0x4000_0000_0000_0000 | entry.hash
        } else {
            entry.ino
        },
        mode: if is_dir {
            0o040755
        } else {
            0o100000 | entry.mode
        },
    })
}

/// Build the initramfs path index.  Called once at boot, before user mode.
pub fn init_index() {
    let mut table = INDEX.lock();
    if !table.ready {
        build_index(&mut table);
    }
}

fn index_lookup(path: &[u8]) -> Option<IndexEntry> {
    let data = archive();
    let mut table = INDEX.lock();
    if !table.ready {
        build_index(&mut table);
    }
    if table.full {
        return None;
    }
    let hash = path_hash(path);
    let mut slot = (hash as usize) & (INDEX_CAP - 1);
    let mut probes = 0;
    while probes < INDEX_CAP {
        let entry = &table.entries[slot];
        if entry.flags & INDEX_USED == 0 {
            return None;
        }
        if entry.hash == hash {
            let start = entry.name_off as usize;
            let end = start + entry.name_len as usize;
            if end <= data.len() && &data[start..end] == path {
                return Some(*entry);
            }
        }
        slot = (slot + 1) & (INDEX_CAP - 1);
        probes += 1;
    }
    None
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
    if path.is_empty() {
        return None;
    }
    if let Some(entry) = index_lookup(path) {
        if entry.flags & INDEX_DIR != 0 {
            return None;
        }
        let data = archive();
        let start = entry.data_off as usize;
        let end = start + entry.size as usize;
        if end <= data.len() {
            return Some((&data[start..end], entry.ino, 0o100000 | entry.mode));
        }
    }
    lookup_full_scan(path)
}

fn lookup_full_scan(path: &[u8]) -> Option<(&'static [u8], u64, u32)> {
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
    if let Some(entry) = index_dir_entry(path, index) {
        return Some(entry);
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
    if let Some(entry) = index_lookup(path) {
        return entry.flags & INDEX_DIR != 0;
    }
    is_dir_scan(path)
}

fn is_dir_scan(path: &[u8]) -> bool {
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
