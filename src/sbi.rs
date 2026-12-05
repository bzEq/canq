//! Minimal SBI (OpenSBI) calls.

#[inline]
fn sbi_call(eid: usize, fid: usize, a0: usize, a1: usize, a2: usize) -> (usize, usize) {
    let mut r0 = a0;
    let mut r1 = a1;
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") eid,
            in("a6") fid,
            inout("a0") r0,
            inout("a1") r1,
            in("a2") a2,
            options(nostack),
        );
    }
    (r0, r1)
}

const EID_TIME: usize = 0x5449_4D45; // "TIME"
const EID_IPI: usize = 0x0073_5049; // "sPI"
const EID_HSM: usize = 0x0048_534D; // "HSM"

/// Program the next timer expiry (absolute `time` value).
///
/// SBI passes 64-bit arguments as a single register on RV64; on RV32 the
/// low half goes in a0 and the high half in a1 (SBI calling convention).
pub fn set_timer(time: u64) {
    #[cfg(target_arch = "riscv64")]
    let _ = sbi_call(EID_TIME, 0, time as usize, 0, 0);
    #[cfg(target_arch = "riscv32")]
    let _ = sbi_call(
        EID_TIME,
        0,
        (time as u32) as usize,
        ((time >> 32) as u32) as usize,
        0,
    );
}

/// Ask the platform to interrupt the harts named by `hart_mask` (base hart
/// id 0, then a bitmask). On QEMU/OpenSBI this is an SBI IPI ecall; on the
/// RP2350 there is no SBI, so it rings the SIO inter-core doorbell instead
/// (see board::ipi_send).
pub fn send_ipi(hart_mask: usize) {
    #[cfg(rp2350)]
    crate::board::ipi_send(hart_mask);
    #[cfg(not(rp2350))]
    {
        let _ = sbi_call(EID_IPI, 0, hart_mask, 0, 0);
    }
}


/// Start a stopped hart at `start_addr` with a0 = hartid.
pub fn hart_start(hartid: usize, start_addr: usize, opaque: usize) -> usize {
    let (err, _) = sbi_call(EID_HSM, 0, hartid, start_addr, opaque);
    err
}
