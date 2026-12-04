//! Read-only newc cpio initramfs.
//!
//! `build.rs` creates a tiny archive containing `/bin/canq-user` and
//! `/hello.txt`.  The lookup is intentionally small; a later stage can point
//! the same parser at a QEMU `-initrd` blob loaded from the DTB.

/// The freestanding test/init program embedded by `build.rs`.
pub static USER_ELF: &[u8] = include_bytes!(env!("USER_ELF"));
/// The build-time newc archive.
pub static INITRAMFS: &[u8] = include_bytes!(env!("INITRAMFS"));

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

/// Resolve a path to a file in the read-only initramfs.
pub fn lookup(path: &[u8]) -> Option<&'static [u8]> {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    let mut off = 0;
    while off + 110 <= INITRAMFS.len() {
        if &INITRAMFS[off..off + 6] != b"070701" {
            return None;
        }
        let filesize = hex8(INITRAMFS, off + 54)?;
        let namesize = hex8(INITRAMFS, off + 94)?;
        let name_start = off + 110;
        let name_end = name_start.checked_add(namesize)?;
        if name_end > INITRAMFS.len() || namesize == 0 {
            return None;
        }
        let name = &INITRAMFS[name_start..name_end - 1];
        let data_start = align4(name_end);
        let data_end = data_start.checked_add(filesize)?;
        if data_end > INITRAMFS.len() {
            return None;
        }
        if name == path {
            return Some(&INITRAMFS[data_start..data_end]);
        }
        off = align4(data_end);
    }
    None
}
