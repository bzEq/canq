//! RISC-V adapters for the shared device traits in `canq_common::arch`.

use canq_common::arch::{
    BlockDevice, BlockError, Console, InputDevice, InputEvent, InterruptController, Ipi, Timer,
    SECTOR_SIZE,
};

pub struct RiscvConsole;

impl Console for RiscvConsole {
    fn write_bytes(&self, bytes: &[u8]) {
        crate::console::write_bytes(bytes);
    }

    fn try_read_byte(&self) -> Option<u8> {
        crate::console::try_read_byte()
    }

    fn data_ready(&self) -> bool {
        crate::console::data_ready()
    }
}

pub struct RiscvTimer;

impl Timer for RiscvTimer {
    fn now_ns(&self) -> u64 {
        crate::trap::rdtime().saturating_mul(100)
    }

    fn frequency_hz(&self) -> u64 {
        10_000_000
    }

    fn set_deadline_ns(&self, deadline_ns: u64) -> bool {
        crate::sbi::set_timer(deadline_ns / 100);
        true
    }
}

pub struct RiscvIpi;

impl Ipi for RiscvIpi {
    fn send(&self, target: usize) -> bool {
        if target >= usize::BITS as usize {
            return false;
        }
        crate::sbi::send_ipi(1usize << target);
        true
    }

    fn eoi(&self) {}
}

pub struct RiscvIrq;

impl InterruptController for RiscvIrq {
    fn enable(&self, source: usize) -> bool {
        if source == 0 || source >= crate::irq::MAX_IRQ {
            return false;
        }
        crate::irq::enable(source);
        true
    }

    fn disable(&self, source: usize) -> bool {
        if source == 0 || source >= crate::irq::MAX_IRQ {
            return false;
        }
        crate::irq::disable(source);
        true
    }

    fn eoi(&self, source: usize) {
        crate::irq::eoi(source);
    }
}

pub struct RiscvBlock;

impl BlockDevice for RiscvBlock {
    fn capacity_sectors(&self) -> u64 {
        crate::virtio_blk::capacity_sectors()
    }

    fn read_sector(&self, sector: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        if buf.len() != SECTOR_SIZE {
            return Err(BlockError::InvalidBuffer);
        }
        if !crate::virtio_blk::present() {
            return Err(BlockError::NotReady);
        }
        crate::virtio_blk::read(sector, buf).map_err(|_| BlockError::Io)
    }

    fn write_sector(&self, sector: u64, buf: &[u8]) -> Result<(), BlockError> {
        if buf.len() != SECTOR_SIZE {
            return Err(BlockError::InvalidBuffer);
        }
        if !crate::virtio_blk::present() {
            return Err(BlockError::NotReady);
        }
        crate::virtio_blk::write(sector, buf).map_err(|_| BlockError::Io)
    }
}

pub struct RiscvInput {
    index: usize,
}

impl RiscvInput {
    pub const fn new(index: usize) -> Self {
        Self { index }
    }
}

impl InputDevice for RiscvInput {
    fn has_event(&self) -> bool {
        crate::virtio_input::has_event(self.index)
    }

    fn read_event(&self) -> Option<InputEvent> {
        let mut raw = [0u8; 8];
        crate::virtio_input::read_raw(self.index, &mut raw)?;
        Some(InputEvent {
            kind: u16::from_ne_bytes([raw[0], raw[1]]),
            code: u16::from_ne_bytes([raw[2], raw[3]]),
            value: i32::from_ne_bytes(raw[4..8].try_into().ok()?),
        })
    }
}

/// Force the trait-object coercions used by the shared boot plumbing.
pub fn bindings() {
    let _: &dyn Console = &CONSOLE;
    let _: &dyn Timer = &TIMER;
    let _: &dyn Ipi = &IPI;
    let _: &dyn InterruptController = &IRQ;
    let _: &dyn BlockDevice = &BLOCK;
    let _: &dyn InputDevice = &INPUTS[0];
}

pub static CONSOLE: RiscvConsole = RiscvConsole;
pub static TIMER: RiscvTimer = RiscvTimer;
pub static IPI: RiscvIpi = RiscvIpi;
pub static IRQ: RiscvIrq = RiscvIrq;
pub static BLOCK: RiscvBlock = RiscvBlock;
pub static INPUTS: [RiscvInput; 2] = [RiscvInput::new(0), RiscvInput::new(1)];
