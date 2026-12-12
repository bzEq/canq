//! Minimal IOAPIC access.  The bring-up path masks all redirection entries
//! until external interrupt drivers exist.

const IOREGSEL: u32 = 0x00;
const IOWIN: u32 = 0x10;

const IOAPIC_ID: u32 = 0x00;
const IOAPIC_VER: u32 = 0x01;
const IOAPIC_REDTBL: u32 = 0x10;

unsafe fn read(base: u64, reg: u32) -> u32 {
    core::ptr::write_volatile((base + IOREGSEL as u64) as *mut u32, reg);
    core::ptr::read_volatile((base + IOWIN as u64) as *const u32)
}

unsafe fn write(base: u64, reg: u32, value: u32) {
    core::ptr::write_volatile((base + IOREGSEL as u64) as *mut u32, reg);
    core::ptr::write_volatile((base + IOWIN as u64) as *mut u32, value);
}

/// Mask every redirection entry and print the controller identity.
///
/// # Safety
/// `base` must be a mapped UC window for the IOAPIC MMIO page.
pub unsafe fn init(base: u64) {
    let version = read(base, IOAPIC_VER);
    if version == u32::MAX {
        crate::println!("canq-x86: IOAPIC not present at {base:#x}");
        return;
    }

    let id = (read(base, IOAPIC_ID) >> 24) & 0xf;
    let ver = version & 0xff;
    let max_redir = (version >> 16) & 0xff;

    for entry in 0..=max_redir {
        write(base, IOAPIC_REDTBL + 2 * entry, 1 << 16); // masked
        write(base, IOAPIC_REDTBL + 2 * entry + 1, 0);
    }

    crate::println!("canq-x86: IOAPIC id={id} version={ver} entries={max_redir} (all masked)");
}

/// Mask or unmask an already-routed redirection entry.
///
/// # Safety
/// `base` must be the mapped IOAPIC window and `irq` must exist.
pub unsafe fn set_masked(base: u64, irq: u8, masked: bool) {
    let reg = IOAPIC_REDTBL + 2 * irq as u32;
    let mut low = read(base, reg);
    if masked {
        low |= 1 << 16;
    } else {
        low &= !(1 << 16);
    }
    write(base, reg, low);
}

/// Route a PCI INTx line to a fixed vector: level-triggered and active-low.
///
/// # Safety
/// `base` must be the mapped IOAPIC window and `irq` must exist.
pub unsafe fn route_irq_level(base: u64, irq: u8, vector: u8, dest_lapic: u32) {
    let reg = IOAPIC_REDTBL + 2 * irq as u32;
    let high = (dest_lapic & 0xff) << 24;
    // Fixed delivery, physical destination, active-low, level-triggered.
    let low = vector as u32 | (1 << 13) | (1 << 15);
    write(base, reg + 1, high);
    write(base, reg, (1 << 16) | low);
    write(base, reg, low);
}

/// Route an ISA-style edge-triggered IRQ to a fixed vector on one CPU.
///
/// # Safety
/// `base` must be the mapped IOAPIC window and `irq` must exist.
pub unsafe fn route_irq(base: u64, irq: u8, vector: u8, dest_lapic: u32) {
    let reg = IOAPIC_REDTBL + 2 * irq as u32;
    let high = (dest_lapic & 0xff) << 24;
    let low = vector as u32; // fixed delivery, physical dest, edge, active high
    write(base, reg + 1, high);
    write(base, reg, (1 << 16) | low); // mask while updating
    write(base, reg, low); // unmask
}
