//! Architecture-independent device traits.
//!
//! The two kernels keep their own UART/serial, timer, interrupt-controller,
//! block and input drivers.  These traits describe the operations the generic
//! layer needs so drivers can be selected at boot without leaking MMIO or
//! interrupt-controller details into shared code.

pub const SECTOR_SIZE: usize = 512;

/// Console output plus an optional input stream.
pub trait Console: Sync {
    fn write_bytes(&self, bytes: &[u8]);
    fn try_read_byte(&self) -> Option<u8> {
        None
    }
    fn data_ready(&self) -> bool {
        false
    }
}

/// Monotonic clock and one-shot deadline programming.
///
/// `now_ns` and `set_deadline_ns` use nanoseconds; `frequency_hz` describes
/// the underlying counter for callers that need raw ticks.
pub trait Timer: Sync {
    fn now_ns(&self) -> u64;
    fn frequency_hz(&self) -> u64;
    /// Arm the next timer interrupt.  Returns false when the hardware only
    /// provides a fixed periodic tick.
    fn set_deadline_ns(&self, _deadline_ns: u64) -> bool {
        false
    }
}

/// Inter-processor interrupt delivery.  `target` is the architecture's CPU
/// identifier (hart id or LAPIC id).
pub trait Ipi: Sync {
    fn send(&self, target: usize) -> bool;
    fn eoi(&self);
}

/// External interrupt controller.  Sources are controller-specific numbers.
pub trait InterruptController: Sync {
    fn enable(&self, source: usize) -> bool;
    fn disable(&self, source: usize) -> bool;
    fn eoi(&self, source: usize);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    Unsupported,
    NotReady,
    OutOfRange,
    InvalidBuffer,
    Io,
}

/// 512-byte-sector block device.
pub trait BlockDevice: Sync {
    fn capacity_sectors(&self) -> u64;
    fn read_sector(&self, sector: u64, buf: &mut [u8]) -> Result<(), BlockError>;
    fn write_sector(&self, sector: u64, buf: &[u8]) -> Result<(), BlockError>;

    /// Read an arbitrary byte range.  Partial sectors are handled with
    /// read-modify-write inside the default implementation.
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if out.is_empty() {
            return Ok(());
        }
        check_range(self.capacity_sectors(), offset, out.len() as u64)?;
        let mut sector = [0u8; SECTOR_SIZE];
        let mut done = 0usize;
        let head = (offset % SECTOR_SIZE as u64) as usize;
        if head != 0 {
            let index = offset / SECTOR_SIZE as u64;
            self.read_sector(index, &mut sector)?;
            let n = core::cmp::min(SECTOR_SIZE - head, out.len());
            out[..n].copy_from_slice(&sector[head..head + n]);
            done = n;
        }
        while out.len() - done >= SECTOR_SIZE {
            let index = (offset + done as u64) / SECTOR_SIZE as u64;
            let end = done + SECTOR_SIZE;
            self.read_sector(index, &mut out[done..end])?;
            done = end;
        }
        if done < out.len() {
            let index = (offset + done as u64) / SECTOR_SIZE as u64;
            let start = ((offset + done as u64) % SECTOR_SIZE as u64) as usize;
            let n = out.len() - done;
            self.read_sector(index, &mut sector)?;
            out[done..].copy_from_slice(&sector[start..start + n]);
        }
        Ok(())
    }

    /// Write an arbitrary byte range with the same partial-sector handling.
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BlockError> {
        if data.is_empty() {
            return Ok(());
        }
        check_range(self.capacity_sectors(), offset, data.len() as u64)?;
        let mut sector = [0u8; SECTOR_SIZE];
        let mut done = 0usize;
        let head = (offset % SECTOR_SIZE as u64) as usize;
        if head != 0 {
            let index = offset / SECTOR_SIZE as u64;
            self.read_sector(index, &mut sector)?;
            let n = core::cmp::min(SECTOR_SIZE - head, data.len());
            sector[head..head + n].copy_from_slice(&data[..n]);
            self.write_sector(index, &sector)?;
            done = n;
        }
        while data.len() - done >= SECTOR_SIZE {
            let index = (offset + done as u64) / SECTOR_SIZE as u64;
            let end = done + SECTOR_SIZE;
            self.write_sector(index, &data[done..end])?;
            done = end;
        }
        if done < data.len() {
            let index = (offset + done as u64) / SECTOR_SIZE as u64;
            let start = ((offset + done as u64) % SECTOR_SIZE as u64) as usize;
            self.read_sector(index, &mut sector)?;
            let n = data.len() - done;
            sector[start..start + n].copy_from_slice(&data[done..]);
            self.write_sector(index, &sector)?;
        }
        Ok(())
    }
}

fn check_range(capacity_sectors: u64, offset: u64, len: u64) -> Result<(), BlockError> {
    let capacity = capacity_sectors
        .checked_mul(SECTOR_SIZE as u64)
        .ok_or(BlockError::OutOfRange)?;
    let end = offset.checked_add(len).ok_or(BlockError::OutOfRange)?;
    if end > capacity {
        Err(BlockError::OutOfRange)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

pub trait InputDevice: Sync {
    fn has_event(&self) -> bool;
    fn read_event(&self) -> Option<InputEvent>;
}

/// Snapshot used by the boot path to prove the selected drivers answer
/// through the shared interfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceSummary {
    pub timer_hz: u64,
    pub block_sectors: u64,
    pub inputs: usize,
}

pub fn summarize(
    timer: &dyn Timer,
    block: Option<&dyn BlockDevice>,
    inputs: &[&dyn InputDevice],
) -> DeviceSummary {
    DeviceSummary {
        timer_hz: timer.frequency_hz(),
        block_sectors: block.map_or(0, |device| device.capacity_sectors()),
        inputs: inputs.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct MockConsole(Mutex<[u8; 32]>);
    impl Console for MockConsole {
        fn write_bytes(&self, bytes: &[u8]) {
            let mut out = self.0.lock().unwrap();
            let n = core::cmp::min(bytes.len(), out.len());
            out[..n].copy_from_slice(&bytes[..n]);
        }
    }

    struct MockTimer(AtomicU64);
    impl Timer for MockTimer {
        fn now_ns(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
        fn frequency_hz(&self) -> u64 {
            1_000_000_000
        }
        fn set_deadline_ns(&self, deadline_ns: u64) -> bool {
            self.0.store(deadline_ns, Ordering::Relaxed);
            true
        }
    }

    struct MockBlock {
        data: Mutex<[u8; SECTOR_SIZE * 4]>,
    }
    impl BlockDevice for MockBlock {
        fn capacity_sectors(&self) -> u64 {
            4
        }
        fn read_sector(&self, sector: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            if sector >= 4 || buf.len() != SECTOR_SIZE {
                return Err(BlockError::OutOfRange);
            }
            let data = self.data.lock().unwrap();
            let start = sector as usize * SECTOR_SIZE;
            buf.copy_from_slice(&data[start..start + SECTOR_SIZE]);
            Ok(())
        }
        fn write_sector(&self, sector: u64, buf: &[u8]) -> Result<(), BlockError> {
            if sector >= 4 || buf.len() != SECTOR_SIZE {
                return Err(BlockError::OutOfRange);
            }
            let mut data = self.data.lock().unwrap();
            let start = sector as usize * SECTOR_SIZE;
            data[start..start + SECTOR_SIZE].copy_from_slice(buf);
            Ok(())
        }
    }

    struct MockInput(AtomicU64);
    impl InputDevice for MockInput {
        fn has_event(&self) -> bool {
            self.0.load(Ordering::Relaxed) != 0
        }
        fn read_event(&self) -> Option<InputEvent> {
            let value = self.0.swap(0, Ordering::Relaxed);
            (value != 0).then_some(InputEvent {
                kind: 1,
                code: 30,
                value: value as i32,
            })
        }
    }

    #[test]
    fn console_trait_dispatches() {
        let console = MockConsole(Mutex::new([0u8; 32]));
        console.write_bytes(b"canq");
        assert_eq!(&console.0.lock().unwrap()[..4], b"canq");
        assert_eq!(console.try_read_byte(), None);
    }

    #[test]
    fn timer_and_summary() {
        let timer = MockTimer(AtomicU64::new(10));
        assert_eq!(timer.now_ns(), 10);
        assert!(timer.set_deadline_ns(99));
        assert_eq!(timer.now_ns(), 99);
        let block = MockBlock {
            data: Mutex::new([0u8; SECTOR_SIZE * 4]),
        };
        let input = MockInput(AtomicU64::new(0));
        let inputs: [&dyn InputDevice; 1] = [&input];
        let summary = summarize(&timer, Some(&block), &inputs);
        assert_eq!(
            summary,
            DeviceSummary {
                timer_hz: 1_000_000_000,
                block_sectors: 4,
                inputs: 1,
            }
        );
    }

    #[test]
    fn block_unaligned_read_write_crosses_sectors() {
        let block = MockBlock {
            data: Mutex::new([0u8; SECTOR_SIZE * 4]),
        };
        block.write(500u64, b"hello world").unwrap();
        let mut out = [0u8; 11];
        block.read(500u64, &mut out).unwrap();
        assert_eq!(&out, b"hello world");
        // The neighbouring bytes in the same sectors must survive.
        let mut before = [0u8; 4];
        block.read(496u64, &mut before).unwrap();
        assert_eq!(before, [0, 0, 0, 0]);
        let mut second = [0u8; SECTOR_SIZE + 8];
        block.write((SECTOR_SIZE - 4) as u64, &second).unwrap();
        second.fill(0xaa);
        block.write((SECTOR_SIZE - 4) as u64, &second).unwrap();
        let mut round_trip = [0u8; SECTOR_SIZE + 8];
        block.read((SECTOR_SIZE - 4) as u64, &mut round_trip).unwrap();
        assert_eq!(round_trip, second);
    }

    #[test]
    fn block_range_and_buffer_errors() {
        let block = MockBlock {
            data: Mutex::new([0u8; SECTOR_SIZE * 4]),
        };
        let mut too_far = [0u8; 8];
        assert_eq!(block.read(4 * SECTOR_SIZE as u64 - 4u64, &mut too_far), Err(BlockError::OutOfRange));
        let mut huge = [0u8; SECTOR_SIZE + 1];
        assert_eq!(block.read_sector(0, &mut huge), Err(BlockError::OutOfRange));
        assert_eq!(block.read(u64::MAX, &mut too_far), Err(BlockError::OutOfRange));
    }

    #[test]
    fn input_event_round_trip() {
        let input = MockInput(AtomicU64::new(7));
        assert!(input.has_event());
        assert_eq!(
            input.read_event(),
            Some(InputEvent {
                kind: 1,
                code: 30,
                value: 7,
            })
        );
        assert!(!input.has_event());
        assert_eq!(input.read_event(), None);
    }
}
