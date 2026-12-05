//! Raspberry Pi Pico 2 W (RP2350) board bring-up: clock tree, UART0 and
//! the milestone-1 LED blink.
//!
//! Register layouts follow the RP2350 datasheet (same values as the
//! pico-sdk `hardware/regs` headers). Everything runs off the 12 MHz
//! crystal: XOSC feeds CLK_REF directly, CLK_SYS follows CLK_REF and
//! CLK_PERI takes CLK_SYS through its auxiliary mux. No PLL is needed at
//! this stage; the CPU and the UART simply run at 12 MHz.
//!
//! Observation: the Pico 2 W's onboard LED is *not* wired to an RP2350
//! pin - it hangs off the CYW43439 wireless chip (WL_GPIO0), and GP25 is
//! that chip's chip-select. The blink therefore targets GP22 (physical
//! pin 29): external LED + series resistor from GP22 to GND. UART0 on
//! GP0 (TX) / GP1 (RX) emits the same heartbeat as text at 115200 8N1.

use core::arch::asm;

const CLOCKS_BASE: usize = 0x4001_0000;
const RESETS_BASE: usize = 0x4002_0000;
const IO_BANK0_BASE: usize = 0x4002_8000;
const PADS_BANK0_BASE: usize = 0x4003_8000;
const XOSC_BASE: usize = 0x4004_8000;
const SIO_BASE: usize = 0xd000_0000;

// XOSC @ 0x4004_8000.
const XOSC_CTRL: usize = 0x00;
const XOSC_STATUS: usize = 0x04;
const XOSC_STARTUP: usize = 0x0c;
const XOSC_FREQ_RANGE_1_15MHZ: u32 = 0xaa0;
const XOSC_ENABLE_MAGIC: u32 = 0xfab;
const XOSC_STATUS_STABLE: u32 = 1 << 31;

// CLOCKS @ 0x4001_0000: per-slice ctrl/div/selected registers.
const CLK_REF_CTRL: usize = 0x30;
const CLK_REF_SELECTED: usize = 0x38;
const CLK_SYS_CTRL: usize = 0x3c;
const CLK_SYS_SELECTED: usize = 0x44;
const CLK_PERI_CTRL: usize = 0x48;
const CTRL_SRC_MASK: u32 = 0x3; // bits [1:0]
const CTRL_AUXSRC_MASK: u32 = 0xe0; // bits [7:5]
const CTRL_AUXSRC_LSB: u32 = 5;
const CTRL_ENABLE_BIT: u32 = 1 << 11;
const REF_SRC_XOSC: u32 = 2; // glitchless mux: XOSC
const SYS_SRC_CLK_REF: u32 = 0; // glitchless mux: CLK_REF
const PERI_AUXSRC_CLK_SYS: u32 = 0; // aux mux: CLK_SYS

// RESETS @ 0x4002_0000.
const RESETS_RESET: usize = 0x00;
const RESETS_RESET_DONE: usize = 0x08;
const RESET_UART0: u32 = 1 << 26; // RP2350 reset map: UART0 = block 26

// IO_BANK0 @ 0x4002_8000: per-pin status @ 8n, ctrl @ 8n + 4.
const IO_BANK0_CTRL_STRIDE: usize = 8;
const IO_BANK0_CTRL_OFFSET: usize = 4;
const IO_BANK0_FUNCSEL_MASK: u32 = 0x1f;
const FUNC_UART: u32 = 2;
const FUNC_SIO: u32 = 5;

// PADS_BANK0 @ 0x4003_8000: per-pin control @ 4 + 4n.
const PADS_IO_BASE: usize = 0x04;
const PADS_IE_BIT: u32 = 1 << 6; // input enable
const PADS_OD_BIT: u32 = 1 << 7; // output disable (0 = driver on)
const PADS_ISO_BIT: u32 = 1 << 8; // pad isolation (clear to connect)

// SIO @ 0xd000_0000: fast GPIO window.
const SIO_GPIO_OUT: usize = 0x10;
const SIO_GPIO_OUT_XOR: usize = 0x28;
const SIO_GPIO_OE_SET: usize = 0x38;

// SIO @ 0xd000_0000: RISC-V platform timer window. mtime is shared
// between the two cores; the mtimecmp/mtimecmph compare is core-local.
const SIO_MTIME_CTRL: usize = 0x1a4;
const SIO_MTIME: usize = 0x1b0; // low half; high half at +4
const SIO_MTIMECMP: usize = 0x1b8; // low half; high half at +4
const MTIME_CTRL_EN: u32 = 1 << 0; // reset 1: the counter already runs
const MTIME_CTRL_FULLSPEED: u32 = 1 << 1; // tick mtime at clk_sys

/// GPIO driving the external blink LED (see module comment).
pub const LED_PIN: u32 = 22;

fn read32(addr: usize) -> u32 {
    unsafe { (addr as *const u32).read_volatile() }
}

fn write32(addr: usize, val: u32) {
    unsafe { (addr as *mut u32).write_volatile(val) }
}

/// 12 MHz crystal -> CLK_REF -> CLK_SYS -> CLK_PERI. No PLL involved.
fn clocks_init() {
    // XOSC: frequency range 1-15 MHz, then the pico-sdk startup delay for
    // 12 MHz, ((12000 + 128) / 256) * 6 = 282, then the enable magic and
    // a wait for stability.
    write32(XOSC_BASE + XOSC_CTRL, XOSC_FREQ_RANGE_1_15MHZ);
    write32(XOSC_BASE + XOSC_STARTUP, 282);
    write32(
        XOSC_BASE + XOSC_CTRL,
        XOSC_FREQ_RANGE_1_15MHZ | (XOSC_ENABLE_MAGIC << 12),
    );
    while read32(XOSC_BASE + XOSC_STATUS) & XOSC_STATUS_STABLE == 0 {
        core::hint::spin_loop();
    }

    // CLK_REF = XOSC through the glitchless mux (source value 2).
    let ctrl = read32(CLOCKS_BASE + CLK_REF_CTRL);
    write32(
        CLOCKS_BASE + CLK_REF_CTRL,
        (ctrl & !(CTRL_SRC_MASK | CTRL_AUXSRC_MASK)) | REF_SRC_XOSC,
    );
    while read32(CLOCKS_BASE + CLK_REF_SELECTED) & (1 << REF_SRC_XOSC) == 0 {
        core::hint::spin_loop();
    }

    // CLK_SYS = CLK_REF through the glitchless mux (source value 0).
    let ctrl = read32(CLOCKS_BASE + CLK_SYS_CTRL);
    write32(
        CLOCKS_BASE + CLK_SYS_CTRL,
        (ctrl & !(CTRL_SRC_MASK | CTRL_AUXSRC_MASK)) | SYS_SRC_CLK_REF,
    );
    while read32(CLOCKS_BASE + CLK_SYS_SELECTED) & (1 << SYS_SRC_CLK_REF) == 0 {
        core::hint::spin_loop();
    }

    // CLK_PERI has no glitchless mux: stop the slice, retarget the
    // auxiliary mux to CLK_SYS, restart. There is no completion poll for
    // the aux mux (pico-sdk clock_configure does the same).
    let ctrl = read32(CLOCKS_BASE + CLK_PERI_CTRL);
    write32(CLOCKS_BASE + CLK_PERI_CTRL, ctrl & !CTRL_ENABLE_BIT);
    write32(
        CLOCKS_BASE + CLK_PERI_CTRL,
        (ctrl & !(CTRL_ENABLE_BIT | CTRL_AUXSRC_MASK))
            | (PERI_AUXSRC_CLK_SYS << CTRL_AUXSRC_LSB)
            | CTRL_ENABLE_BIT,
    );
}

/// Release UART0 from reset. pico-sdk's uart_init does the same
/// assert/deassert dance; bit 26 per the RP2350 reset map.
fn uart0_reset_release() {
    let r = read32(RESETS_BASE + RESETS_RESET);
    write32(RESETS_BASE + RESETS_RESET, r | RESET_UART0);
    write32(RESETS_BASE + RESETS_RESET, r & !RESET_UART0);
    while read32(RESETS_BASE + RESETS_RESET_DONE) & RESET_UART0 == 0 {
        core::hint::spin_loop();
    }
}

/// Mirror of pico-sdk gpio_set_function: pads get input enable on, output
/// driver not disabled and isolation off (the isolation bit is
/// RP2350-only), then IO_BANK0 routes the pad to the peripheral.
fn pin_setup(pin: u32, func: u32) {
    let pads = PADS_BANK0_BASE + PADS_IO_BASE + 4 * pin as usize;
    let v = read32(pads);
    write32(pads, (v & !(PADS_IE_BIT | PADS_OD_BIT | PADS_ISO_BIT)) | PADS_IE_BIT);

    let ctrl = IO_BANK0_BASE + IO_BANK0_CTRL_STRIDE * pin as usize + IO_BANK0_CTRL_OFFSET;
    let v = read32(ctrl);
    write32(ctrl, (v & !IO_BANK0_FUNCSEL_MASK) | func);
}

fn pins_init() {
    pin_setup(0, FUNC_UART); // GP0: UART0 TX
    pin_setup(1, FUNC_UART); // GP1: UART0 RX
    pin_setup(LED_PIN, FUNC_SIO);

    // LED: drive low first, then enable the output driver via SIO.
    write32(
        SIO_BASE + SIO_GPIO_OUT,
        read32(SIO_BASE + SIO_GPIO_OUT) & !(1 << LED_PIN),
    );
    write32(SIO_BASE + SIO_GPIO_OE_SET, 1 << LED_PIN);
}

/// Platform timer + interrupt source for the kernel tick.
///
/// The RP2350 Hazard3 has the xh3irq extension: peripheral (and platform
/// timer) interrupts arrive as machine external interrupts (mcause 11)
/// through windowed CSRs - the operand carries a 16-bit window index in
/// bits [4:0] and a data mask in bits [31:16]. The RISC-V platform timer
/// compare is external source 29 (window 1, bit 13). These interrupts are
/// level-sensitive and not latched: re-arming mtimecmp is the only way to
/// clear one (pico-sdk's riscv_platform_timer and Zephyr's
/// riscv_machine_timer driver work the same way).
pub fn timer_init() {
    // mtime at clk_sys (12 MHz here). EN is already set by reset; make it
    // explicit and select the full-speed (core clock) tick source.
    let ctrl = read32(SIO_BASE + SIO_MTIME_CTRL);
    write32(
        SIO_BASE + SIO_MTIME_CTRL,
        ctrl | MTIME_CTRL_EN | MTIME_CTRL_FULLSPEED,
    );

    // The RP2350 platform-timer compare drives the standard RISC-V machine
    // timer interrupt: mip.MTIP asserts while mtime >= mtimecmp and the core
    // takes a machine timer interrupt (mcause 7) once mie.MTIE and
    // mstatus.MIE are set. MTIP is level-sensitive, so re-arming mtimecmp in
    // the tick handler is what clears it. The compare is *not* delivered
    // through the Hazard3 xh3irq external array - enabling that source only
    // ever produced a single spurious edge, never the periodic tick.
    unsafe {
        asm!("csrs mie, {}", in(reg) 1usize << 7, options(nomem, nostack)); // mie.MTIE
    }
}

/// Arm this core's timer compare, pico-sdk's rollover-safe write order:
/// low half to all-ones first (the compare can never match mid-update),
/// then high, then low.
pub fn set_mtimecmp(v: u64) {
    write32(SIO_BASE + SIO_MTIMECMP, u32::MAX);
    write32(SIO_BASE + SIO_MTIMECMP + 4, (v >> 32) as u32);
    write32(SIO_BASE + SIO_MTIMECMP, v as u32);
}

/// 64-bit mtime with the hi-lo-hi retry from the RISC-V ISA manual.
pub fn rdtime64() -> u64 {
    loop {
        let h0 = read32(SIO_BASE + SIO_MTIME + 4);
        let l = read32(SIO_BASE + SIO_MTIME);
        let h1 = read32(SIO_BASE + SIO_MTIME + 4);
        if h0 == h1 {
            return l as u64 | ((h1 as u64) << 32);
        }
    }
}

pub fn init() {
    // Clock tree FIRST (XOSC -> CLK_REF -> CLK_SYS -> CLK_PERI). Every
    // peripheral register touched below - UART0 at 0x4007_0000, IO_BANK0,
    // PADS_BANK0 - sits behind clk_peri. Accessing one before the tree is
    // up can hang the bus with no way out (the CPU waits forever for a bus
    // response that never comes). This clocks-first ordering is the proven
    // milestone-1 sequence.
    clocks_init();
    uart0_reset_release();
    crate::console::init();
    pins_init();
}

/// Milestone 1: toggle the blink LED and emit a heartbeat line, forever.
pub fn run() -> ! {
    let mut beat = 0u32;
    loop {
        write32(SIO_BASE + SIO_GPIO_OUT_XOR, 1 << LED_PIN);
        crate::println!(
            "canq: heartbeat #{beat} (LED GP{LED_PIN} + UART0 115200 8N1)"
        );
        beat = beat.wrapping_add(1);
        delay();
    }
}

/// Rough busy-wait. At the 12 MHz XOSC clock, 1.5M iterations take on the
/// order of a second; the exact rate only matters for eyeballing the LED.
fn delay() {
    let mut i = 0u32;
    while i < 1_500_000 {
        i += 1;
        core::hint::black_box(i);
    }
}
