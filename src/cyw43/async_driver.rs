//! Async CYW43439 driver built on the upstream `cyw43` crate.
//!
//! The parent module owns the RP2350 gSPI PIO engine, pin muxing and timing.
//! This module only adapts that engine to [`cyw43_driver::SpiBusCyw43`], owns
//! the static driver state, and runs the firmware download, WPA2 join and LED
//! tasks on canq's priority executor.

use core::cell::UnsafeCell;
use core::convert::Infallible;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use cyw43_driver::{Aligned, Control, JoinAuth, JoinOptions, PowerManagementMode, SpiBusCyw43, A4};
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::Timer;
use embedded_hal::digital::{ErrorType, OutputPin};

use crate::exec::AsyncTask;
use crate::sched::PRIO_HIGH;

const PIN_REG_ON: u32 = super::PIN_REG_ON;
const SIO_BASE: usize = super::SIO_BASE;
const SIO_GPIO_OUT_SET: usize = super::SIO_GPIO_OUT_SET;
const SIO_GPIO_OUT_CLR: usize = super::SIO_GPIO_OUT_CLR;

/// REG_ON is a plain SIO output; the driver power-cycles the chip through
/// `embedded-hal`'s `OutputPin`.
struct RegOn;

impl ErrorType for RegOn {
    type Error = Infallible;
}

impl OutputPin for RegOn {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        // The CYW43439 samples its interface configuration while REG_ON
        // rises; hold DATA low on SIO during the low period, as pico-sdk's
        // cyw43_spi_reset does.
        super::chip_powerup_pins();
        BUS_PINS_PIO.store(false, Ordering::Release);
        super::write32(SIO_BASE + SIO_GPIO_OUT_CLR, 1 << PIN_REG_ON);
        // The upstream driver adds another 20 ms; match pico-sdk's 40 ms
        // low period for the chip's power-on reset.
        super::delay_us(20_000);
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), Self::Error> {
        super::write32(SIO_BASE + SIO_GPIO_OUT_SET, 1 << PIN_REG_ON);
        // Leave DATA/CLK on SIO until the first transaction. Hold the
        // configuration window for the full 500 ms power-up delay used by
        // the pico-sdk path, before the boot ROM sees its first clock.
        super::delay_us(500_000);
        Ok(())
    }
}

static BUS_PINS_PIO: AtomicBool = AtomicBool::new(false);

#[inline]
fn ensure_bus_pins() {
    if !BUS_PINS_PIO.swap(true, Ordering::AcqRel) {
        super::chip_bus_pins();
    }
}

/// GP24 level-high event from the CYW43 host-wake line. The handler disables
/// the level source until `wait_for_event` re-arms it, then latches one wake
/// for the runner.
static EVENT: Signal<CriticalSectionRawMutex, ()> = Signal::new();
static EVENT_IRQS: AtomicU32 = AtomicU32::new(0);
static WIFI_JOINED: AtomicBool = AtomicBool::new(false);

fn event_irq_handler() {
    if super::event_irq_pending() {
        super::event_irq_disable();
        EVENT_IRQS.fetch_add(1, Ordering::Relaxed);
        EVENT.signal(());
    }
}

/// True once the chip's boot ROM has answered FEEDBEAD. Before that the
/// reference driver leaves a gap between transactions; the upstream bus-init
/// loop polls without one, so the adapter adds the gap itself.
static BUS_BOOTED: AtomicBool = AtomicBool::new(false);
static BOOT_TRIES: AtomicU32 = AtomicU32::new(0);

const FEEDBEAD_RAW: u32 = 0xbead_feed;
const FEEDBEAD_SWAPPED: u32 = 0xfeed_bead;

/// The upstream bus-init loop polls `REG_BUS_TEST_RO` without a gap. Keep
/// that loop observable and bounded so a dead bus prints diagnostics instead
/// of silently starving the HIGH executor forever.
fn is_boot_probe(cmd: u32) -> bool {
    let cmd = super::swap16(cmd);
    (cmd >> 28) & 0b11 == super::FUNC_BUS && (cmd >> 11) & 0x1_ffff == super::REG_BUS_TEST_RO
}

/// Raw gSPI adapter. A transaction is synchronous at the PIO FIFO level,
/// but completing immediately is a valid async bus implementation and keeps
/// the driver's protocol state machine unchanged.
struct PioSpi;

impl SpiBusCyw43 for PioSpi {
    async fn cmd_write(&mut self, write: &[u32]) -> u32 {
        ensure_bus_pins();
        let status = super::cmd_write(write);
        if !BUS_BOOTED.load(Ordering::Acquire) {
            super::delay_us(500);
        }
        status
    }

    async fn cmd_read(&mut self, write: u32, read: &mut [u32]) -> u32 {
        ensure_bus_pins();
        let boot_probe = !BUS_BOOTED.load(Ordering::Acquire) && is_boot_probe(write);
        let status = super::cmd_read(write, read);
        if !BUS_BOOTED.load(Ordering::Acquire) {
            if read
                .iter()
                .any(|&word| word == FEEDBEAD_RAW || word == FEEDBEAD_SWAPPED)
            {
                BUS_BOOTED.store(true, Ordering::Release);
            } else {
                if boot_probe {
                    let n = BOOT_TRIES.fetch_add(1, Ordering::Relaxed) + 1;
                    let raw = read.first().copied().unwrap_or(0);
                    if n <= 8 || n % 8 == 0 {
                        crate::println!("canq: cyw43 boot probe {n}: raw=0x{raw:08x}");
                    }
                    if n >= 64 {
                        panic!("cyw43: FEEDBEAD never appeared (last=0x{raw:08x})");
                    }
                }
                super::delay_us(500);
            }
        }
        status
    }

    async fn wait_for_event(&mut self) {
        // GP24 is both the shared data line and the chip's level-high host
        // wake. Re-arm the GPIO source and wait for the IRQ, but keep a
        // one-tick timeout as a safety net: a level source can be missed
        // while the driver is between polls, and join/CLM must still make
        // progress if that happens.
        super::event_irq_enable();
        match select(EVENT.wait(), Timer::after_millis(10)).await {
            Either::First(()) | Either::Second(()) => {}
        }
        super::event_irq_disable();
    }
}

static FIRMWARE: &Aligned<A4, [u8]> = &Aligned(*include_bytes!("firmware/43439A0.bin"));
static CLM: &[u8] = include_bytes!("firmware/43439A0_clm.bin");

static NVRAM: &Aligned<A4, [u8]> = &Aligned(*b"NVRAMRev=$Rev$\0manfid=0x2d0\0prodid=0x0727\0vendid=0x14e4\0devid=0x43e2\0boardtype=0x0887\0boardrev=0x1100\0boardnum=22\0macaddr=00:A0:50:b5:59:5e\0sromrev=11\0boardflags=0x00404001\0boardflags3=0x04000000\0xtalfreq=37400\0nocrc=1\0ag0=255\0aa2g=1\0ccode=ALL\0pa0itssit=0x20\0extpagain2g=0\0pa2ga0=-168,6649,-778\0AvVmid_c0=0x0,0xc8\0cckpwroffset0=5\0maxp2ga0=84\0txpwrbckof=6\0cckbw202gpo=0\0legofdmbw202gpo=0x66111111\0mcsbw202gpo=0x77711111\0propbw202gpo=0xdd\0ofdmdigfilttype=18\0ofdmdigfilttypebe=18\0papdmode=1\0papdvalidtest=1\0pacalidx2g=45\0papdepsoffset=-30\0papdendidx=58\0ltecxmux=0\0ltecxpadnum=0x0102\0ltecxfnsel=0x44\0ltecxgcigpio=0x01\0il0macaddr=00:90:4c:c5:12:38\0wl0id=0x431b\0deadman_to=0xffffffff\0muxenab=0x100\0spurconfig=0x3\0glitch_based_crsmin=1\0btc_mode=1\0\0\0\0\0");

/// Driver state is only touched by the CYW43 tasks on the HIGH executor;
/// the wrapper makes the static storage usable without pretending the
/// channel's internal `NoopRawMutex` is cross-core safe.
struct StateCell(UnsafeCell<cyw43_driver::State>);

// SAFETY: all access is serialized by the HIGH-band executor (the init,
// runner and LED futures never run concurrently on different harts).
unsafe impl Sync for StateCell {}

static STATE: StateCell = StateCell(UnsafeCell::new(cyw43_driver::State::new()));
static STARTED: AtomicBool = AtomicBool::new(false);

// `cyw43::new` embeds the bus and the state machine; `Runner::run` adds its
// 512-byte SDU buffer. These bounds are deliberately generous and checked by
// `AsyncTask::spawn` at boot.
static INIT_TASK: AsyncTask<4096> = AsyncTask::new();
static RUNNER_TASK: AsyncTask<4608> = AsyncTask::new();
static LED_TASK: AsyncTask<512> = AsyncTask::new();

const WIFI_CONF: &str = include_str!(concat!(env!("OUT_DIR"), "/wifi.conf"));

fn credentials() -> Option<(&'static str, &'static str)> {
    let mut ssid = None;
    let mut pass = None;
    for line in WIFI_CONF.lines() {
        if let Some(value) = line.strip_prefix("ssid=") {
            ssid = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("pass=") {
            pass = Some(value.trim());
        }
    }
    match (ssid, pass) {
        (Some(ssid), Some(pass))
            if !ssid.is_empty() && !pass.is_empty() && pass != "REPLACE_ME" =>
        {
            Some((ssid, pass))
        }
        _ => None,
    }
}

/// SSID, join state and event-IRQ count for the `wifi` shell command.
pub fn status() -> (Option<&'static str>, bool, u32) {
    (
        credentials().map(|(ssid, _)| ssid),
        WIFI_JOINED.load(Ordering::Acquire),
        EVENT_IRQS.load(Ordering::Relaxed),
    )
}

/// Set up the PIO bus and queue the async firmware/join task. Called once
/// during platform boot, after `exec::init()` and before the scheduler runs.
pub fn start() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    super::gpio_setup();
    super::event_irq_configure();
    crate::irq::register(super::IO_IRQ_BANK0, event_irq_handler).expect("cyw43: register GPIO IRQ");
    crate::irq::enable(super::IO_IRQ_BANK0);
    INIT_TASK
        .spawn(init_task(), PRIO_HIGH)
        .expect("cyw43: spawn async init");
}

async fn init_task() {
    // SAFETY: `start` is called once and this future is the only writer of
    // the driver state until `cyw43::new` hands out the handles below.
    let state = unsafe { &mut *STATE.0.get() };

    crate::println!(
        "canq: cyw43 async bus init (state {} bytes)",
        core::mem::size_of::<cyw43_driver::State>()
    );
    let (device, mut control, runner) =
        cyw43_driver::new(state, RegOn, PioSpi, FIRMWARE, NVRAM).await;

    RUNNER_TASK
        .spawn(
            async move {
                runner.run().await;
            },
            PRIO_HIGH,
        )
        .expect("cyw43: spawn runner");
    crate::println!("canq: cyw43 async firmware running");

    // The packet device shares the CYW43 channel's single-threaded state, so
    // the net runner lives on the same HIGH executor.
    crate::net::start(device);

    control.init(CLM).await;
    control
        .set_power_management(PowerManagementMode::None)
        .await;
    crate::println!("canq: cyw43 async control ready");

    if let Some((ssid, pass)) = credentials() {
        let mut options = JoinOptions::new(pass.as_bytes());
        options.auth = JoinAuth::Wpa2;
        for attempt in 1..=3 {
            crate::println!("canq: cyw43 async join '{ssid}' attempt {attempt}/3");
            match control.join(ssid, options.clone()).await {
                Ok(()) => {
                    WIFI_JOINED.store(true, Ordering::Release);
                    crate::println!("canq: cyw43 async joined '{ssid}'");
                    break;
                }
                Err(err) => {
                    crate::println!("canq: cyw43 async join failed: {err:?}");
                    Timer::after_millis(1000).await;
                }
            }
        }
    } else {
        crate::println!("canq: wifi.conf not configured - skipping WPA2 join");
    }
    crate::println!(
        "canq: cyw43 event irqs={}",
        EVENT_IRQS.load(Ordering::Relaxed)
    );

    // Control and runner share `NoopRawMutex`-protected channel state, so
    // they must stay in the same cooperative priority band.
    LED_TASK
        .spawn(led_task(control), PRIO_HIGH)
        .expect("cyw43: spawn LED");
}

async fn led_task(mut control: Control<'static>) {
    crate::println!("canq: cyw43 async LED blink");
    let mut on = false;
    loop {
        control.gpio_set(0, on).await;
        on = !on;
        Timer::after_millis(500).await;
    }
}
