//! Architecture-independent Linux signal policy.
//!
//! The kernels keep their own task/process state, but the signal numbering,
//! default actions, unblockable mask and wire encodings are shared so the two
//! ports cannot drift apart.  RISC-V uses 32-bit masks and x86_64 uses 64-bit
//! masks; callers narrow or widen at the boundary.

pub const SIGINT: u32 = 2;
pub const SIGQUIT: u32 = 3;
pub const SIGKILL: u32 = 9;
pub const SIGUSR1: u32 = 10;
pub const SIGSEGV: u32 = 11;
pub const SIGUSR2: u32 = 12;
pub const SIGPIPE: u32 = 13;
pub const SIGCHLD: u32 = 17;
pub const SIGCONT: u32 = 18;
pub const SIGSTOP: u32 = 19;
pub const SIGTSTP: u32 = 20;
pub const SIGTTIN: u32 = 21;
pub const SIGTTOU: u32 = 22;
pub const SIGURG: u32 = 23;
pub const SIGWINCH: u32 = 28;

/// `si_code` for signals queued by `kill` or `raise`.
pub const SI_USER: i32 = 0;

/// Linux `signalfd_siginfo` record size, common to every architecture.
pub const SIGNALFD_SIGINFO_SIZE: usize = 128;

/// `(status >> 8) & 0xff` marker used by wait4 for a stopped child.
pub const WAIT_STOPPED: u32 = 0x7f;
/// Raw wait4 status for a continued child.
pub const WAIT_CONTINUED: u32 = 0xffff;

/// What the kernel does when a signal has the default disposition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultAction {
    Ignore,
    Terminate,
    Stop,
    Continue,
}

/// Linux default disposition for `sig` (1..=64).
pub const fn default_action(sig: u32) -> DefaultAction {
    match sig {
        SIGCHLD | SIGURG | SIGWINCH => DefaultAction::Ignore,
        SIGCONT => DefaultAction::Continue,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => DefaultAction::Stop,
        _ => DefaultAction::Terminate,
    }
}

/// Single-signal mask bit.  `sig` must be in 1..=64.
pub const fn bit(sig: u32) -> u64 {
    1u64 << (sig - 1)
}

/// Signals that cannot be blocked or ignored.
pub const fn unblockable() -> u64 {
    bit(SIGKILL) | bit(SIGSTOP)
}

/// Remove SIGKILL/SIGSTOP from a process signal mask.
pub const fn sanitize_block_mask(mask: u64) -> u64 {
    mask & !unblockable()
}

/// Remove SIGKILL/SIGSTOP from a signalfd mask.
pub const fn signalfd_mask(mask: u64) -> u64 {
    mask & !unblockable()
}

/// Mask of the signals that stop a process under their default disposition.
pub const fn stop_mask() -> u64 {
    bit(SIGSTOP) | bit(SIGTSTP) | bit(SIGTTIN) | bit(SIGTTOU)
}

/// True when `sig` stops a process under its default disposition.
pub const fn is_stop_signal(sig: u32) -> bool {
    matches!(sig, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU)
}

/// Encode the 128-byte `signalfd_siginfo` record for `sig`.
pub fn encode_signalfd_siginfo(sig: u32, pid: u32, uid: u32) -> [u8; SIGNALFD_SIGINFO_SIZE] {
    let mut info = [0u8; SIGNALFD_SIGINFO_SIZE];
    info[0..4].copy_from_slice(&sig.to_ne_bytes());
    info[4..8].copy_from_slice(&0i32.to_ne_bytes()); // ssi_errno
    info[8..12].copy_from_slice(&SI_USER.to_ne_bytes());
    info[12..16].copy_from_slice(&pid.to_ne_bytes());
    info[16..20].copy_from_slice(&uid.to_ne_bytes());
    info
}

/// Raw wait4 status for a child stopped by `sig`.
pub const fn stopped_status(sig: u32) -> u32 {
    ((sig & 0xff) << 8) | WAIT_STOPPED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_actions_match_linux() {
        assert_eq!(default_action(SIGCHLD), DefaultAction::Ignore);
        assert_eq!(default_action(SIGURG), DefaultAction::Ignore);
        assert_eq!(default_action(SIGWINCH), DefaultAction::Ignore);
        assert_eq!(default_action(SIGCONT), DefaultAction::Continue);
        for sig in [SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU] {
            assert_eq!(default_action(sig), DefaultAction::Stop);
            assert!(stop_mask() & bit(sig) != 0);
            assert!(is_stop_signal(sig));
        }
        assert_eq!(default_action(SIGKILL), DefaultAction::Terminate);
        assert_eq!(default_action(SIGINT), DefaultAction::Terminate);
    }

    #[test]
    fn kill_and_stop_stay_unblockable() {
        let mask = bit(SIGKILL) | bit(SIGSTOP) | bit(SIGINT) | bit(64);
        assert_eq!(sanitize_block_mask(mask), bit(SIGINT) | bit(64));
        assert_eq!(signalfd_mask(mask), bit(SIGINT) | bit(64));
        assert_eq!(unblockable(), bit(SIGKILL) | bit(SIGSTOP));
        assert_eq!(bit(1), 1);
        assert_eq!(bit(64), 1u64 << 63);
    }

    #[test]
    fn signalfd_record_has_linux_layout() {
        let info = encode_signalfd_siginfo(SIGUSR2, 7, 0);
        assert_eq!(info.len(), 128);
        assert_eq!(u32::from_ne_bytes(info[0..4].try_into().unwrap()), SIGUSR2);
        assert_eq!(i32::from_ne_bytes(info[4..8].try_into().unwrap()), 0);
        assert_eq!(i32::from_ne_bytes(info[8..12].try_into().unwrap()), SI_USER);
        assert_eq!(u32::from_ne_bytes(info[12..16].try_into().unwrap()), 7);
        assert!(info[20..].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn wait_statuses_match_linux() {
        assert_eq!(stopped_status(SIGSTOP), 0x137f);
        assert_eq!(stopped_status(SIGTSTP) & 0x7f, WAIT_STOPPED);
        assert_eq!(WAIT_CONTINUED, 0xffff);
    }
}
