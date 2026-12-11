//! Newc CPIO reader for the Limine initramfs module.
//!
//! The archive parser lives in `canq_common::cpio` so the RISC-V VFS and the
//! x86 desktop initramfs share the same header validation and alignment.

use canq_common::cpio::Archive;

/// Find a regular file by archive path (without a leading slash).
pub fn lookup<'a>(archive: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut archive = Archive::new(archive);
    while let Some(entry) = archive.next() {
        if entry.name == name && entry.is_file() {
            return Some(entry.data);
        }
    }
    None
}

/// Visit every regular file in the archive with its path and data.
pub fn for_each<F: FnMut(&'static [u8], &'static [u8])>(archive: &'static [u8], mut f: F) {
    let mut cursor = Archive::new(archive);
    while let Some(entry) = cursor.next() {
        if entry.is_file() {
            f(entry.name, entry.data);
        }
    }
}
