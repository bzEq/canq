//! Initramfs-backed VFS with a small writable overlay.
//!
//! Static files reference the reserved Limine module directly.  A fixed
//! overlay provides `/tmp`, `/run` and `/dev` files for userland; device
//! nodes cover the framebuffer and the usual null/zero sinks.

use core::sync::atomic::{AtomicUsize, Ordering};

use canq_common::vfs::{PathOps, ResolveError};

use crate::initramfs;
use crate::sync::SyncUnsafeCell;

pub const MAX_FILES: usize = 32768;
pub const ROOT_INDEX: u16 = 0;
pub const FB_INDEX: u16 = 0xff00;
pub const NULL_INDEX: u16 = 0xfe00;
pub const ZERO_INDEX: u16 = 0xfe01;
pub const EVENT0_INDEX: u16 = 0xfe02;
pub const EVENT1_INDEX: u16 = 0xfe03;
pub const PTMX_INDEX: u16 = 0xfe04;
pub const TTY_INDEX: u16 = 0xfe05;
pub const PTY_MASTER_BASE: u16 = 0xfd00;
pub const PTY_SLAVE_BASE: u16 = 0xfd10;
const WRITABLE_BASE: u16 = 0x8000;
pub(crate) const MAX_WRITABLE: usize = 4096;
const FILE_CAP: usize = 128 * 1024;
const POOL_SIZE: usize = 64 * 1024 * 1024;
const MAX_PATH: usize = 256;

#[derive(Clone, Copy)]
struct File {
    path: [u8; MAX_PATH],
    path_len: u16,
    data: &'static [u8],
}

impl File {
    const EMPTY: Self = Self {
        path: [0; MAX_PATH],
        path_len: 0,
        data: &[],
    };

    fn path(&self) -> &[u8] {
        &self.path[..self.path_len as usize]
    }
}

#[derive(Clone, Copy)]
struct Writable {
    used: bool,
    dir: bool,
    symlink: bool,
    path: [u8; MAX_PATH],
    path_len: u16,
    start: u32,
    cap: u32,
    len: u32,
}

impl Writable {
    const EMPTY: Self = Self {
        used: false,
        dir: false,
        symlink: false,
        path: [0; MAX_PATH],
        path_len: 0,
        start: 0,
        cap: 0,
        len: 0,
    };

    fn path(&self) -> &[u8] {
        &self.path[..self.path_len as usize]
    }
}

static FILES: SyncUnsafeCell<[File; MAX_FILES]> = SyncUnsafeCell::new([File::EMPTY; MAX_FILES]);
static WRITABLE: SyncUnsafeCell<[Writable; MAX_WRITABLE]> =
    SyncUnsafeCell::new([Writable::EMPTY; MAX_WRITABLE]);
#[repr(align(4096))]
struct Pool([u8; POOL_SIZE]);

static POOL: SyncUnsafeCell<Pool> = SyncUnsafeCell::new(Pool([0; POOL_SIZE]));
static POOL_NEXT: AtomicUsize = AtomicUsize::new(0);
static COUNT: AtomicUsize = AtomicUsize::new(0);

fn files() -> &'static mut [File; MAX_FILES] {
    unsafe { &mut *FILES.get() }
}

fn writables() -> &'static mut [Writable; MAX_WRITABLE] {
    unsafe { &mut *WRITABLE.get() }
}

fn pool() -> &'static mut [u8] {
    unsafe { &mut (*POOL.get()).0 }
}

fn ensure_storage(entry: &mut Writable) -> bool {
    if entry.cap != 0 {
        return true;
    }
    let start = POOL_NEXT.fetch_add(FILE_CAP, Ordering::AcqRel);
    if start + FILE_CAP > POOL_SIZE {
        return false;
    }
    entry.start = start as u32;
    entry.cap = FILE_CAP as u32;
    true
}

fn writable(index: u16) -> Option<&'static mut Writable> {
    if index < WRITABLE_BASE || index as usize >= WRITABLE_BASE as usize + MAX_WRITABLE {
        return None;
    }
    let slot = (index - WRITABLE_BASE) as usize;
    if !writables()[slot].used {
        return None;
    }
    Some(&mut writables()[slot])
}

pub fn is_writable(index: u16) -> bool {
    writable(index).is_some()
}

/// Whether an initramfs or overlay path carries execute permission.
pub fn is_executable(index: u16) -> bool {
    let path = path_of(index);
    path.starts_with(b"/bin/")
        || path.starts_with(b"/sbin/")
        || path.starts_with(b"/usr/bin/")
        || path.starts_with(b"/usr/sbin/")
        || path.starts_with(b"/usr/libexec/")
}

/// Populate the static table and create the writable roots.
pub fn init(archive: &'static [u8]) {
    let table = files();
    let mut count = 0usize;
    initramfs::for_each(archive, |path, data| {
        if count == MAX_FILES {
            return;
        }
        let copy = core::cmp::min(path.len(), MAX_PATH - 1);
        let mut full = [0u8; MAX_PATH];
        full[0] = b'/';
        full[1..1 + copy].copy_from_slice(&path[..copy]);
        table[count] = File {
            path: full,
            path_len: (copy + 1) as u16,
            data,
        };
        if count < 16 {
            crate::println!(
                "canq-x86: vfs /{} ({} bytes)",
                core::str::from_utf8(&path[..copy]).unwrap_or("?"),
                data.len()
            );
        }
        count += 1;
    });
    COUNT.store(count, Ordering::Release);

    // Materialize the implicit directory hierarchy so opendir/getdents work
    // on initramfs paths.
    for index in 0..count {
        let path = table[index].path;
        let path_len = table[index].path_len as usize;
        for position in 1..path_len {
            if path[position] == b'/' {
                let _ = create_dir(&path[..position]);
            }
        }
    }

    for dir in [
        "/tmp",
        "/run",
        "/var",
        "/var/run",
        "/var/log",
        "/root",
        "/dev",
        "/dev/pts",
        "/etc",
        "/etc/X11",
        "/etc/X11/xorg.conf.d",
        "/usr",
        "/usr/lib",
        "/usr/lib/xorg",
        "/usr/lib/xorg/modules",
        "/usr/lib/xorg/modules/drivers",
        "/usr/lib/xorg/modules/input",
        "/usr/lib/xorg/modules/extensions",
        "/usr/share",
        "/usr/share/X11",
        "/usr/share/X11/xorg.conf.d",
    ] {
        let _ = create_dir(dir.as_bytes());
    }
}

pub fn count() -> usize {
    COUNT.load(Ordering::Acquire)
}

fn device_index(path: &[u8]) -> Option<u16> {
    match path {
        b"/dev/fb0" => Some(FB_INDEX),
        b"/dev/null" => Some(NULL_INDEX),
        b"/dev/zero" => Some(ZERO_INDEX),
        b"/dev/event0" => Some(EVENT0_INDEX),
        b"/dev/event1" => Some(EVENT1_INDEX),
        b"/dev/ptmx" => Some(PTMX_INDEX),
        b"/dev/tty" => Some(TTY_INDEX),
        _ => None,
    }
}

/// PTY master number for a descriptor index.
pub fn pty_master(index: u16) -> Option<usize> {
    if index >= PTY_MASTER_BASE && index < PTY_MASTER_BASE + crate::pty::MAX_PTYS as u16 {
        Some((index - PTY_MASTER_BASE) as usize)
    } else {
        None
    }
}

/// PTY slave number for a descriptor index.
pub fn pty_slave(index: u16) -> Option<usize> {
    if index >= PTY_SLAVE_BASE && index < PTY_SLAVE_BASE + crate::pty::MAX_PTYS as u16 {
        Some((index - PTY_SLAVE_BASE) as usize)
    } else {
        None
    }
}

pub fn pty_master_index(number: usize) -> u16 {
    PTY_MASTER_BASE + number as u16
}

pub fn pty_slave_index(number: usize) -> u16 {
    PTY_SLAVE_BASE + number as u16
}

/// Resolve an absolute path to a VFS index (0 is the root directory).
pub fn lookup(path: &[u8]) -> Option<u16> {
    if path == b"/" {
        return Some(ROOT_INDEX);
    }
    if let Some(index) = device_index(path) {
        return Some(index);
    }
    if let Some(rest) = path.strip_prefix(b"/dev/pts/") {
        let mut number = 0usize;
        let mut digits = 0;
        for &byte in rest {
            if !byte.is_ascii_digit() {
                return None;
            }
            number = number
                .checked_mul(10)?
                .checked_add((byte - b'0') as usize)?;
            digits += 1;
        }
        if digits != 0 && number < crate::pty::MAX_PTYS {
            return Some(pty_slave_index(number));
        }
    }
    let table = files();
    for index in 0..COUNT.load(Ordering::Acquire) {
        if table[index].path() == path {
            return Some((index + 1) as u16);
        }
    }
    let table = writables();
    for slot in 0..MAX_WRITABLE {
        if table[slot].used && table[slot].path() == path {
            return Some(WRITABLE_BASE + slot as u16);
        }
    }
    None
}

struct ResolveOps;

impl PathOps for ResolveOps {
    type Node = u16;

    fn lookup_exact(&self, path: &[u8]) -> Option<u16> {
        lookup(path)
    }

    fn is_dir(&self, node: u16) -> bool {
        is_dir(node)
    }

    fn is_symlink(&self, node: u16) -> bool {
        symlink_target(node).is_some()
    }

    fn readlink(&self, node: u16, out: &mut [u8; MAX_PATH]) -> Option<usize> {
        let target = symlink_target(node)?;
        if target.len() > out.len() {
            return None;
        }
        out[..target.len()].copy_from_slice(target);
        Some(target.len())
    }
}

/// Resolve an absolute path, following symlinks according to `follow`.
/// Returns the node index and the canonical path length in `canon`.
pub fn resolve(
    path: &[u8],
    follow: bool,
    canon: &mut [u8; MAX_PATH],
) -> Result<(u16, usize), ResolveError> {
    canq_common::vfs::resolve(&ResolveOps, path, follow, canon)
}

pub fn is_fb(index: u16) -> bool {
    index == FB_INDEX
}

pub fn is_null(index: u16) -> bool {
    index == NULL_INDEX
}

pub fn is_zero(index: u16) -> bool {
    index == ZERO_INDEX
}

pub fn is_device(index: u16) -> bool {
    is_fb(index)
        || is_null(index)
        || is_zero(index)
        || input_index(index).is_some()
        || index == PTMX_INDEX
        || index == TTY_INDEX
        || pty_master(index).is_some()
        || pty_slave(index).is_some()
}

/// Evdev device number for `/dev/eventN`, if `index` is an input device.
pub fn input_index(index: u16) -> Option<usize> {
    match index {
        EVENT0_INDEX => Some(0),
        EVENT1_INDEX => Some(1),
        _ => None,
    }
}

pub fn is_dir(index: u16) -> bool {
    if index == ROOT_INDEX {
        return true;
    }
    if let Some(entry) = writable(index) {
        return entry.dir;
    }
    if index <= ROOT_INDEX || is_device(index) {
        return false;
    }
    let path = path_of(index);
    if path.is_empty() {
        return false;
    }

    // A path is a directory when anything below it exists.
    for file in &files()[..COUNT.load(Ordering::Acquire)] {
        let candidate = file.path();
        if candidate.len() > path.len()
            && candidate.starts_with(path)
            && candidate[path.len()] == b'/'
        {
            return true;
        }
    }
    let prefix = path;
    for entry in &writables()[..MAX_WRITABLE] {
        if entry.used {
            let candidate = entry.path();
            if candidate.len() > prefix.len()
                && candidate.starts_with(prefix)
                && candidate[prefix.len()] == b'/'
            {
                return true;
            }
        }
    }
    false
}

pub fn data(index: u16) -> Option<&'static [u8]> {
    if is_device(index) {
        return None;
    }
    if let Some(entry) = writable(index) {
        if entry.dir {
            return None;
        }
        let len = entry.len as usize;
        if len == 0 {
            return Some(&[]);
        }
        return Some(unsafe {
            core::slice::from_raw_parts(pool().as_ptr().add(entry.start as usize), len)
        });
    }
    if index <= ROOT_INDEX || index as usize > COUNT.load(Ordering::Acquire) {
        return None;
    }
    Some(files()[index as usize - 1].data)
}

pub fn path_of(index: u16) -> &'static [u8] {
    match index {
        ROOT_INDEX => b"/",
        FB_INDEX => b"/dev/fb0",
        NULL_INDEX => b"/dev/null",
        ZERO_INDEX => b"/dev/zero",
        EVENT0_INDEX => b"/dev/event0",
        EVENT1_INDEX => b"/dev/event1",
        PTMX_INDEX => b"/dev/ptmx",
        TTY_INDEX => b"/dev/tty",
        _ => {
            if pty_master(index).is_some() {
                return b"/dev/ptmx";
            }
            if let Some(number) = pty_slave(index) {
                const SLAVES: [&[u8]; crate::pty::MAX_PTYS] = [
                    b"/dev/pts/0",
                    b"/dev/pts/1",
                    b"/dev/pts/2",
                    b"/dev/pts/3",
                    b"/dev/pts/4",
                    b"/dev/pts/5",
                    b"/dev/pts/6",
                    b"/dev/pts/7",
                    b"/dev/pts/8",
                    b"/dev/pts/9",
                    b"/dev/pts/10",
                    b"/dev/pts/11",
                    b"/dev/pts/12",
                    b"/dev/pts/13",
                    b"/dev/pts/14",
                    b"/dev/pts/15",
                ];
                return SLAVES[number];
            }
            if let Some(entry) = writable(index) {
                return entry.path();
            }
            if index > ROOT_INDEX && index as usize <= COUNT.load(Ordering::Acquire) {
                return files()[index as usize - 1].path();
            }
            b""
        }
    }
}

fn parent_path(path: &[u8]) -> Option<(&[u8], &[u8])> {
    let slash = path.iter().rposition(|&byte| byte == b'/')?;
    let parent = if slash == 0 {
        &path[..1]
    } else {
        &path[..slash]
    };
    let name = &path[slash + 1..];
    if name.is_empty() {
        return None;
    }
    Some((parent, name))
}

fn create_entry(path: &[u8], dir: bool) -> Option<u16> {
    if path.is_empty() || path.len() >= MAX_PATH || lookup(path).is_some() {
        return None;
    }
    let (parent, _) = parent_path(path)?;
    if !is_dir(lookup(parent)?) {
        return None;
    }
    let table = writables();
    for slot in 0..MAX_WRITABLE {
        if table[slot].used {
            continue;
        }
        let mut entry = Writable::EMPTY;
        entry.used = true;
        entry.dir = dir;
        entry.path[..path.len()].copy_from_slice(path);
        entry.path_len = path.len() as u16;
        table[slot] = entry;
        if crate::persist::owns(path) {
            crate::persist::save();
        }
        return Some(WRITABLE_BASE + slot as u16);
    }
    None
}

/// Create a regular file in the overlay.  The parent must be a directory.
pub fn create(path: &[u8]) -> Option<u16> {
    create_entry(path, false)
}

/// Live overlay entry by slot, used by the persistent store writer.
pub(crate) fn overlay_entry(slot: usize) -> Option<(&'static [u8], bool, u16)> {
    if slot >= MAX_WRITABLE {
        return None;
    }
    let table = writables();
    if !table[slot].used {
        return None;
    }
    let entry = &table[slot];
    Some((entry.path(), entry.dir, WRITABLE_BASE + slot as u16))
}

pub fn create_dir(path: &[u8]) -> Option<u16> {
    create_entry(path, true)
}

/// Create an overlay symlink whose target is stored as its contents.
pub fn create_symlink(path: &[u8], target: &[u8]) -> Option<u16> {
    let index = create_entry(path, false)?;
    let entry = writable(index)?;
    entry.symlink = true;
    if write(index, 0, target) != target.len() {
        entry.used = false;
        return None;
    }
    Some(index)
}

/// Target of an overlay symlink, if that path is one.
pub fn symlink_target(index: u16) -> Option<&'static [u8]> {
    let entry = writable(index)?;
    if !entry.symlink {
        return None;
    }
    data(index)
}

/// Write bytes into a writable file at `offset`, growing it when needed.
pub fn write(index: u16, offset: u64, bytes: &[u8]) -> usize {
    let (written, persistent) = {
        let Some(entry) = writable(index) else {
            return 0;
        };
        if entry.dir || !ensure_storage(entry) {
            return 0;
        }
        let offset = offset as usize;
        let cap = entry.cap as usize;
        if offset >= cap {
            return 0;
        }
        let n = core::cmp::min(bytes.len(), cap - offset);
        let start = entry.start as usize;
        pool()[start + offset..start + offset + n].copy_from_slice(&bytes[..n]);
        entry.len = entry.len.max((offset + n) as u32);
        (n, crate::persist::owns(entry.path()))
    };
    if persistent && written != 0 {
        crate::persist::save();
    }
    written
}

/// Physical address backing `offset` in a writable overlay file.
pub fn backing_phys(index: u16, offset: u64) -> Option<u64> {
    let entry = writable(index)?;
    if entry.dir || offset > entry.len as u64 {
        return None;
    }
    let addr = pool().as_ptr() as u64 + entry.start as u64 + offset;
    crate::virt_to_phys(addr)
}

pub fn truncate(index: u16) -> bool {
    set_len(index, 0)
}

/// Resize a writable file, zero-filling an extension.
pub fn set_len(index: u16, len: u64) -> bool {
    let persistent = {
        let Some(entry) = writable(index) else {
            return false;
        };
        if entry.dir {
            return false;
        }
        let old = entry.len as usize;
        let len = len as usize;
        if len > entry.cap as usize && !ensure_storage(entry) {
            return false;
        }
        if len > entry.cap as usize {
            return false;
        }
        let start = entry.start as usize;
        if len > old {
            pool()[start + old..start + len].fill(0);
        } else if len < old {
            pool()[start + len..start + old].fill(0);
        }
        entry.len = len as u32;
        crate::persist::owns(entry.path())
    };
    if persistent {
        crate::persist::save();
    }
    true
}

pub fn unlink(path: &[u8]) -> bool {
    let table = writables();
    for slot in 0..MAX_WRITABLE {
        if table[slot].used && table[slot].path() == path {
            if table[slot].dir {
                // Only empty directories may be removed.
                let path = table[slot].path();
                for other in &table[..] {
                    if other.used
                        && other.path().len() > path.len()
                        && other.path().starts_with(path)
                        && other.path()[path.len()] == b'/'
                    {
                        return false;
                    }
                }
            }
            let persistent = crate::persist::owns(table[slot].path());
            table[slot] = Writable::EMPTY;
            if persistent {
                crate::persist::save();
            }
            return true;
        }
    }
    false
}

/// Rename an overlay file.  Static initramfs files are copied because the
/// read-only image cannot be modified.
pub fn rename_path(old: &[u8], new: &[u8]) -> bool {
    if new.is_empty() || new.len() >= MAX_PATH || old == new {
        return false;
    }
    let Some(parent) = parent_path(new).map(|(parent, _)| parent) else {
        return false;
    };
    if !lookup(parent).is_some_and(is_dir) {
        return false;
    }
    let table = writables();
    for slot in 0..MAX_WRITABLE {
        if !table[slot].used || table[slot].path() != old || table[slot].dir {
            continue;
        }
        if lookup(new).is_some() && !unlink(new) {
            return false;
        }
        table[slot].path[..new.len()].copy_from_slice(new);
        table[slot].path_len = new.len() as u16;
        if crate::persist::owns(old) || crate::persist::owns(new) {
            crate::persist::save();
        }
        return true;
    }
    let Some(index) = lookup(old) else {
        return false;
    };
    let Some(data) = data(index) else {
        return false;
    };
    let Some(created) = create(new) else {
        return false;
    };
    write(created, 0, data) == data.len()
}

#[derive(Clone, Copy)]
pub struct DirEntry {
    pub name: &'static [u8],
    pub ino: u64,
    pub kind: u8,
}

pub const DT_DIR: u8 = 4;
pub const DT_REG: u8 = 8;

fn immediate_child<'a>(path: &'a [u8], dir: &[u8]) -> Option<&'a [u8]> {
    let relative = if dir == b"/" {
        path.strip_prefix(b"/")?
    } else {
        if path.len() <= dir.len() || !path.starts_with(dir) || path[dir.len()] != b'/' {
            return None;
        }
        &path[dir.len() + 1..]
    };
    let end = relative
        .iter()
        .position(|&byte| byte == b'/')
        .unwrap_or(relative.len());
    if end == 0 {
        None
    } else {
        Some(&relative[..end])
    }
}

fn name_seen_before(dir: &[u8], name: &[u8], entry_index: usize, source: u8) -> bool {
    // source 0 = static, 1 = writable
    let total_static = COUNT.load(Ordering::Acquire);
    if source == 0 {
        for i in 0..entry_index {
            if let Some(candidate) = immediate_child(files()[i].path(), dir) {
                if candidate == name {
                    return true;
                }
            }
        }
        return false;
    }
    for i in 0..total_static {
        if let Some(candidate) = immediate_child(files()[i].path(), dir) {
            if candidate == name {
                return true;
            }
        }
    }
    for i in 0..entry_index {
        if writables()[i].used {
            if let Some(candidate) = immediate_child(writables()[i].path(), dir) {
                if candidate == name {
                    return true;
                }
            }
        }
    }
    false
}

/// Return the `ordinal`-th entry of directory `index`.
pub fn child(index: u16, ordinal: usize) -> Option<DirEntry> {
    if !is_dir(index) {
        return None;
    }
    match ordinal {
        0 => {
            return Some(DirEntry {
                name: b".",
                ino: 1,
                kind: DT_DIR,
            })
        }
        1 => {
            return Some(DirEntry {
                name: b"..",
                ino: 1,
                kind: DT_DIR,
            })
        }
        _ => {}
    }

    let dir = path_of(index);
    let wanted = ordinal - 2;
    let mut seen = 0usize;

    for i in 0..COUNT.load(Ordering::Acquire) {
        let path = files()[i].path();
        let Some(name) = immediate_child(path, dir) else {
            continue;
        };
        if name_seen_before(dir, name, i, 0) {
            continue;
        }
        if seen == wanted {
            let kind = if path.len() > dir.len() + name.len() + 1 {
                DT_DIR
            } else {
                DT_REG
            };
            return Some(DirEntry {
                name,
                ino: i as u64 + 2,
                kind,
            });
        }
        seen += 1;
    }

    for i in 0..MAX_WRITABLE {
        if !writables()[i].used {
            continue;
        }
        let path = writables()[i].path();
        let Some(name) = immediate_child(path, dir) else {
            continue;
        };
        if name_seen_before(dir, name, i, 1) {
            continue;
        }
        if seen == wanted {
            let full = lookup(path).unwrap_or(0);
            return Some(DirEntry {
                name,
                ino: i as u64 + 0x8000,
                kind: if is_dir(full) { DT_DIR } else { DT_REG },
            });
        }
        seen += 1;
    }

    None
}
