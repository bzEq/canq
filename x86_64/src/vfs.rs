//! Read-only initramfs-backed VFS for the x86_64 userland.
//!
//! The archive lives in bootloader memory reserved by the frame allocator, so
//! file data can be referenced directly for the lifetime of the system.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::initramfs;
use crate::sync::SyncUnsafeCell;

pub const MAX_FILES: usize = 32;
pub const ROOT_INDEX: u16 = 0;
pub const FB_INDEX: u16 = 0xff00;

#[derive(Clone, Copy)]
struct File {
    path: [u8; 64],
    path_len: u8,
    data: &'static [u8],
}

impl File {
    const EMPTY: Self = Self {
        path: [0; 64],
        path_len: 0,
        data: &[],
    };

    fn path(&self) -> &[u8] {
        &self.path[..self.path_len as usize]
    }
}

static FILES: SyncUnsafeCell<[File; MAX_FILES]> = SyncUnsafeCell::new([File::EMPTY; MAX_FILES]);
static COUNT: AtomicUsize = AtomicUsize::new(0);

fn files() -> &'static mut [File; MAX_FILES] {
    unsafe { &mut *FILES.get() }
}

/// Populate the VFS from the initramfs archive.
pub fn init(archive: &'static [u8]) {
    let table = files();
    let mut count = 0usize;
    initramfs::for_each(archive, |path, data| {
        if count == MAX_FILES {
            return;
        }
        let copy = core::cmp::min(path.len(), 63);
        let mut full = [0u8; 64];
        full[0] = b'/';
        full[1..1 + copy].copy_from_slice(&path[..copy]);
        table[count] = File {
            path: full,
            path_len: (copy + 1) as u8,
            data,
        };
        crate::println!(
            "canq-x86: vfs /{} ({} bytes)",
            core::str::from_utf8(&path[..copy]).unwrap_or("?"),
            data.len()
        );
        count += 1;
    });
    COUNT.store(count, Ordering::Release);
}

pub fn count() -> usize {
    COUNT.load(Ordering::Acquire)
}

/// Resolve an absolute path to a VFS index (0 is the root directory).
pub fn lookup(path: &[u8]) -> Option<u16> {
    if path == b"/" {
        return Some(ROOT_INDEX);
    }
    if path == b"/dev/fb0" {
        return Some(FB_INDEX);
    }
    let table = files();
    for index in 0..COUNT.load(Ordering::Acquire) {
        if table[index].path() == path {
            return Some((index + 1) as u16);
        }
    }
    None
}

pub fn is_dir(index: u16) -> bool {
    index == ROOT_INDEX
}

pub fn is_file(index: u16) -> bool {
    index == FB_INDEX || (index > ROOT_INDEX && index as usize <= COUNT.load(Ordering::Acquire))
}

pub fn is_fb(index: u16) -> bool {
    index == FB_INDEX
}

pub fn data(index: u16) -> Option<&'static [u8]> {
    if !is_file(index) || index == FB_INDEX {
        return None;
    }
    Some(files()[index as usize - 1].data)
}

#[derive(Clone, Copy)]
pub struct DirEntry {
    pub name: &'static [u8],
    pub ino: u64,
    pub kind: u8,
}

pub const DT_DIR: u8 = 4;
pub const DT_REG: u8 = 8;

/// Return the `ordinal`-th entry of directory `index`.
pub fn child(index: u16, ordinal: usize) -> Option<DirEntry> {
    if !is_dir(index) {
        return None;
    }
    match ordinal {
        0 => Some(DirEntry {
            name: b".",
            ino: 1,
            kind: DT_DIR,
        }),
        1 => Some(DirEntry {
            name: b"..",
            ino: 1,
            kind: DT_DIR,
        }),
        _ => {
            let wanted = ordinal - 2;
            let table = files();
            if wanted >= COUNT.load(Ordering::Acquire) {
                return None;
            }
            let file = &table[wanted];
            let path = file.path();
            let name = &path[1..];
            Some(DirEntry {
                name,
                ino: wanted as u64 + 2,
                kind: DT_REG,
            })
        }
    }
}
