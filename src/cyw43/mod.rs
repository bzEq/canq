//! CYW43439 Wi-Fi SoC driver for the Raspberry Pi Pico 2 W (milestone 4).
//!
//! The Pico 2 W's only user LED and its only radio hang off the on-board
//! Infineon CYW43439, which talks to the RP2350 over a half-duplex "gSPI"
//! bus on four internal pins that are *not* broken out to the header:
//!
//! ```text
//! GP23  REG_ON   chip power / enable          (output)
//! GP24  DATA     shared MOSI/MISO + IRQ line  (bidirectional)
//! GP25  CS_N     chip select, idle high       (output)
//! GP29  CLK      gSPI clock, idle low         (output)
//! ```
//!
//! (Pico 2 W wiring is identical to the RP2040 Pico W; see the board
//! datasheet section 2.1 / 3.8.) The chip is a bare radio until its firmware
//! is downloaded over this bus; only then do the ioctl / GPIO / 802.11
//! commands work. The onboard LED is the chip's `WL_GPIO0`: it can be driven
//! through the `gpioout` iovar, or directly through the ChipCommon GPIO
//! output register, which the breathing-LED software PWM uses.
//!
//! This module is a synchronous port of the protocol logic from
//! `embassy-rs/cyw43` (itself based on Infineon's wifi-host-driver and the
//! pico-sdk `cyw43_bus_pio_spi`), re-targeted at canq's bare-metal SIO GPIO
//! and the RP2350. The firmware and CLM blobs are staged in `firmware/` under
//! a permissive binary license; the download step links them into flash and
//! reads them in place through the XIP window.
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
//! `Y+1` bits in, all under sideset-controlled clocking. X and
//! Y are loaded per transaction through the TX FIFO plus `OUT X/Y, 32`
//! executed via `SMx_INSTR` (`set x, N` only covers 0-31). The state
//! machine is stopped, re-armed and restarted around every transaction,
//! mirroring pico-sdk `cyw43_spi_transfer`; the CPU polls the FIFO status
//! bits instead of using DMA, and chip events will be polled off the shared
//! data line (SIO input) instead of the PIO IRQ.

mod chip;

use crate::sync::IrqSpinLock;

/// The control channel, handed to the LED task once bring-up (and the join)
/// has finished. The task takes ownership out of the lock, so the bus is not
/// shared with anything else yet.
static LINK: IrqSpinLock<Option<chip::Link>> = IrqSpinLock::new(None);

// Wi-Fi bus pins (see module comment).
const PIN_REG_ON: u32 = 23;
const PIN_DATA: u32 = 24;
const PIN_CS: u32 = 25;
const PIN_CLK: u32 = 29;

// SIO fast-GPIO window (RP2350). Only the SET/CLR families are needed:
// CS and REG_ON stay on plain SIO GPIO, the bus pins belong to PIO0.
const SIO_BASE: usize = 0xd000_0000;
const SIO_GPIO_IN: usize = 0x04;
const SIO_GPIO_OUT_SET: usize = 0x18;
const SIO_GPIO_OUT_CLR: usize = 0x20;
const SIO_GPIO_OE_SET: usize = 0x38;
const SIO_GPIO_OE_CLR: usize = 0x40;

/// IO_BANK0 function select values; matches board.rs (`FUNC_SIO`) plus the
/// PIO0 select (`GPIO_FUNC_PIO0`).
const IOFUNC_SIO: u32 = 5;
const IOFUNC_PIO0: u32 = 6;

// IO_BANK0 @ 0x4002_8000: per-pin status @ 8n, ctrl @ 8n + 4. Used by the
// bring-up probe to confirm the bus pins are still routed to PIO0.
const IO_BANK0_BASE: usize = 0x4002_8000;

// PADS_BANK0 @ 0x4003_8000: per-pin pad control @ 0x04 + 4n. Pull-up enable
// is bit 3, pull-down enable bit 2, schmitt trigger bit 1, fast slew bit 0,
// drive strength bits [5:4] (reset: pull-down on, isolation on).
const PADS_BANK0_BASE: usize = 0x4003_8000;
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
const PIO_GPIOBASE: usize = 0x168;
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
pub(super) const REG_BUS_TEST_RW: u32 = 0x18;
pub(super) const FEEDBEAD: u32 = 0xFEEDBEAD;
pub(super) const TEST_PATTERN: u32 = 0x12345678;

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
    let mut v = read32(addr) & !(PADS_PUE_BIT | PADS_PDE_BIT | PADS_SCHMITT_BIT | PADS_DRIVE_BITS | PADS_SLEW_BIT);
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
    write32(SIO_BASE + SIO_GPIO_OE_SET, (1 << PIN_CS) | (1 << PIN_REG_ON));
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
//    samples on the rising edge, so this is comfortably inside the chip's
//    timing at any rate; drop the divider later for speed.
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
    write32(a, (saved & !((0x1f << 5) | (0x7 << 26))) | (1 << 26) | (pin << 5));
    exec(if val { EXEC_SET_PINDIRS_OUT } else { EXEC_SET_PINDIRS_OFF });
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

/// Build a 32-bit gSPI command word (embassy `cmd_word`).
pub(super) fn cmd_word(write: bool, incr: bool, func: u32, addr: u32, len: u32) -> u32 {
    (write as u32) << 31
        | (incr as u32) << 30
        | (func & 0b11) << 28
        | (addr & 0x1_FFFF) << 11
        | (len & 0x7FF)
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

/// FUNC_BUS read of one word, returning the raw (unswapped) wire word.
///
/// Before the chip is switched to 32-bit mode there is no trailing status
/// word: the pico-sdk `read_reg_u32_swap` clocks out 32 bits and clocks in
/// exactly 32 back. (After the switch to `SPI_BUS_CONTROL` a status word
/// follows every read; the firmware-download path will need that form.)
fn bus_read_raw(addr: u32) -> u32 {
    let cmd = swap16(cmd_word(false, true, FUNC_BUS, addr, 4));
    xfer_setup(32, 32, cmd);
    let v = rx_word();
    cs_high();
    v
}

/// FUNC_BUS read with the pre-firmware 16-bit swap (embassy `read32_swapped`).
pub(super) fn read32_swapped(addr: u32) -> u32 {
    swap16(bus_read_raw(addr))
}

/// FUNC_BUS write with the pre-firmware 16-bit swap (embassy `write32_swapped`).
pub(super) fn write32_swapped(addr: u32, val: u32) {
    let cmd = swap16(cmd_word(true, true, FUNC_BUS, addr, 4));
    cmd_write(&[cmd, swap16(val)]);
}

/// Blind bring-up diagnostic for the PIO -> pad path: no scope needed, the
/// SIO input register sees the pad level regardless of which peripheral owns
/// the pin. A tiny program at IMEM[8] drives both bus lines high (`set pins`
/// for GP24 via the OUT group, the side-set value for GP29) and holds them
/// there in a self-loop; SM0 runs it and we read the levels back.
///
/// The test runs twice, once with the clock's pindirs bit cleared and once
/// set, because a PIO pin only drives when its pindirs bit is 1: with the
/// bit clear GP29 must read 0 (pulled down) while GP24 still reads 1, and
/// with the bit set both must read 1. That isolates a dead clock line -
/// the one thing that would make the chip ignore every transaction - from
/// everything else on the bus. Runs before `bus_reset`, chip unpowered, so
/// nothing else drives the lines.
fn pio_pin_test() {
    // Two tiny drive programs run through SM0, read back via the SIO input
    // register: one holds both bus lines high, one holds them low. Besides
    // the pindirs A/B, the low phase answers whether the data line can be
    // driven low at all - it reads high when idle, so a strong pull-up (or a
    // stuck line) would show up here as a failure to reach 0.
    //   IMEM[8]:  set pindirs,1 / set pins,1 side 1 / jmp self   (drive high)
    //   IMEM[12]: set pindirs,1 / set pins,0 side 0 / jmp self   (drive low)
    let progs: [(u32, [u16; 3]); 2] = [
        (8, [0xe081, 0xf001, 0x1009]),
        (12, [0xe081, 0xe000, 0x000d]),
    ];
    for &(base, prog) in &progs {
        for (i, &instr) in prog.iter().enumerate() {
            write32(PIO0_BASE + PIO_IMEM + (4 * (base + i as u32)) as usize, instr as u32);
        }
    }
    let mask = (1 << PIN_DATA) | (1 << PIN_CLK);
    // (clk pindir, program base, label)
    let cases: [(bool, u32, &str); 3] = [
        (false, 8, "hi, clk pindir off"),
        (true, 8, "hi, clk pindir on "),
        (true, 12, "lo               "),
    ];
    for &(pindir, base, name) in &cases {
        set_pindir(PIN_CLK, pindir);
        exec(base); // jmp <base>: run that drive program
        sm_start();
        delay_us(500);
        let v = read32(SIO_BASE + SIO_GPIO_IN) & mask;
        sm_stop();
        crate::println!(
            "canq: cyw43 pin test [{name}] GP24={} GP29={}",
            (v >> PIN_DATA) & 1,
            (v >> PIN_CLK) & 1,
        );
    }
    // Hand the data line back as a quiet input; the clock pindirs bit stays
    // set for the real transactions.
    set_pindir(PIN_DATA, false);
}

/// Sample the shared data line (a quiet input) 8 times, first sample in the
/// MSB. Used by the bring-up probe to see whether anything drives the line
/// when neither side is shifting.
fn line_level() -> u32 {
    let mut v = 0u32;
    for _ in 0..8 {
        v = (v << 1) | ((read32(SIO_BASE + SIO_GPIO_IN) >> PIN_DATA) & 1);
    }
    v
}

/// Bring-up probe for the parts the PIO pin test cannot see, all read back
/// through the SIO input register (it reflects the pad regardless of which
/// peripheral owns the pin), so no scope is needed: the shared data line is
/// sampled quiet with the chip unpowered, to see whether the pulldown holds
/// it low or something pulls it up, and its pad register is dumped so a wrong
/// pull configuration is visible.
///
/// REG_ON is deliberately not pulsed here: the reference driver powers the
/// chip up exactly once per reset, and a brief partial power-up can leave the
/// CYW43439 in a state its power-on reset does not recover from.
fn pin_probe() {
    // Sample the data line first, while the chip has never been powered this
    // boot, so the reading is not polluted by rail charge: the pulldown should
    // hold it low unless something pulls up.
    crate::println!(
        "canq: cyw43 probe data line, chip off = {:08b}",
        line_level()
    );
    // Dump the data line's pad register so a wrong pull configuration is
    // visible: PUE bit3, PDE bit2, IE bit6, OD bit7, ISO bit8.
    let pad = read32(PADS_BANK0_BASE + PADS_IO_BASE + 4 * PIN_DATA as usize);
    crate::println!(
        "canq: cyw43 probe GP24 pad = 0x{pad:08x} (PDE={} PUE={} IE={} OD={} ISO={})",
        (pad >> 2) & 1,
        (pad >> 3) & 1,
        (pad >> 6) & 1,
        (pad >> 7) & 1,
        (pad >> 8) & 1,
    );
}

/// Isolate "can the SM toggle a pin at all" from the transaction: run a
/// two-instruction loop that flips the side-set (clock) line every cycle and
/// sample it back. The static pin test only proved the line follows a held
/// level; this proves the state machine drives it dynamically.
fn pio_toggle_test() {
    // IMEM[16..17]: nop side 1 / jmp 16 side 0 -> the clock line toggles.
    write32(PIO0_BASE + PIO_IMEM + 4 * 16, 0xb042); // nop, side 1
    write32(PIO0_BASE + PIO_IMEM + 4 * 17, 0x0010); // jmp 16, side 0
    set_pindir(PIN_CLK, true);
    exec(16); // jmp 16 (encoding of `jmp N` is just N)
    sm_start();
    delay_us(10);
    let in_reg = SIO_BASE + SIO_GPIO_IN;
    let mut last = read32(in_reg);
    let mut edges = 0u32;
    for _ in 0..2000 {
        let v = read32(in_reg);
        edges += ((v ^ last) >> PIN_CLK) & 1;
        last = v;
    }
    sm_stop();
    crate::println!("canq: cyw43 probe toggle: CLK edges={edges} (want >50)");
}

/// Dump the SM0 configuration and the two bus pins' function selects so a
/// lost register write or a stray funcsel change is visible in the log.
fn sm_cfg_probe() {
    crate::println!(
        "canq: cyw43 probe cfg: clkdiv={:08x} execctrl={:08x} shiftctrl={:08x} pinctrl={:08x} gpiobase={:08x}",
        read32(PIO0_BASE + PIO_SM0_CLKDIV),
        read32(PIO0_BASE + PIO_SM0_EXECCTRL),
        read32(PIO0_BASE + PIO_SM0_SHIFTCTRL),
        read32(PIO0_BASE + PIO_SM0_PINCTRL),
        read32(PIO0_BASE + PIO_GPIOBASE),
    );
    let c24 = read32(IO_BANK0_BASE + 4 + 8 * PIN_DATA as usize);
    let c29 = read32(IO_BANK0_BASE + 4 + 8 * PIN_CLK as usize);
    crate::println!(
        "canq: cyw43 probe funcsel: GP24={} GP29={} (want 6 6)",
        c24 & 0x1f,
        c29 & 0x1f
    );
}

/// Wire-level transaction check. The gSPI clock is dropped to 120 kHz
/// (clkdiv 100) so the CPU can oversample both pads through SIO_GPIO_IN and
/// reconstruct the actual bits on the data line.
///
/// The transaction is 32 bits out and 32 bits in, so the record is small:
/// the first 32 rising edges carry command bits 31..0 (`rise` must equal the
/// word pushed), the next 32 rising edges are the 32 response bits sampled
/// by the program (`resp` must equal the first RX word). Run with a
/// distinctive pattern and with the real command, chip off (line driven only
/// by us) and after power-up (tells us whether the chip fights the line).
fn wire_probe(tag: &str, word: u32) {
    let saved_div = read32(PIO0_BASE + PIO_SM0_CLKDIV);
    write32(PIO0_BASE + PIO_SM0_CLKDIV, 100 << 16);

    cs_low();
    delay_us(50);
    let before = line_level();
    xfer_setup(32, 32, word);
    // Each bit is 16.7 us wide at this divider, so the sampling loop (a few
    // microseconds per iteration) sees every half period, unlike the 3 MHz
    // transaction where the loop aliases against the clock.
    let in_reg = SIO_BASE + SIO_GPIO_IN;
    let mut prev = read32(in_reg);
    let mut rises = 0u32;
    let mut falls = 0u32;
    let mut rise_bits = 0u32;
    let mut cmd_falls = 0u32;
    let mut resp = 0u32;
    for _ in 0..20_000 {
        let v = read32(in_reg);
        if ((v ^ prev) >> PIN_CLK) & 1 != 0 {
            let clk = (v >> PIN_CLK) & 1;
            let bit = (v >> PIN_DATA) & 1;
            if clk == 1 {
                if rises < 32 {
                    rise_bits = (rise_bits << 1) | bit;
                } else if rises < 64 {
                    // The program's `in pins,1 side 1` samples on the rising
                    // edge, so rises 32..63 are the response word.
                    resp = (resp << 1) | bit;
                }
                rises += 1;
            } else {
                if falls < 32 {
                    cmd_falls = (cmd_falls << 1) | bit;
                }
                falls += 1;
            }
        }
        prev = v;
    }
    let mut w0 = TIMEOUT_WORD;
    if read32(PIO0_BASE + PIO_FSTAT) & FSTAT_RXEMPTY_SM0 == 0 {
        w0 = read32(PIO0_BASE + PIO_RXF0);
    }
    cs_high();
    write32(PIO0_BASE + PIO_SM0_CLKDIV, saved_div);
    crate::println!(
        "canq: cyw43 probe wire[{tag}]: before={before:08b} word={word:08x} rises={rises} falls={falls} rise={rise_bits:08x} cmdfall={cmd_falls:08x} resp={resp:08x} rx0={w0:08x}"
    );
}

/// Unconditional write/readback probe: bypass the FEEDBEAD gate and check
/// whether the chip answers a REG_BUS_TEST_RW write at all. A correct
/// readback means the bus works and only the sentinel read is failing;
/// garbage here means the chip is not answering anything.
fn pattern_probe() {
    write32_swapped(REG_BUS_TEST_RW, TEST_PATTERN);
    let rb = read32_swapped(REG_BUS_TEST_RW);
    crate::println!(
        "canq: cyw43 probe pattern: REG_BUS_TEST_RW readback = 0x{rb:08x} (want 0x12345678)"
    );
}

/// Power-cycle the chip like the pico-sdk driver (`cyw43_spi_reset`): REG_ON
/// low for 20 ms, high for 250 ms while it boots. The delay loop is coarse at
/// 12 MHz, so the requested values are doubled to stay on the safe side.
fn bus_reset() {
    write32(SIO_BASE + SIO_GPIO_OUT_CLR, 1 << PIN_REG_ON);
    delay_us(40_000);
    write32(SIO_BASE + SIO_GPIO_OUT_SET, 1 << PIN_REG_ON);
    delay_us(500_000);
}

/// Poll REG_BUS_TEST_RO until the FEEDBEAD sentinel shows up. Spaced by a
/// short idle gap like the reference driver: the chip's gSPI slave needs
/// time between transactions while its boot ROM comes up. Bounded so a dead
/// bus reports instead of hanging; a run of timeout sentinels means the PIO
/// itself is not delivering RX words, so bail out early on that. Returns the
/// last value read on failure, and prints the first few raw wire words so a
/// "still booting" response is distinguishable from no answer at all.
fn poll_feedbead(max_tries: u32) -> Result<(), u32> {
    let mut last;
    let mut tries = 0u32;
    let mut misses = 0u32;
    loop {
        let raw = bus_read_raw(REG_BUS_TEST_RO);
        last = swap16(raw);
        if tries < 8 {
            crate::println!(
                "canq: cyw43 bus try[{tries}] raw=0x{raw:08x} val=0x{last:08x}"
            );
        }
        if last == FEEDBEAD {
            return Ok(());
        }
        tries += 1;
        if last == TIMEOUT_WORD {
            misses += 1;
        } else {
            misses = 0;
        }
        if tries > max_tries || misses >= 5 {
            return Err(last);
        }
        delay_us(500);
    }
}

/// First real hardware checkpoint: prove we can talk to the chip. Poll
/// REG_BUS_TEST_RO for the FEEDBEAD sentinel, then write/read back
/// REG_BUS_TEST_RW. If 3 MHz gets nothing, retry at 6 MHz (the fastest the
/// 12 MHz system clock allows) before giving up.
fn bus_test() -> bool {
    if let Err(last) = poll_feedbead(2_000) {
        crate::println!(
            "canq: cyw43 bus test: no FEEDBEAD at 3 MHz (last=0x{last:08x}), retrying at 6 MHz"
        );
        write32(PIO0_BASE + PIO_SM0_CLKDIV, 1 << 16);
        if let Err(last) = poll_feedbead(2_000) {
            crate::println!(
                "canq: cyw43 bus test FAIL: REG_BUS_TEST_RO=0x{last:08x} want 0xfeedbead"
            );
            write32(PIO0_BASE + PIO_SM0_CLKDIV, SM0_CLKDIV);
            return false;
        }
        crate::println!("canq: cyw43 bus test: FEEDBEAD at 6 MHz");
    }

    write32_swapped(REG_BUS_TEST_RW, TEST_PATTERN);
    let rb = read32_swapped(REG_BUS_TEST_RW);
    if rb != TEST_PATTERN {
        crate::println!(
            "canq: cyw43 bus test FAIL: REG_BUS_TEST_RW=0x{rb:08x} want 0x12345678"
        );
        return false;
    }
    true
}

/// Initialize the Wi-Fi subsystem: GPIO idle state + PIO bring-up, a blind
/// pin-level self-test, power-cycle the chip, then prove the gSPI bus works.
/// The bus test runs immediately after the power-up: the chip's boot ROM is
/// sensitive to being clocked below its rated rate before it has answered
/// once, so the slow wire probes are only run when the bus test fails.
/// Firmware download and the 802.11 join land in the following steps of
/// milestone 4.
pub fn init() {
    gpio_setup();
    pio_pin_test();
    pio_toggle_test();
    pin_probe();
    chip_powerup_pins();
    bus_reset();
    chip_bus_pins();
    crate::println!(
        "canq: cyw43 probe data line, chip on = {:08b}",
        line_level()
    );
    if bus_test() {
        crate::println!("canq: cyw43 gSPI bus test OK (FEEDBEAD + TEST_PATTERN)");
        if let Some(link) = chip::start() {
            *LINK.lock() = Some(link);
        }
        return;
    }
    crate::println!("canq: cyw43 bus test failed - Wi-Fi bring-up stopped");

    // Failure diagnostics only: configuration dump plus a slow wire-level
    // capture of one command and of the chip's answer.
    sm_cfg_probe();
    let cmd = swap16(cmd_word(false, true, FUNC_BUS, REG_BUS_TEST_RO, 4));
    wire_probe("on-cmd", cmd);
    pattern_probe();
}
/// One software-PWM period for the breathing LED. The CYW43439's WL_GPIO0 is
/// a plain digital output with no hardware PWM, so one period is two gpioout
/// ioctls: on for `duty_tenths`, off for the rest. The period is calibrated
/// from the measured ioctl latency (see `led_task`) and kept well above the
/// eye's flicker-fusion threshold, so the pulses read as brightness rather
/// than as a blinking LED.
fn led_pwm(link: &mut chip::Link, duty_tenths: u32, period_us: u32) {
    let on_us = duty_tenths * period_us / 10;
    let off_us = period_us - on_us;
    if on_us > 0 {
        link.gpio_fast(true);
        delay_us(on_us);
    }
    if off_us > 0 {
        link.gpio_fast(false);
        delay_us(off_us);
    }
}

/// Run above idle but below every boot test task, on the second hart: the
/// LED uses only spare CPU and cannot delay the kernel self-tests. It takes
/// over as soon as core 1 has nothing else to run.
const PRIO_LED: u8 = 1;

extern "C" fn led_task(_: usize) {
    let mut guard = LINK.lock();
    let mut link = guard.take();
    drop(guard);
    let Some(link) = link.as_mut() else {
        return;
    };

    // One ioctl round trip is the smallest meaningful PWM step. Measure it
    // once; the period is ten steps, with a 4 ms floor (~250 Hz).
    let t0 = crate::trap::rdtime();
    for i in 0..16 {
        link.gpio_fast(i % 2 == 0);
    }
    let edge_us = ((crate::trap::rdtime() - t0) / (16 * 12)) as u32;
    let period_us = if link.cc_gpio {
        (edge_us * 10).max(2_000)
    } else {
        (edge_us * 10).max(4_000)
    };
    let cycles = (100_000 / period_us).max(1);
    crate::println!(
        "canq: cyw43 led pwm: {edge_us} us/edge, {period_us} us period, credit={} direct={}",
        link.max_credit, link.cc_gpio
    );

    let mut level = 0u32;
    let mut dir_up = true;
    loop {
        // Hold each brightness level for roughly 100 ms.
        for _ in 0..cycles {
            led_pwm(link, level, period_us);
        }
        if dir_up {
            level += 1;
            if level >= 10 {
                dir_up = false;
            }
        } else {
            level -= 1;
            if level == 0 {
                dir_up = true;
                // Full breath cycle: drain pending WiFi F2 packets so the
                // firmware cannot back up while this task owns the bus.
                link.service();
            }
        }
    }
}

/// Spawn the LED breathing task; called from the platform boot after the
/// scheduler is up (bring-up itself runs much earlier).
pub fn spawn_led() {
    crate::sched::spawn_on(1, "wifi-led", led_task, 0, PRIO_LED);
}
