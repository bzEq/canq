//! The shared boot-stage contract.
//!
//! Firmware handoff, page-table construction and device probing are
//! architecture-specific, but both ports must enter the same phases in the
//! same order:
//!
//! ```text
//! early -> memory -> paging -> irq -> smp -> devices -> scheduler
//! ```
//!
//! Each architecture implements [`BootOps`] with these phase callbacks; the
//! shared [`run`] function owns the sequence.  Secondary CPUs started during
//! `smp` must not run user tasks until `devices` has finished, so device
//! discovery stays single-threaded on the boot CPU.

/// Boot-stage ids.  The numeric values are part of the trace ABI.
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootStage {
    /// Console, boot protocol, command line and platform discovery.
    Early = 1,
    /// Physical frame allocator and initrd/DTB reservations.
    Memory = 2,
    /// Kernel page tables built, installed and verified.
    Paging = 3,
    /// Trap vectors, interrupt controller and local IRQ routing.
    Irq = 4,
    /// Disks, input, display and other hotplug-style devices.
    Devices = 5,
    /// Secondary CPUs started and parked in their boot barrier.
    Smp = 6,
    /// First runnable task or userspace image starts.
    Scheduler = 7,
}

impl BootStage {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Early => "early",
            Self::Memory => "memory",
            Self::Paging => "paging",
            Self::Irq => "irq",
            Self::Smp => "smp",
            Self::Devices => "devices",
            Self::Scheduler => "scheduler",
        }
    }
}

/// The canonical order executed by [`run`].
pub const STAGES: [BootStage; 7] = [
    BootStage::Early,
    BootStage::Memory,
    BootStage::Paging,
    BootStage::Irq,
    BootStage::Smp,
    BootStage::Devices,
    BootStage::Scheduler,
];

/// Portable subset of the firmware handoff used by shared boot checks and
/// diagnostics.  Architecture-specific boot records stay in each kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootInfo {
    pub arch: &'static str,
    pub boot_cpu: usize,
    pub cpu_count: usize,
    /// Physical range of an optional initramfs, `base..end`.
    pub initrd: Option<(u64, u64)>,
}

impl BootInfo {
    pub const fn new(arch: &'static str, boot_cpu: usize, cpu_count: usize) -> Self {
        Self {
            arch,
            boot_cpu,
            cpu_count,
            initrd: None,
        }
    }

    pub const fn with_initrd(mut self, base: u64, size: u64) -> Self {
        if size == 0 {
            self.initrd = None;
        } else {
            self.initrd = Some((base, base.saturating_add(size)));
        }
        self
    }

    /// Check the invariants every architecture must satisfy before the
    /// scheduler starts.
    pub fn validate(&self) -> Result<(), BootError> {
        if self.cpu_count == 0 {
            return Err(BootError::NoCpus);
        }
        if self.boot_cpu >= self.cpu_count {
            return Err(BootError::BadBootCpu);
        }
        if let Some((base, end)) = self.initrd {
            if base >= end {
                return Err(BootError::BadInitrd);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootError {
    NoCpus,
    BadBootCpu,
    BadInitrd,
}

/// Architecture implementation of the boot phases.
///
/// Implementations must not start running user tasks before `scheduler`;
/// `devices` is the last phase that may rely on device discovery being
/// single-threaded on the boot CPU.
pub trait BootOps {
    fn info(&self) -> BootInfo;

    fn early(&mut self) {}
    fn memory(&mut self) {}
    fn paging(&mut self) {}
    fn irq(&mut self) {}
    fn smp(&mut self) {}
    fn devices(&mut self) {}

    /// Enter the scheduler or first userspace image and never return.
    fn scheduler(&mut self) -> !;
}

/// Run the canonical boot sequence.
///
/// `early` discovers the firmware handoff first; `info` is validated after
/// that phase because x86 learns the CPU count and initramfs from Limine
/// there.
pub fn run<B: BootOps>(boot: &mut B) -> ! {
    boot.early();
    let info = boot.info();
    assert!(
        info.validate().is_ok(),
        "invalid shared boot info: {info:?}"
    );
    boot.memory();
    boot.paging();
    boot.irq();
    boot.smp();
    boot.devices();
    boot.scheduler()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_ids_match_the_trace_abi() {
        assert_eq!(BootStage::Early as u16, 1);
        assert_eq!(BootStage::Memory as u16, 2);
        assert_eq!(BootStage::Paging as u16, 3);
        assert_eq!(BootStage::Irq as u16, 4);
        assert_eq!(BootStage::Devices as u16, 5);
        assert_eq!(BootStage::Smp as u16, 6);
        assert_eq!(BootStage::Scheduler as u16, 7);
    }

    #[test]
    fn boot_info_validates_cpu_and_initrd() {
        assert_eq!(BootInfo::new("test", 0, 1).validate(), Ok(()));
        assert_eq!(
            BootInfo::new("test", 0, 0).validate(),
            Err(BootError::NoCpus)
        );
        assert_eq!(
            BootInfo::new("test", 2, 2).validate(),
            Err(BootError::BadBootCpu)
        );
        let info = BootInfo::new("test", 0, 2).with_initrd(0x1000, 0x100);
        assert_eq!(info.initrd, Some((0x1000, 0x1100)));
        assert_eq!(info.validate(), Ok(()));
        assert_eq!(
            BootInfo {
                initrd: Some((0x2000, 0x1000)),
                ..info
            }
            .validate(),
            Err(BootError::BadInitrd)
        );
        assert_eq!(
            BootInfo::new("test", 0, 2).with_initrd(0x1000, 0).initrd,
            None
        );
    }

    #[test]
    fn labels_follow_the_sequence() {
        let labels: [&str; 7] = STAGES.map(BootStage::label);
        assert_eq!(
            labels,
            [
                "early",
                "memory",
                "paging",
                "irq",
                "smp",
                "devices",
                "scheduler"
            ]
        );
    }
}
