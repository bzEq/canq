//! Shared `timerfd` state machine.
//!
//! Time bases and wakeups stay with each kernel; arming, disarming, reading
//! expirations and periodic advancement use the same arithmetic here.  All
//! times are nanoseconds.

use crate::poll::POLLIN;
use crate::syscall::{Errno, EAGAIN, EINVAL};

pub const TFD_TIMER_ABSTIME: u32 = 1;
pub const TFD_TIMER_CANCEL_ON_SET: u32 = 2;
pub const TFD_TIMER_ALLOWED_FLAGS: u32 = TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerFd {
    interval_ns: u64,
    next_ns: u64,
    armed: bool,
    /// Whether the periodic timer hook already observed this expiry.
    notified: bool,
}

impl TimerFd {
    pub const EMPTY: Self = Self {
        interval_ns: 0,
        next_ns: 0,
        armed: false,
        notified: false,
    };

    pub const fn new() -> Self {
        Self::EMPTY
    }

    pub const fn interval_ns(&self) -> u64 {
        self.interval_ns
    }

    pub const fn armed(&self) -> bool {
        self.armed
    }

    pub const fn ready(&self, now_ns: u64) -> bool {
        self.armed && now_ns >= self.next_ns
    }

    /// Return `(interval_ns, remaining_ns)`; a disarmed timer has zero
    /// remaining time.
    pub fn gettime(&self, now_ns: u64) -> (u64, u64) {
        let remaining = if self.armed {
            self.next_ns.saturating_sub(now_ns)
        } else {
            0
        };
        (self.interval_ns, remaining)
    }

    /// Arm or disarm the timer and return the previous `(interval, remaining)`.
    /// A zero `value_ns` disarms it.
    pub fn settime(
        &mut self,
        flags: u32,
        interval_ns: u64,
        value_ns: u64,
        now_ns: u64,
    ) -> (u64, u64) {
        let old = self.gettime(now_ns);
        self.interval_ns = interval_ns;
        if value_ns == 0 {
            self.armed = false;
            self.next_ns = 0;
        } else {
            self.armed = true;
            self.next_ns = if flags & TFD_TIMER_ABSTIME != 0 {
                value_ns
            } else {
                now_ns.saturating_add(value_ns)
            };
        }
        self.notified = false;
        old
    }

    fn read_count(&mut self, now_ns: u64) -> Result<u64, Errno> {
        if !self.armed || now_ns < self.next_ns {
            return Err(EAGAIN);
        }
        self.notified = false;
        if self.interval_ns == 0 {
            self.armed = false;
            self.next_ns = 0;
            Ok(1)
        } else {
            let elapsed = now_ns - self.next_ns;
            let count = elapsed / self.interval_ns + 1;
            self.next_ns = self
                .next_ns
                .saturating_add(count.saturating_mul(self.interval_ns));
            Ok(count)
        }
    }

    pub fn read_value(&mut self, now_ns: u64) -> Result<u64, Errno> {
        self.read_count(now_ns)
    }

    pub fn read_bytes(&mut self, now_ns: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        if dst.len() < 8 {
            return Err(EINVAL);
        }
        let count = self.read_count(now_ns)?;
        dst[..8].copy_from_slice(&count.to_ne_bytes());
        Ok(8)
    }

    pub fn poll_events(&self, now_ns: u64, requested: u16) -> u16 {
        if requested & POLLIN != 0 && self.ready(now_ns) {
            POLLIN
        } else {
            0
        }
    }

    /// Periodic timer hook: report true once per expiry so the caller can
    /// wake blocked pollers.
    pub fn tick(&mut self, now_ns: u64) -> bool {
        if self.armed && !self.notified && now_ns >= self.next_ns {
            self.notified = true;
            true
        } else {
            false
        }
    }
}

impl Default for TimerFd {
    fn default() -> Self {
        Self::new()
    }
}

/// Decode a native `struct itimerspec` into `(interval_ns, value_ns)`.
pub fn decode_itimerspec(raw: &[u8; 32]) -> Result<(u64, u64), Errno> {
    let interval_sec = i64::from_ne_bytes(raw[0..8].try_into().unwrap());
    let interval_nsec = i64::from_ne_bytes(raw[8..16].try_into().unwrap());
    let value_sec = i64::from_ne_bytes(raw[16..24].try_into().unwrap());
    let value_nsec = i64::from_ne_bytes(raw[24..32].try_into().unwrap());
    if interval_sec < 0
        || interval_nsec < 0
        || interval_nsec >= 1_000_000_000
        || value_sec < 0
        || value_nsec < 0
        || value_nsec >= 1_000_000_000
    {
        return Err(EINVAL);
    }
    let interval = (interval_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(interval_nsec as u64);
    let value = (value_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(value_nsec as u64);
    Ok((interval, value))
}

/// Encode `(interval_ns, value_ns)` as a native `struct itimerspec`.
pub fn encode_itimerspec(interval_ns: u64, value_ns: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&((interval_ns / 1_000_000_000) as i64).to_ne_bytes());
    out[8..16].copy_from_slice(&((interval_ns % 1_000_000_000) as i64).to_ne_bytes());
    out[16..24].copy_from_slice(&((value_ns / 1_000_000_000) as i64).to_ne_bytes());
    out[24..32].copy_from_slice(&((value_ns % 1_000_000_000) as i64).to_ne_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_arms_expires_and_disarms() {
        let mut timer = TimerFd::new();
        assert_eq!(timer.gettime(100), (0, 0));
        assert_eq!(timer.read_value(100), Err(EAGAIN));

        let old = timer.settime(0, 0, 50, 100);
        assert_eq!(old, (0, 0));
        assert!(timer.armed());
        assert!(!timer.ready(149));
        assert!(timer.ready(150));
        assert_eq!(timer.gettime(120), (0, 30));
        assert_eq!(timer.read_value(150), Ok(1));
        assert!(!timer.armed());
        assert_eq!(timer.read_value(151), Err(EAGAIN));

        timer.settime(TFD_TIMER_ABSTIME, 0, 1000, 100);
        assert_eq!(timer.gettime(999), (0, 1));
        let old = timer.settime(0, 0, 0, 1000);
        assert_eq!(old, (0, 0));
        assert!(!timer.armed());
    }

    #[test]
    fn periodic_timer_reports_batches_and_backpressure() {
        let mut timer = TimerFd::new();
        timer.settime(0, 100, 100, 0);
        assert_eq!(timer.read_value(99), Err(EAGAIN));
        assert_eq!(timer.read_value(350), Ok(3));
        assert_eq!(timer.gettime(350), (100, 50));
        assert_eq!(timer.read_value(399), Err(EAGAIN));
        assert_eq!(timer.read_value(450), Ok(1));

        let mut raw = [0u8; 8];
        timer.settime(0, 0, 10, 1000);
        assert_eq!(timer.read_bytes(1010, &mut raw), Ok(8));
        assert_eq!(u64::from_ne_bytes(raw), 1);
        let mut short = [0u8; 4];
        assert_eq!(timer.read_bytes(1010, &mut short), Err(EINVAL));
    }

    #[test]
    fn itimerspec_encoding_round_trips() {
        let raw = encode_itimerspec(2_500_000_000, 750_000_000);
        assert_eq!(decode_itimerspec(&raw), Ok((2_500_000_000, 750_000_000)));
        let mut bad = raw;
        bad[8..16].copy_from_slice(&1_000_000_000i64.to_ne_bytes());
        assert_eq!(decode_itimerspec(&bad), Err(EINVAL));
        bad = raw;
        bad[16..24].copy_from_slice(&(-1i64).to_ne_bytes());
        assert_eq!(decode_itimerspec(&bad), Err(EINVAL));
    }

    #[test]
    fn tick_reports_each_expiry_once() {
        let mut timer = TimerFd::new();
        assert!(!timer.tick(0));
        timer.settime(0, 10, 5, 100);
        assert!(!timer.tick(104));
        assert!(timer.tick(105));
        assert!(!timer.tick(106));
        timer.settime(0, 10, 5, 200);
        assert!(timer.tick(206));
        assert_eq!(timer.poll_events(206, POLLIN | 0x4), POLLIN);
        assert_eq!(timer.read_value(206), Ok(1));
        assert!(!timer.ready(206));
    }
}
