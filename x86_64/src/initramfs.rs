//! Minimal newc CPIO reader for the Limine initramfs module.

const HEADER_LEN: usize = 110;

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

/// Find a regular file by archive path (without a leading slash).
pub fn lookup<'a>(archive: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut offset = 0usize;
    while offset + HEADER_LEN <= archive.len() {
        let header = &archive[offset..offset + HEADER_LEN];
        if &header[0..6] != b"070701" {
            return None;
        }
        let mode = hex8(&header[14..22])?;
        let filesize = hex8(&header[54..62])?;
        let namesize = hex8(&header[94..102])?;
        if namesize == 0 {
            return None;
        }

        let name_start = offset + HEADER_LEN;
        let name_end = name_start.checked_add(namesize)?;
        let raw_name = archive.get(name_start..name_end)?;
        let path = &raw_name[..raw_name.len() - 1]; // drop the trailing NUL
        let data_start = align4(name_end);
        let data_end = data_start.checked_add(filesize)?;
        if data_end > archive.len() {
            return None;
        }

        if path == b"TRAILER!!!" {
            return None;
        }
        if path == name && mode & 0o170000 == 0o100000 {
            return archive.get(data_start..data_end);
        }
        offset = align4(data_end);
    }
    None
}

/// Visit every regular file in the archive with its path and data.
pub fn for_each<F: FnMut(&'static [u8], &'static [u8])>(archive: &'static [u8], mut f: F) {
    let mut offset = 0usize;
    while offset + HEADER_LEN <= archive.len() {
        let header = &archive[offset..offset + HEADER_LEN];
        if &header[0..6] != b"070701" {
            return;
        }
        let mode = match hex8(&header[14..22]) {
            Some(mode) => mode,
            None => return,
        };
        let filesize = match hex8(&header[54..62]) {
            Some(size) => size,
            None => return,
        };
        let namesize = match hex8(&header[94..102]) {
            Some(size) if size != 0 => size,
            _ => return,
        };
        let name_start = offset + HEADER_LEN;
        let name_end = match name_start.checked_add(namesize) {
            Some(end) => end,
            None => return,
        };
        let raw_name = match archive.get(name_start..name_end) {
            Some(name) => name,
            None => return,
        };
        let path = &raw_name[..raw_name.len() - 1];
        if path == b"TRAILER!!!" {
            return;
        }
        let data_start = align4(name_end);
        let data_end = match data_start.checked_add(filesize) {
            Some(end) if end <= archive.len() => end,
            _ => return,
        };
        if mode & 0o170000 == 0o100000 {
            f(path, &archive[data_start..data_end]);
        }
        offset = align4(data_end);
    }
}
