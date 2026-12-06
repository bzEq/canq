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
const FUNC_NULL: u32 = 0x1f;

// PADS_BANK0 @ 0x4003_8000: per-pin control @ 4 + 4n.
const PADS_IO_BASE: usize = 0x04;
const PADS_PDE_BIT: u32 = 1 << 2; // pull-down enable
const PADS_PUE_BIT: u32 = 1 << 3; // pull-up enable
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

// SIO @ 0xd000_0000: inter-processor mailbox FIFO and doorbells
// (datasheet 3.1.5 / 3.1.6). Each core writes its outgoing FIFO via
// FIFO_WR and reads its incoming FIFO via FIFO_RD; the two directions are
// separate 4-deep queues. DOORBELL_OUT_SET raises the *opposite* core's
// DOORBELL_IN, which asserts that core's SIO_IRQ_BELL interrupt; the
// receiver acknowledges by writing the bits back to DOORBELL_IN_CLR.
const SIO_FIFO_ST: usize = 0x50;
const SIO_FIFO_WR: usize = 0x54;
const SIO_FIFO_RD: usize = 0x58;
const SIO_DOORBELL_OUT_SET: usize = 0x180;
const SIO_DOORBELL_IN_CLR: usize = 0x18c;
const FIFO_ST_VLD: u32 = 1 << 0; // incoming FIFO holds data
const FIFO_ST_RDY: u32 = 1 << 1; // outgoing FIFO has room

// Hazard3 xh3irq windowed CSRs (rvcsr.h). Peripheral interrupts arrive as
// machine external interrupts (mcause 11) once their source is enabled in
// the MEIEA array (CSR 0xbe0) and mie.MEIE is set. An MEIEA operand carries
// the 16-source window index in bits [4:0] and that window's enable mask in
// bits [31:16]. These are custom CSRs, so the addresses appear as inline-asm
// literals rather than Rust constants. MEINEXT (CSR 0xbe4) reads back the
// highest-priority active source pre-shifted left by 2, bit 31 set when none
// is active; reading it with the UPDATE bit (imm 1) also records the IRQ in
// MEICONTEXT.
const MIE_MEIE: usize = 1 << 11; // mie.MEIE: global machine-external enable
/// Inter-core doorbell interrupt source number (intctrl.h SIO_IRQ_BELL).
pub const SIO_IRQ_BELL: usize = 26;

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
/// RP2350-only), then IO_BANK0 routes the pad to the peripheral. Shared with
/// the CYW43 driver, which routes its Wi-Fi pins to the SIO function.
pub(crate) fn pin_setup(pin: u32, func: u32) {
    let pads = PADS_BANK0_BASE + PADS_IO_BASE + 4 * pin as usize;
    let v = read32(pads);
    write32(pads, (v & !(PADS_IE_BIT | PADS_OD_BIT | PADS_ISO_BIT)) | PADS_IE_BIT);

    let ctrl = IO_BANK0_BASE + IO_BANK0_CTRL_STRIDE * pin as usize + IO_BANK0_CTRL_OFFSET;
    // Write FUNCSEL and clear INOVER/OEOVER/OUTOVER/IRQOVER. The bootrom can
    // leave overrides on a pin; a read-modify-write would preserve them and
    // make the UART input ignore the pad.
    write32(ctrl, func & IO_BANK0_FUNCSEL_MASK);
}

/// Set a pad's internal pull resistors.
fn pin_pull(pin: u32, up: bool, down: bool) {
    let pads = PADS_BANK0_BASE + PADS_IO_BASE + 4 * pin as usize;
    let mut v = read32(pads) & !(PADS_PUE_BIT | PADS_PDE_BIT);
    if up {
        v |= PADS_PUE_BIT;
    }
    if down {
        v |= PADS_PDE_BIT;
    }
    write32(pads, v);
}

/// UART0 pins. RP2350 ORs every GPIO selected for the same peripheral
/// input, so all alternate RX and TX pins are explicitly parked at NULL.
/// GP0/GP1 are the Pico's usual console pins.
const UART_TX_PIN: u32 = 0;
const UART_RX_PIN: u32 = 1;
const UART_TX_ALTERNATES: [u32; 5] = [12, 14, 16, 18, 28];
const UART_RX_ALTERNATES: [u32; 6] = [3, 13, 15, 17, 19, 29];

fn pins_init() {
    // RP2350 also routes UART0 RX through FUNCSEL 11 (UART_AUX) on GP3,
    // GP15 and GP19; park every alternate input before selecting GP1.
    for pin in UART_TX_ALTERNATES {
        pin_setup(pin, FUNC_NULL);
    }
    for pin in UART_RX_ALTERNATES {
        pin_setup(pin, FUNC_NULL);
    }
    pin_setup(UART_TX_PIN, FUNC_UART);
    pin_setup(UART_RX_PIN, FUNC_UART);
    pin_pull(UART_RX_PIN, true, false); // idle-high RX when the adapter TX is absent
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

/// Enable this core's inter-processor interrupt (the SIO doorbell).
///
/// A doorbell rings as the Hazard3 xh3irq external source SIO_IRQ_BELL
/// (26): enable that source in the MEIEA window array (source 26 lives in
/// window 1, bit 10, so the operand is `1 | (1 << 10) << 16`) and set
/// mie.MEIE. The interrupt also needs mstatus.MIE, which the caller sets
/// right afterwards. Run per core from trap::init_timer.
pub fn ipi_init() {
    // MEIEA operand: window index 1 (bits [4:0]) + enable mask 1<<10
    // (bits [31:16]). csrs matches pico-sdk's hazard3_irqarray_set; the
    // array resets to zero, so setting is equivalent to writing here.
    let operand: usize = 1 | ((1usize << 10) << 16);
    unsafe {
        asm!("csrs 0xbe0, {}", in(reg) operand, options(nomem, nostack));
        asm!("csrs mie, {}", in(reg) MIE_MEIE, options(nomem, nostack));
    }
}

/// Enable an arbitrary Hazard3 external interrupt source on this core.
///
/// `source` is the xh3irq source number (0..512); the MEIEA array is
/// windowed in groups of 16. The source's device handler still has to be
/// registered with `crate::irq` and must clear the device condition.
pub fn irq_enable(source: usize) {
    let window = source / 16;
    let bit = source % 16;
    let operand: usize = window | ((1usize << bit) << 16);
    unsafe {
        asm!("csrs 0xbe0, {}", in(reg) operand, options(nomem, nostack));
    }
}

/// Ring the doorbell of the core(s) named by `mask` (inter-processor
/// interrupt).
///
/// Each set bit is written to DOORBELL_OUT_SET, raising the matching
/// DOORBELL_IN bit - and therefore SIO_IRQ_BELL - on the *opposite* core.
/// The receiver (trap.rs, mcause 11) treats any bell as a reschedule hint,
/// so the bit-to-hart mapping carries no meaning beyond "not me".
pub fn ipi_send(mask: usize) {
    write32(SIO_BASE + SIO_DOORBELL_OUT_SET, mask as u32 & 0xff);
}

/// Claim the pending machine-external interrupt and return its xh3irq
/// source number.
///
/// Reading MEINEXT with the UPDATE bit records the IRQ in MEICONTEXT - the
/// controller's claim step (pico-sdk crt0_riscv.S does the same). The read
/// value is the source number shifted left by 2. Bit 31 means "no active
/// source": a level-sensitive peripheral (notably the CYW43 host-wake line)
/// can deassert between the trap and the claim, so this is a normal spurious
/// interrupt rather than an error.
pub fn ipi_claim() -> Option<usize> {
    let next: usize;
    unsafe {
        asm!("csrrsi {}, 0xbe4, 1", out(reg) next, options(nomem, nostack));
    }
    if next & (1 << 31) != 0 {
        None
    } else {
        Some((next >> 2) & 0x1ff)
    }
}

/// Consume this core's pending doorbells: return the asserted IN bits and
/// clear them (write-1-to-clear), which deasserts SIO_IRQ_BELL. A bell that
/// arrives after the read stays set, so no wakeup is lost.
pub fn ipi_take() -> u32 {
    let v = read32(SIO_BASE + SIO_DOORBELL_IN_CLR);
    if v != 0 {
        write32(SIO_BASE + SIO_DOORBELL_IN_CLR, v);
    }
    v
}

/// Launch core 1 through the bootrom's wait_for_vector handshake.
///
/// After reset the bootrom parks core 1 in a sleep loop (Hazard3
/// `h3.block`) that drains its incoming FIFO, echoes a 0 and waits for the
/// launch sequence {0, 0, 1, mtvec, sp, entry} (datasheet 5.3; the SDK's
/// multicore_launch_core1_raw drives the same sequence). The decisive
/// detail: core 1's `h3.block` sleep is roused only by an `h3.unblock`
/// signal from core 0 - writing the FIFO does *not* wake it - so every push
/// is followed by an `h3.unblock` (`slt x0, x0, x1`, the Hazard3 xh3power
/// encoding). Core 1 echoes each word; once the whole sequence is echoed the
/// bootrom loads core 1's mtvec/sp from it and jumps to `entry`
/// (core1_entry in boot_rp2350.S).
///
/// IRQs are masked for the handshake so a tick cannot interleave, and the
/// waits are bounded: an unresponsive core 1 yields false instead of hanging
/// the board. The caller panics on false, because without core 1 the tasks
/// pinned to cpu 1 would never run.
pub fn launch_core1(entry: usize, sp: usize) -> bool {
    let vector_table: usize;
    unsafe {
        asm!("csrr {}, mtvec", out(reg) vector_table, options(nomem, nostack));
    }
    let seq = [0u32, 0, 1, vector_table as u32, sp as u32, entry as u32];

    // With IRQs off the handshake completes in a few microseconds; a few
    // million idle iterations is orders of magnitude more than core 1 needs
    // to wake and echo, yet still short enough to report a missing core.
    const TIMEOUT: u32 = 2_000_000;
    let flags = crate::cpu::irq_save();
    let mut i = 0;
    let ok = 'outer: loop {
        while i < seq.len() {
            let cmd = seq[i];
            if cmd == 0 {
                // Drain core 1's echoes before (re)starting the sequence.
                while read32(SIO_BASE + SIO_FIFO_ST) & FIFO_ST_VLD != 0 {
                    let _ = read32(SIO_BASE + SIO_FIFO_RD);
                }
            }
            // Push, waiting for room in the outgoing FIFO.
            let mut t = TIMEOUT;
            while read32(SIO_BASE + SIO_FIFO_ST) & FIFO_ST_RDY == 0 {
                if t == 0 {
                    break 'outer false;
                }
                t -= 1;
                core::hint::spin_loop();
            }
            write32(SIO_BASE + SIO_FIFO_WR, cmd);
            // Wake core 1 from its h3.block sleep so it observes the word
            // just pushed; a FIFO write alone leaves it asleep.
            unsafe { asm!("slt x0, x0, x1", options(nostack)) };
            // Pop the echo.
            let mut t = TIMEOUT;
            let resp = loop {
                if read32(SIO_BASE + SIO_FIFO_ST) & FIFO_ST_VLD != 0 {
                    break read32(SIO_BASE + SIO_FIFO_RD);
                }
                if t == 0 {
                    break 'outer false;
                }
                t -= 1;
                core::hint::spin_loop();
            };
            i = if resp == cmd { i + 1 } else { 0 };
        }
        break 'outer true;
    };
    crate::cpu::irq_restore(flags);
    ok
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
