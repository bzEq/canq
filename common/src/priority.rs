//! Shared scheduler priority levels and PI chain bound.
//!
//! Higher values run first.  The root RISC-V scheduler calls the middle band
//! `PRIO_MED`; the x86_64 scheduler calls the same value `PRIO_NORMAL`.
//! Keeping both names here lets the ports converge without a flag day.

/// Idle contexts and the lowest background work.
pub const PRIO_IDLE: u8 = 0;
/// Low-priority background work.
pub const PRIO_LOW: u8 = 8;
/// Normal task band (RISC-V name).
pub const PRIO_MED: u8 = 16;
/// Normal task band (x86_64 name).
pub const PRIO_NORMAL: u8 = 16;
/// High-priority kernel work and temporary PI boosts.
pub const PRIO_HIGH: u8 = 24;
/// Highest representable priority.
pub const PRIO_MAX: u8 = 31;

/// Bound for PI donation walks.  Both kernels use this to break ownership
/// cycles while still covering ordinary nested-lock chains.
/// Maximum live task count used by the RISC-V PI chain walk.  The x86_64
/// port uses an explicit visited set instead of this fixed depth.
pub const MAX_PI_CHAIN: usize = 256;

/// Clamp a priority into the representable range.
#[inline]
pub const fn clamp(prio: u8) -> u8 {
    if prio > PRIO_MAX {
        PRIO_MAX
    } else {
        prio
    }
}
