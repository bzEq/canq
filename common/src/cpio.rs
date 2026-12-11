//! Read-only newc (`070701`) CPIO parsing shared by both kernels.
//!
//! The parser is a cursor over an in-memory archive.  It validates the
//! header, name and data bounds, aligns file data to four bytes, and stops
//! at the trailer or the first malformed entry.  Callers keep their own
//! directory index and VFS policy.

pub const HEADER_LEN: usize = 110;
const MAGIC: &[u8; 6] = b"070701";
const TRAILER: &[u8] = b"TRAILER!!!";

#[derive(Clone, Copy, Debug)]
pub struct Entry<'a> {
    pub name: &'a [u8],
    pub data: &'a [u8],
    /// Byte offset of `data` in the archive.
    pub data_offset: usize,
    /// Raw `c_mode` from the newc header (file type and permission bits).
    pub mode: u32,
    pub ino: u64,
}

impl Entry<'_> {
    pub fn is_file(&self) -> bool {
        self.mode & 0o170000 == 0o100000
    }

    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }

    pub fn perm(&self) -> u32 {
        self.mode & 0o7777
    }
}

#[derive(Clone, Copy)]
pub struct Archive<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Archive<'a> {
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    /// Byte offset of the next header.
    pub const fn offset(&self) -> usize {
        self.offset
    }

    pub fn next(&mut self) -> Option<Entry<'a>> {
        if self.offset.checked_add(HEADER_LEN)? > self.data.len() {
            return None;
        }
        let header = &self.data[self.offset..self.offset + HEADER_LEN];
        if &header[0..6] != MAGIC {
            return None;
        }
        let ino = hex8(&header[6..14])? as u64;
        let mode = (hex8(&header[14..22])? & 0xffff_ffff) as u32;
        let filesize = hex8(&header[54..62])?;
        let namesize = hex8(&header[94..102])?;
        if namesize == 0 {
            return None;
        }

        let name_start = self.offset.checked_add(HEADER_LEN)?;
        let name_end = name_start.checked_add(namesize)?;
        if name_end > self.data.len() {
            return None;
        }
        let raw_name = &self.data[name_start..name_end];
        let name = raw_name.strip_suffix(&[0]).unwrap_or(raw_name);
        let data_start = align4(name_end);
        let data_end = data_start.checked_add(filesize)?;
        if data_end > self.data.len() {
            return None;
        }
        self.offset = align4(data_end);

        if name == TRAILER {
            return None;
        }
        Some(Entry {
            name,
            data: &self.data[data_start..data_end],
            data_offset: data_start,
            mode,
            ino,
        })
    }

    /// Find the first entry with exactly this name.
    pub fn find(&mut self, name: &[u8]) -> Option<Entry<'a>> {
        while let Some(entry) = self.next() {
            if entry.name == name {
                return Some(entry);
            }
        }
        None
    }
}

fn hex8(bytes: &[u8]) -> Option<usize> {
    if bytes.len() != 8 {
        return None;
    }
    let mut value = 0usize;
    for &byte in bytes {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return None,
        };
        value = value.checked_mul(16)?.checked_add(digit as usize)?;
    }
    Some(value)
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(value: usize) -> [u8; 8] {
        let digits = b"0123456789abcdef";
        let mut out = [0u8; 8];
        let mut i = 0;
        while i < 8 {
            let shift = (7 - i) * 4;
            out[i] = digits[(value >> shift) & 0xf];
            i += 1;
        }
        out
    }

    fn push_entry(out: &mut Vec<u8>, name: &[u8], data: &[u8], mode: u32, ino: u32) {
        let mut header = [0u8; HEADER_LEN];
        header[..6].copy_from_slice(MAGIC);
        header[6..14].copy_from_slice(&hex(ino as usize));
        header[14..22].copy_from_slice(&hex(mode as usize));
        header[54..62].copy_from_slice(&hex(data.len()));
        header[94..102].copy_from_slice(&hex(name.len() + 1));
        out.extend_from_slice(&header);
        out.extend_from_slice(name);
        out.push(0);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }

    fn archive() -> Vec<u8> {
        let mut out = Vec::new();
        push_entry(&mut out, b"etc", &[], 0o040755, 1);
        push_entry(&mut out, b"etc/motd", b"hello\n", 0o100644, 2);
        push_entry(&mut out, b"bin/tool", b"ELF", 0o100755, 3);
        out.extend_from_slice(&[0u8; HEADER_LEN]);
        out
    }

    #[test]
    fn walks_entries_and_data() {
        let data = archive();
        let mut archive = Archive::new(&data);
        let dir = archive.next().unwrap();
        assert_eq!(dir.name, b"etc");
        assert!(dir.is_dir());
        assert_eq!(dir.perm(), 0o755);

        let file = archive.find(b"etc/motd").unwrap();
        assert_eq!(file.data, b"hello\n");
        assert!(file.is_file());
        assert_eq!(file.ino, 2);

        let tool = archive.find(b"bin/tool").unwrap();
        assert_eq!(tool.data, b"ELF");
        assert_eq!(tool.perm(), 0o755);
        assert!(archive.next().is_none());
    }

    #[test]
    fn malformed_header_stops() {
        let data = [0u8; HEADER_LEN];
        assert!(Archive::new(&data).next().is_none());

        let mut short = [0u8; HEADER_LEN - 1];
        short[..6].copy_from_slice(MAGIC);
        assert!(Archive::new(&short).next().is_none());
    }

    #[test]
    fn trailer_ends_iteration() {
        let mut out = Vec::new();
        push_entry(&mut out, b"file", b"x", 0o100644, 7);
        push_entry(&mut out, TRAILER, &[], 0, 0);
        push_entry(&mut out, b"after", b"y", 0o100644, 8);
        let mut archive = Archive::new(&out);
        assert_eq!(archive.find(b"file").unwrap().data, b"x");
        assert!(archive.next().is_none());
    }
}
