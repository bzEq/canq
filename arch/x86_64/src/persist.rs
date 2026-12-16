//! Tiny persistent store for `/persist`, backed by the virtio-blk disk.
//!
//! Sector 0 of the disk holds the boot counter; this store owns sector 1
//! onwards.  The first sector is a header (magic, payload length) and the
//! payload is a stream of `kind | path_len | data_len | path | data`
//! records.  `load` replays the stream into the VFS overlay, and overlay
//! mutations under `/persist` call `save`.
//!
//! The store is intentionally small: the demo disk is 8 MiB and the payload
//! region is capped at one megabyte, so `/persist` holds small configuration
//! files or counters rather than general data.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::SyncUnsafeCell;

/// First sector owned by the store; sector 0 is the boot counter.
const STORE_SECTOR: u64 = 1;
const STORE_SECTORS: usize = 2048;
const SECTOR: usize = 512;
const STORE_BYTES: usize = STORE_SECTORS * SECTOR;
const PAYLOAD_OFFSET: usize = SECTOR;
const PAYLOAD_CAP: usize = STORE_BYTES - PAYLOAD_OFFSET;
const MAGIC: &[u8; 8] = b"CANQFS01";
const RECORD_HEADER: usize = 8;
const MAX_PATH: usize = 255;

const RECORD_DIR: u8 = 0;
const RECORD_FILE: u8 = 1;

static BUFFER: SyncUnsafeCell<[u8; STORE_BYTES]> = SyncUnsafeCell::new([0; STORE_BYTES]);
static BUSY: AtomicBool = AtomicBool::new(false);

fn buffer() -> &'static mut [u8; STORE_BYTES] {
    unsafe { &mut *BUFFER.get() }
}

fn read_region(bytes: usize) -> bool {
    let buffer = buffer();
    let sectors = (bytes + SECTOR - 1) / SECTOR;
    for sector in 0..sectors {
        let offset = sector * SECTOR;
        if crate::virtio_blk::read_sector(
            STORE_SECTOR + sector as u64,
            &mut buffer[offset..offset + SECTOR],
        )
        .is_err()
        {
            return false;
        }
    }
    true
}

fn write_region(bytes: usize) -> bool {
    let buffer = buffer();
    let sectors = (bytes + SECTOR - 1) / SECTOR;
    // Write the payload before the header so a torn save never advertises a
    // payload that was not written yet.
    for sector in (1..sectors).rev() {
        let offset = sector * SECTOR;
        if crate::virtio_blk::write_sector(
            STORE_SECTOR + sector as u64,
            &buffer[offset..offset + SECTOR],
        )
        .is_err()
        {
            return false;
        }
    }
    crate::virtio_blk::write_sector(STORE_SECTOR, &buffer[..SECTOR]).is_ok()
}

/// Replay the on-disk store into the VFS overlay.
pub fn load() {
    if !crate::virtio_blk::present() {
        return;
    }
    // No save may run while replaying: the records themselves are the state.
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let loaded = load_locked();
    BUSY.store(false, Ordering::Release);
    match loaded {
        Some(entries) => crate::println!("canq-x86: persist loaded {entries} entries"),
        None => crate::println!("canq-x86: persist store empty"),
    }
}

fn load_locked() -> Option<usize> {
    // The mount point exists even when the disk carries no store yet.
    let _ = crate::vfs::create_dir(b"/persist");

    let buffer = buffer();
    crate::virtio_blk::read_sector(STORE_SECTOR, &mut buffer[..SECTOR]).ok()?;
    if &buffer[..8] != MAGIC {
        return None;
    }
    let payload = u32::from_le_bytes(buffer[8..12].try_into().ok()?) as usize;
    if payload > PAYLOAD_CAP {
        crate::println!("canq-x86: persist header truncated");
        return None;
    }
    if !read_region(PAYLOAD_OFFSET + payload) {
        crate::println!("canq-x86: persist read failed");
        return None;
    }

    let mut cursor = PAYLOAD_OFFSET;
    let end = PAYLOAD_OFFSET + payload;
    let mut entries = 0usize;
    while cursor + RECORD_HEADER <= end {
        let kind = buffer[cursor];
        let path_len =
            u16::from_le_bytes(buffer[cursor + 2..cursor + 4].try_into().ok()?) as usize;
        let data_len =
            u32::from_le_bytes(buffer[cursor + 4..cursor + 8].try_into().ok()?) as usize;
        cursor += RECORD_HEADER;
        if path_len == 0 || path_len > MAX_PATH || cursor + path_len + data_len > end {
            break;
        }
        let path = &buffer[cursor..cursor + path_len];
        cursor += path_len;
        let data = &buffer[cursor..cursor + data_len];
        cursor += data_len;
        if !path.starts_with(b"/persist/") {
            continue;
        }
        match kind {
            RECORD_DIR => {
                if crate::vfs::create_dir(path).is_some() {
                    entries += 1;
                }
            }
            RECORD_FILE => {
                if let Some(index) = crate::vfs::create(path) {
                    if crate::vfs::write(index, 0, data) == data.len() {
                        entries += 1;
                    }
                }
            }
            _ => break,
        }
    }
    if entries == 0 {
        None
    } else {
        Some(entries)
    }
}

/// Serialize the live `/persist` overlay and write it to the disk.
pub fn save() -> bool {
    if !crate::virtio_blk::present() {
        return false;
    }
    if BUSY.swap(true, Ordering::AcqRel) {
        return false;
    }
    let saved = save_locked();
    BUSY.store(false, Ordering::Release);
    saved
}

fn save_locked() -> bool {
    let buffer = buffer();
    buffer[..8].copy_from_slice(MAGIC);
    let mut cursor = PAYLOAD_OFFSET;
    let mut overflow = false;

    for slot in 0..crate::vfs::MAX_WRITABLE {
        let Some((path, dir, index)) = crate::vfs::overlay_entry(slot) else {
            continue;
        };
        if !path.starts_with(b"/persist/") {
            continue;
        }
        let data = if dir {
            &[][..]
        } else {
            crate::vfs::data(index).unwrap_or(&[])
        };
        let need = RECORD_HEADER + path.len() + data.len();
        if cursor + need > STORE_BYTES {
            overflow = true;
            break;
        }
        buffer[cursor] = if dir { RECORD_DIR } else { RECORD_FILE };
        buffer[cursor + 1] = 0;
        buffer[cursor + 2..cursor + 4].copy_from_slice(&(path.len() as u16).to_le_bytes());
        buffer[cursor + 4..cursor + 8].copy_from_slice(&(data.len() as u32).to_le_bytes());
        buffer[cursor + 8..cursor + 8 + path.len()].copy_from_slice(path);
        let data_offset = cursor + 8 + path.len();
        buffer[data_offset..data_offset + data.len()].copy_from_slice(data);
        cursor += need;
    }

    if overflow {
        crate::println!("canq-x86: persist store full");
        return false;
    }

    let payload = cursor - PAYLOAD_OFFSET;
    buffer[8..12].copy_from_slice(&(payload as u32).to_le_bytes());
    // Zero the unused tail of the final sector so a shorter save does not
    // leave stale record bytes behind.
    let used = PAYLOAD_OFFSET + payload;
    let tail = core::cmp::min(((used + SECTOR - 1) / SECTOR) * SECTOR, STORE_BYTES);
    buffer[used..tail].fill(0);
    if !write_region(used) {
        crate::println!("canq-x86: persist write failed");
        return false;
    }
    true
}

/// Whether `path` belongs to the persistent store.
pub fn owns(path: &[u8]) -> bool {
    path == b"/persist" || path.starts_with(b"/persist/")
}
