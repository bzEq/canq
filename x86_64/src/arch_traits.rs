//! x86_64 adapters for the shared device traits in `canq_common::arch`.

use canq_common::arch::{
    BlockDevice, BlockError, Console, InputDevice, InputEvent, InterruptController, Ipi, Timer,
    SECTOR_SIZE,
};

pub struct SerialConsole;

impl Console for SerialConsole {
    fn write_bytes(&self, bytes: &[u8]) {
        crate::console::write_bytes(bytes);
    }
}

pub struct PitTimer;

impl Timer for PitTimer {
    fn now_ns(&self) -> u64 {
        crate::apic::pit_ticks().saturating_mul(10_000_000)
    }

    fn frequency_hz(&self) -> u64 {
        100
    }
}

pub struct ApicIpi;

impl Ipi for ApicIpi {
    fn send(&self, target: usize) -> bool {
        if target > u8::MAX as usize {
            return false;
        }
        unsafe {
            crate::apic::send_ipi_to(target as u8, crate::apic::RESCHEDULE_VECTOR);
        }
        true
    }

    fn eoi(&self) {
        unsafe {
            crate::apic::eoi();
        }
    }
}

/// IOAPIC adapter for redirection entries that were routed at boot.
pub struct IoApic {
    base: u64,
}

impl IoApic {
    pub const fn new(base: u64) -> Self {
        Self { base }
    }
}

impl InterruptController for IoApic {
    fn enable(&self, source: usize) -> bool {
        if source > 23 {
            return false;
        }
        unsafe {
            crate::ioapic::set_masked(self.base, source as u8, false);
        }
        true
    }

    fn disable(&self, source: usize) -> bool {
        if source > 23 {
            return false;
        }
        unsafe {
            crate::ioapic::set_masked(self.base, source as u8, true);
        }
        true
    }

    fn eoi(&self, _source: usize) {
        unsafe {
            crate::apic::eoi();
        }
    }
}

pub struct Ps2Input {
    index: usize,
}

impl Ps2Input {
    pub const fn new(index: usize) -> Self {
        Self { index }
    }
}

impl InputDevice for Ps2Input {
    fn has_event(&self) -> bool {
        crate::ps2::has_event(self.index)
    }

    fn read_event(&self) -> Option<InputEvent> {
        let (kind, code, value) = crate::ps2::read_event(self.index)?;
        Some(InputEvent { kind, code, value })
    }
}

pub struct VirtioBlock;

impl BlockDevice for VirtioBlock {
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
        crate::virtio_blk::read_sector(sector, buf).map_err(|_| BlockError::Io)
    }

    fn write_sector(&self, sector: u64, buf: &[u8]) -> Result<(), BlockError> {
        if buf.len() != SECTOR_SIZE {
            return Err(BlockError::InvalidBuffer);
        }
        if !crate::virtio_blk::present() {
            return Err(BlockError::NotReady);
        }
        crate::virtio_blk::write_sector(sector, buf).map_err(|_| BlockError::Io)
    }
}

/// Force the trait-object coercions used by the shared boot plumbing.
pub fn bindings(irq: &dyn InterruptController, block: Option<&dyn BlockDevice>) {
    let _: &dyn Console = &CONSOLE;
    let _: &dyn Timer = &TIMER;
    let _: &dyn Ipi = &IPI;
    let _: &dyn InputDevice = &INPUTS[0];
    let _ = (irq, block);
}

pub static CONSOLE: SerialConsole = SerialConsole;
pub static TIMER: PitTimer = PitTimer;
pub static IPI: ApicIpi = ApicIpi;
pub static BLOCK: VirtioBlock = VirtioBlock;
pub static INPUTS: [Ps2Input; 2] = [Ps2Input::new(0), Ps2Input::new(1)];
