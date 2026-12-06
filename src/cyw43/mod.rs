//! Low-level CYW43439 gSPI bus for the Raspberry Pi Pico 2 W.
//!
//! The Pico 2 W's radio hangs off the on-board Infineon CYW43439, which talks
//! to the RP2350 over a half-duplex "gSPI" bus on four internal pins that are
//! *not* broken out to the header:
//!
//! ```text
//! GP23  REG_ON   chip power / enable          (output)
//! GP24  DATA     shared MOSI/MISO + IRQ line  (bidirectional)
//! GP25  CS_N     chip select, idle high       (output)
//! GP29  CLK      gSPI clock, idle low         (output)
//! ```
//!
//! This module owns only the RP2350 hardware layer: pin muxing, pad setup,
//! power-up sequencing, and the PIO0 state machine that shifts gSPI
//! transactions. The protocol stack, firmware download and Wi-Fi control
//! live in `async_driver.rs`, which uses the upstream `cyw43` crate.
//!
//! ## Bus timing
//!
//! SPI mode 0 (CPOL=0, CPHA=0), MSB first, half-duplex. A transaction keeps
//! CS low while it shifts out a 32-bit command word, flips the shared data
//! pin to an input, and shifts the response in. The command word layout is
//! `[31]=write [30]=incr [29:28]=func [27:11]=addr [10:0]=len(bytes)`; before
//! the firmware sets 32-bit word length the bus words are byte-swapped in
//! 16-bit halves (`swap16`).
//!
//! The bus is driven by PIO0 state machine 0 running a pico-sdk-derived
//! `spi_gap0_sample1` program (the low-speed variant: it samples the shared
//! data line on the rising clock edge, the correct SPI mode 0 point): it
//! shifts `X+1` bits out MSB-first, releases the data pin, then shifts
//! `Y+1` bits in, all under sideset-controlled clocking. X and Y are loaded
//! per transaction through the TX FIFO plus `OUT X/Y, 32` executed via
//! `SMx_INSTR` (`set x, N` only covers 0-31). The state machine is stopped,
//! re-armed and restarted around every transaction, mirroring pico-sdk
//! `cyw43_spi_transfer`; the CPU polls the FIFO status bits instead of using
//! DMA.

mod async_driver;

pub use async_driver::start as start_async;
pub use async_driver::status as wifi_status;

// Wi-Fi bus pins (see module comment).
const PIN_REG_ON: u32 = 23;
const PIN_DATA: u32 = 24;
const PIN_CS: u32 = 25;
const PIN_CLK: u32 = 29;

// SIO fast-GPIO window (RP2350). Only the SET/CLR families are needed:
// CS and REG_ON stay on plain SIO GPIO, the bus pins belong to PIO0.
const SIO_BASE: usize = 0xd000_0000;
const SIO_GPIO_OUT_SET: usize = 0x18;
const SIO_GPIO_OUT_CLR: usize = 0x20;
const SIO_GPIO_OE_SET: usize = 0x38;
const SIO_GPIO_OE_CLR: usize = 0x40;

/// IO_BANK0 function select values; matches board.rs (`FUNC_SIO`) plus the
/// PIO0 select (`GPIO_FUNC_PIO0`).
const IOFUNC_SIO: u32 = 5;
const IOFUNC_PIO0: u32 = 6;

// PADS_BANK0 @ 0x4003_8000: per-pin pad control @ 0x04 + 4n. Pull-up enable
// is bit 3, pull-down enable bit 2, schmitt trigger bit 1, fast slew bit 0,
// drive strength bits [5:4] (reset: pull-down on, isolation on).
const PADS_BANK0_BASE: usize = 0x4003_8000;

// IO_BANK0 interrupt registers for GPIO24 (DATA, also the chip's host-wake
// line). Each GPIO owns four bits: level-low, level-high, edge-low,
// edge-high. We use level-high, matching pico-sdk's cyw43 driver.
const IO_BANK0_BASE: usize = 0x4002_8000;
const IO_BANK0_INTR3: usize = 0x23c;
const IO_BANK0_PROC0_INTE3: usize = 0x254;
const GPIO24_LEVEL_HIGH: u32 = 1 << 1;
pub(super) const IO_IRQ_BANK0: usize = 21;
const PADS_IO_BASE: usize = 0x04;
const PADS_PUE_BIT: u32 = 1 << 3;
const PADS_PDE_BIT: u32 = 1 << 2;
const PADS_SCHMITT_BIT: u32 = 1 << 1;
const PADS_SLEW_BIT: u32 = 1 << 0;
const PADS_DRIVE_BITS: u32 = 0x30;
const PADS_DRIVE_12MA: u32 = 0x3 << 4;

// RESETS @ 0x4002_0000 (same block board.rs uses for UART0); PIO0 is bit 11.
const RESETS_BASE: usize = 0x4002_0000;
const RESETS_RESET: usize = 0x00;
const RESETS_RESET_DONE: usize = 0x08;
const RESET_PIO0: u32 = 1 << 11;

// PIO0 @ 0x5020_0000 (RP2350 moved the PIO instances into the 0x5xxxxxxx
// fast-peripheral window; offsets per the RP2350 `hardware/regs/pio.h`).
const PIO0_BASE: usize = 0x5020_0000;
const PIO_CTRL: usize = 0x00;
const PIO_FSTAT: usize = 0x04;
const PIO_TXF0: usize = 0x10;
const PIO_RXF0: usize = 0x20;
const PIO_INPUT_SYNC_BYPASS: usize = 0x38;
const PIO_IMEM: usize = 0x48;
const PIO_SM0_CLKDIV: usize = 0xc8;
const PIO_SM0_EXECCTRL: usize = 0xcc;
const PIO_SM0_SHIFTCTRL: usize = 0xd0;
const PIO_SM0_INSTR: usize = 0xd8;
const PIO_SM0_PINCTRL: usize = 0xdc;

// CTRL: SM0 enable / restart / clock-divider restart. The restart bits are
// action bits (pico-sdk writes them with a set-bit RMW).
const CTRL_SM_ENABLE: u32 = 1 << 0;
const CTRL_SM_RESTART: u32 = 1 << 4;
const CTRL_CLKDIV_RESTART: u32 = 1 << 8;

// FSTAT: per-SM FIFO status, one bit per state machine; SM0 uses the low
// bit of each family.
const FSTAT_RXEMPTY_SM0: u32 = 1 << 8;
const FSTAT_TXFULL_SM0: u32 = 1 << 16;

// SHIFTCTRL: toggle to flush the FIFOs (pico-sdk `pio_sm_clear_fifos`).
const SHIFTCTRL_FJOIN_RX: u32 = 1 << 31;

// --- gSPI bus registers and constants (embassy consts.rs) ---
pub(super) const FUNC_BUS: u32 = 0;
pub(super) const REG_BUS_TEST_RO: u32 = 0x14;

fn read32(addr: usize) -> u32 {
    unsafe { (addr as *const u32).read_volatile() }
}

fn write32(addr: usize, val: u32) {
    unsafe { (addr as *mut u32).write_volatile(val) }
}

/// Coarse busy-wait in microseconds. The kernel currently runs straight off
/// the 12 MHz crystal (no PLL yet), so a tight loop is a usable if imprecise
/// time base for the chip's power-up and reset waits. Stages that need
/// precise timing will move to the platform timer instead.
pub(super) fn delay_us(us: u32) {
    // Roughly three loop iterations per microsecond at 12 MHz; the exact
    // rate only has to be in the right ballpark for a reset wait.
    let mut i = 0u32;
    let n = us.saturating_mul(3);
    while i < n {
        i += 1;
        core::hint::black_box(i);
    }
}

/// Set a pin's pad pull-up / pull-down (pico-sdk `gpio_set_pulls`).
fn pad_pull(pin: u32, up: bool, down: bool) {
    let addr = PADS_BANK0_BASE + PADS_IO_BASE + 4 * pin as usize;
    let v = read32(addr);
    let mut v = v & !(PADS_PUE_BIT | PADS_PDE_BIT);
    if up {
        v |= PADS_PUE_BIT;
    }
    if down {
        v |= PADS_PDE_BIT;
    }
    write32(addr, v);
}

/// Pad config for the two PIO-driven bus lines, mirroring pico-sdk
/// `cyw43_spi_init`: 12 mA drive and fast slew on both, plus a schmitt
/// trigger on the shared data line (the chip drives it back at us). Pull-down
/// keeps the line defined while the chip is off.
fn pad_pio_pin(pin: u32, schmitt: bool) {
    let addr = PADS_BANK0_BASE + PADS_IO_BASE + 4 * pin as usize;
    let mut v = read32(addr)
        & !(PADS_PUE_BIT | PADS_PDE_BIT | PADS_SCHMITT_BIT | PADS_DRIVE_BITS | PADS_SLEW_BIT);
    v |= PADS_PDE_BIT | PADS_DRIVE_12MA | PADS_SLEW_BIT;
    if schmitt {
        v |= PADS_SCHMITT_BIT;
    }
    write32(addr, v);
}

/// Release PIO0 from reset (same assert/deassert dance as board.rs's
/// `uart0_reset_release`; the clock tree is already up by the time this runs).
fn pio_reset_release() {
    let r = read32(RESETS_BASE + RESETS_RESET);
    write32(RESETS_BASE + RESETS_RESET, r | RESET_PIO0);
    write32(RESETS_BASE + RESETS_RESET, r & !RESET_PIO0);
    while read32(RESETS_BASE + RESETS_RESET_DONE) & RESET_PIO0 == 0 {
        core::hint::spin_loop();
    }
}

/// Route the four Wi-Fi pins (REG_ON/CS to SIO, DATA/CLK to PIO0), apply the
/// pad config, bypass the data line's input synchronizer for PIO sampling,
/// release PIO0 from reset, load the gSPI program and configure SM0. The
/// bus is parked in its idle state: CS deasserted (high), REG_ON low so the
/// chip stays off until `bus_reset`, SM0 disabled.
fn gpio_setup() {
    crate::board::pin_setup(PIN_REG_ON, IOFUNC_SIO);
    crate::board::pin_setup(PIN_CS, IOFUNC_SIO);
    crate::board::pin_setup(PIN_DATA, IOFUNC_PIO0);
    crate::board::pin_setup(PIN_CLK, IOFUNC_PIO0);

    pad_pull(PIN_REG_ON, true, false); // REG_ON pulled up
    pad_pio_pin(PIN_DATA, true); // shared data line: pulldown + schmitt
    pad_pio_pin(PIN_CLK, false); // clock: pulldown

    // `in pins` would otherwise sample through the two-flop input
    // synchronizer; bypass it so the PIO sees the pad directly (pico-sdk
    // enables the same bypass for the data line).
    write32(PIO0_BASE + PIO_INPUT_SYNC_BYPASS, 1 << PIN_DATA);

    pio_reset_release();

    // Program + SM0 configuration (see the program comment below). SM0 is
    // left disabled; the first transaction arms it.
    for (i, &instr) in PIO_PROGRAM.iter().enumerate() {
        write32(PIO0_BASE + PIO_IMEM + 4 * i, instr as u32);
    }
    write32(PIO0_BASE + PIO_SM0_CLKDIV, SM0_CLKDIV);
    write32(PIO0_BASE + PIO_SM0_EXECCTRL, SM0_EXECCTRL);
    write32(PIO0_BASE + PIO_SM0_SHIFTCTRL, SM0_SHIFTCTRL);
    write32(PIO0_BASE + PIO_SM0_PINCTRL, SM0_PINCTRL);

    // The sideset pin only drives when its pindirs bit is set, and the SM's
    // pindirs register is not memory-mapped - arm the clock line the pico-sdk
    // way (SET-group swap + executed `set pindirs`). Nothing ever clears this
    // bit afterwards: the program's `set pindirs, 0` only touches GP24.
    set_pindir(PIN_CLK, true);

    write32(SIO_BASE + SIO_GPIO_OUT_SET, 1 << PIN_CS);
    write32(SIO_BASE + SIO_GPIO_OUT_CLR, 1 << PIN_REG_ON);
    write32(
        SIO_BASE + SIO_GPIO_OE_SET,
        (1 << PIN_CS) | (1 << PIN_REG_ON),
    );
}

/// Park DATA as a plain SIO output driven low and take CLK off the PIO while
/// the chip powers up, mirroring pico-sdk `cyw43_spi_gpio_setup` /
/// `cyw43_spi_reset`. The CYW43439 samples its interface configuration while
/// REG_ON rises, and the reference driver drives DATA low there.
fn chip_powerup_pins() {
    write32(SIO_BASE + SIO_GPIO_OUT_CLR, 1 << PIN_DATA);
    crate::board::pin_setup(PIN_DATA, IOFUNC_SIO);
    write32(SIO_BASE + SIO_GPIO_OE_SET, 1 << PIN_DATA);
    crate::board::pin_setup(PIN_CLK, IOFUNC_SIO);
    write32(SIO_BASE + SIO_GPIO_OE_CLR, 1 << PIN_CLK);
}

/// Route the shared data and clock pins back to PIO0 for a transaction.
fn chip_bus_pins() {
    crate::board::pin_setup(PIN_DATA, IOFUNC_PIO0);
    crate::board::pin_setup(PIN_CLK, IOFUNC_PIO0);
}

/// Configure GP24 as a level-high interrupt source. The DATA line doubles as
/// the chip's host-wake output, so the same pad that PIO shifts data on can
/// wake the driver when the chip has an event.
pub(super) fn event_irq_configure() {
    // Clear stale edge latches. Level-high is read-only in INTR3 and follows
    // the pad, so it needs no acknowledge.
    write32(
        IO_BANK0_BASE + IO_BANK0_INTR3,
        (1 << 2) | (1 << 3), // GPIO24 edge-low / edge-high
    );
    event_irq_disable();
}

pub(super) fn event_irq_enable() {
    let flags = crate::cpu::irq_save();
    let addr = IO_BANK0_BASE + IO_BANK0_PROC0_INTE3;
    write32(addr, read32(addr) | GPIO24_LEVEL_HIGH);
    crate::cpu::irq_restore(flags);
}

pub(super) fn event_irq_disable() {
    let flags = crate::cpu::irq_save();
    let addr = IO_BANK0_BASE + IO_BANK0_PROC0_INTE3;
    write32(addr, read32(addr) & !GPIO24_LEVEL_HIGH);
    crate::cpu::irq_restore(flags);
}

pub(super) fn event_irq_pending() -> bool {
    read32(IO_BANK0_BASE + IO_BANK0_INTR3) & GPIO24_LEVEL_HIGH != 0
}

/// pico-sdk `spi_gap0_sample1` with one extra turnaround instruction,
/// assembled by hand from `pio_instructions.h`: `opcode | (arg1 << 5) |
/// arg2`, with the `.side_set 1` value ORed in at bit 12. It samples the data
/// line on the rising clock edge, the correct SPI mode 0 sample point.
///
/// ```text
/// .side_set 1
/// lp:  out pins, 1    side 0   ; 0x6001  shift one bit out, MSB first
///      jmp x-- lp     side 1   ; 0x1040  rising edge; loop X+1 times total
///      set pindirs, 0 side 0   ; 0xE080  release the data pin (input)
///      nop            side 0   ; 0xA042  turnaround: hold the clock low a
///                              ;         full instruction longer so the chip
///                              ;         has driven the first response bit
/// lp2: in pins, 1     side 1   ; 0x5001  sample one bit in on the rising edge
///      jmp y-- lp2    side 0   ; 0x0084  loop Y+1 times total
/// ```
///
/// The extra low phase is what makes the first response bit come back
/// correctly: the chip releases the shared line after the command and needs a
/// little longer than one half period before it drives the first bit, and the
/// pad's pull-down otherwise wins that race and reads a zero. Keeping the
/// clock low avoids adding a clock edge the chip would count as a data bit.
///
/// `jmp x--` jumps while the counter is non-zero and decrements afterwards,
/// so X = bits-1 shifts exactly `bits` bits out (the pico-sdk convention:
/// `tx_length * 8 - 1`). After the read loop the program wraps back to `lp`
/// and stalls on the empty TX FIFO, which is where a transaction leaves it.
const PIO_PROGRAM: [u16; 6] = [0x6001, 0x1040, 0xE080, 0xA042, 0x5001, 0x0084];

// Instructions executed directly through SM0_INSTR (see the module comment):
// the SET group is pinned to GP24, so `set pindirs` only touches the data
// line; `jmp 0` points the PC at the wrap target (instruction 0).
const EXEC_OUT_X: u32 = 0x6020; // out x, 32  (pull one TX word into X)
const EXEC_OUT_Y: u32 = 0x6040; // out y, 32
const EXEC_SET_PINDIRS_OUT: u32 = 0xe081; // set pindirs, 1
const EXEC_SET_PINDIRS_OFF: u32 = 0xe080; // set pindirs, 0
const EXEC_JMP_WRAP: u32 = 0x0000; // jmp 0

// SM0 configuration:
//  * CLKDIV 2.0 -> the SM runs at 6 MHz, so a bit (two instructions) takes
//    333 ns and the gSPI clock lands at ~3 MHz. The low-speed PIO variant
//    samples on the rising edge. 6 MHz was tested with both pico-sdk PIO
//    variants and corrupts the chip's boot probe, so stay at the reference
//    clock until the power-up sequence can be re-timed.
//  * EXECCTRL: wrap target 0, wrap top 5 (the last program instruction).
//  * SHIFTCTRL: autopull + autopush with a 32-bit threshold (field value 0
//    means 32), both shift registers left (MSB first). The shift-direction
//    bits reset to 1 (right), so they must be written as 0 explicitly.
//  * PINCTRL: OUT/SET/IN base = GP24 (one pin each), SIDESET base = GP29
//    (one bit: the clock).
const SM0_CLKDIV: u32 = 2 << 16;
const SM0_EXECCTRL: u32 = 5 << 12;
const SM0_SHIFTCTRL: u32 = (1 << 17) | (1 << 16);
const SM0_PINCTRL: u32 = (PIN_DATA)
    | (PIN_DATA << 5)
    | (PIN_CLK << 10)
    | (PIN_DATA << 15)
    | (1 << 20)
    | (1 << 26)
    | (1 << 29);

// Bounded spins so a dead chip reports through the bus test instead of
// hanging the board. A poll iteration is a few microseconds at 12 MHz, so
// these bound each FIFO wait at roughly a tenth of a second.
const RX_TIMEOUT: u32 = 200_000;
const TX_TIMEOUT: u32 = 200_000;

/// Sentinel returned when a FIFO wait times out. Distinct from any value the
/// chip legitimately returns, and invariant under `swap16`, so the bus test
/// can tell "no answer" from "wrong answer".
const TIMEOUT_WORD: u32 = 0xffff_ffff;

#[inline]
fn sm_stop() {
    let a = PIO0_BASE + PIO_CTRL;
    write32(a, read32(a) & !CTRL_SM_ENABLE);
}

#[inline]
fn sm_start() {
    let a = PIO0_BASE + PIO_CTRL;
    write32(a, read32(a) | CTRL_SM_ENABLE);
}

#[inline]
fn sm_restart() {
    let a = PIO0_BASE + PIO_CTRL;
    write32(a, read32(a) | CTRL_SM_RESTART);
}

#[inline]
fn clkdiv_restart() {
    let a = PIO0_BASE + PIO_CTRL;
    write32(a, read32(a) | CTRL_CLKDIV_RESTART);
}

/// Flush both FIFOs by toggling the RX-join state (pico-sdk
/// `pio_sm_clear_fifos`); protects against a stale word from a previous,
/// timed-out transaction desynchronising the protocol.
#[inline]
fn clear_fifos() {
    let a = PIO0_BASE + PIO_SM0_SHIFTCTRL;
    let v = read32(a);
    write32(a, v ^ SHIFTCTRL_FJOIN_RX);
    write32(a, v);
}

/// Execute one instruction immediately through SM0_INSTR (the SM is stopped
/// during transaction setup, so this cannot race with program flow).
#[inline]
fn exec(instr: u32) {
    write32(PIO0_BASE + PIO_SM0_INSTR, instr);
}

/// Write one bit of the SM's pindirs register. The register has no
/// memory-mapped window, so pico-sdk writes it by pointing the SET pin group
/// at the target pin, executing `set pindirs, v` through SM0_INSTR, and
/// restoring the group (pico-sdk `pio_sm_set_pindirs_with_mask`). The cyw43
/// program's own `set pindirs, 0` only clears the SET-group bit (GP24), so
/// bits written here - notably the sideset clock's - survive every
/// transaction.
fn set_pindir(pin: u32, val: bool) {
    let a = PIO0_BASE + PIO_SM0_PINCTRL;
    let saved = read32(a);
    // SET group := (pin, 1): SET_BASE [9:5], SET_COUNT [28:26].
    write32(
        a,
        (saved & !((0x1f << 5) | (0x7 << 26))) | (1 << 26) | (pin << 5),
    );
    exec(if val {
        EXEC_SET_PINDIRS_OUT
    } else {
        EXEC_SET_PINDIRS_OFF
    });
    write32(a, saved);
}

#[inline]
fn tx_push(word: u32) {
    let mut t = TX_TIMEOUT;
    while read32(PIO0_BASE + PIO_FSTAT) & FSTAT_TXFULL_SM0 != 0 {
        if t == 0 {
            // The SM is not draining; dropping the word makes the transaction
            // fail visibly in the bus test rather than spinning forever.
            return;
        }
        t -= 1;
        core::hint::spin_loop();
    }
    write32(PIO0_BASE + PIO_TXF0, word);
}

/// Wait for the next RX word, or the timeout sentinel. The SM only pushes a
/// word once 32 bits have been clocked in, so a word here is a complete one.
fn rx_word() -> u32 {
    let mut t = RX_TIMEOUT;
    loop {
        if read32(PIO0_BASE + PIO_FSTAT) & FSTAT_RXEMPTY_SM0 == 0 {
            return read32(PIO0_BASE + PIO_RXF0);
        }
        if t == 0 {
            return TIMEOUT_WORD;
        }
        t -= 1;
        core::hint::spin_loop();
    }
}

/// Arm SM0 for one transaction: stop it, flush state, set the data pin's
/// direction, restart the SM and its clock divider, point X/Y at the bit
/// counts (minus one, per the `jmp x--` semantics), jump to the wrap target
/// and preload the first word. Mirrors pico-sdk `cyw43_spi_transfer`'s setup
/// sequence, including pushing the first word before the SM is enabled so it
/// never starts on an empty FIFO.
///
/// The pin directions are set before the restart, like the pico-sdk: GP24
/// (DATA) through the SET group and GP29 (CLK, the side-set line) through a
/// SET-group swap. A PIO pin only drives when its pindirs bit is set.
fn xfer_setup(out_bits: u32, in_bits: u32, first: u32) {
    sm_stop();
    clear_fifos();
    set_pindir(PIN_DATA, true);
    set_pindir(PIN_CLK, true);
    sm_restart();
    clkdiv_restart();
    tx_push(out_bits - 1);
    exec(EXEC_OUT_X);
    tx_push(in_bits - 1);
    exec(EXEC_OUT_Y);
    exec(EXEC_JMP_WRAP);
    tx_push(first);
    // Assert CS only now, so the chip sees the first clock edge within a few
    // cycles of being selected (the pico-sdk asserts CS and starts the SM in
    // the same setup window too).
    cs_low();
    sm_start();
}

#[inline]
fn cs_low() {
    write32(SIO_BASE + SIO_GPIO_OUT_CLR, 1 << PIN_CS);
}

#[inline]
fn cs_high() {
    write32(SIO_BASE + SIO_GPIO_OUT_SET, 1 << PIN_CS);
}

/// Swap the 16-bit halves of a word (pre-firmware bus word order).
pub(super) fn swap16(x: u32) -> u32 {
    x.rotate_left(16)
}

/// Write `words` (first is the command word), then clock in one trailing
/// status word, all under a single CS assertion. Mirrors embassy's
/// `PioSpi::write`: `len * 32` bits out, 32 bits in.
pub(super) fn cmd_write(words: &[u32]) -> u32 {
    xfer_setup(words.len() as u32 * 32, 32, words[0]);
    for &w in &words[1..] {
        tx_push(w);
    }
    let status = rx_word();
    cs_high();
    status
}

/// Write one command word, then clock in `read.len() + 1` words (the extra
/// trailing word is status). Mirrors embassy's `PioSpi::cmd_read`.
pub(super) fn cmd_read(cmd: u32, read: &mut [u32]) -> u32 {
    xfer_setup(32, (read.len() as u32 + 1) * 32, cmd);
    for slot in read.iter_mut() {
        *slot = rx_word();
    }
    let status = rx_word();
    cs_high();
    status
}
