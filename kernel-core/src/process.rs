//! Shared process-lifecycle and wait policy.
//!
//! The kernels keep process storage in different places: x86 has a dedicated
//! process table and RISC-V attaches process state to the thread-group leader.
//! This module owns the state transitions and wait classification so both
//! implementations encode exit, stop, continue and wait the same way.

/// Process-table state.  A zombie remains allocated until its parent waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Free,
    Live,
    Zombie,
}

pub const WNOHANG: u32 = 1;
pub const WUNTRACED: u32 = 2;
pub const WCONTINUED: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitOptions {
    pub nohang: bool,
    pub untraced: bool,
    pub continued: bool,
}

impl WaitOptions {
    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !(WNOHANG | WUNTRACED | WCONTINUED) != 0 {
            return None;
        }
        Some(Self {
            nohang: bits & WNOHANG != 0,
            untraced: bits & WUNTRACED != 0,
            continued: bits & WCONTINUED != 0,
        })
    }

    pub const fn bits(self) -> u32 {
        (if self.nohang { WNOHANG } else { 0 })
            | (if self.untraced { WUNTRACED } else { 0 })
            | (if self.continued { WCONTINUED } else { 0 })
    }
}

/// What a wait scan should report for one process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitAction {
    NoChild,
    Running,
    Reap,
    Stopped,
    Continued,
}

/// Classify one candidate during a wait4 scan.
pub fn wait_action(
    state: State,
    same_parent: bool,
    pid_matches: bool,
    options: WaitOptions,
    stop_pending: bool,
    continued_pending: bool,
) -> WaitAction {
    if state == State::Free || !same_parent || !pid_matches {
        return WaitAction::NoChild;
    }
    if state == State::Zombie {
        return WaitAction::Reap;
    }
    if options.untraced && stop_pending {
        return WaitAction::Stopped;
    }
    if options.continued && continued_pending {
        return WaitAction::Continued;
    }
    WaitAction::Running
}

/// Encode a Linux wait4 status word from a raw exit status and terminating
/// signal.  A signal death replaces the normal exit-status encoding.
pub const fn wait_status(status: i64, term_signal: u64) -> u32 {
    if term_signal != 0 {
        term_signal as u32
    } else {
        ((status as u32) & 0xff) << 8
    }
}

/// A thread is the process leader when its tid equals the thread-group id.
pub const fn is_leader(pid: u32, tgid: u32) -> bool {
    pid == tgid
}

/// Process fields shared by both kernels.  x86 embeds this directly in its
/// `Process` record; RISC-V keeps leader state in `TaskData` but classifies
/// waits and encodes statuses through the shared helpers above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessCore {
    pub pid: u64,
    pub parent: u64,
    pub pgid: u64,
    pub sid: u64,
    pub state: State,
    pub tasks: u32,
    pub status: i64,
    /// Raw terminating signal for wait4, or 0 for a normal exit.
    pub term_signal: u64,
    pub stopped: bool,
    pub stop_signal: u64,
    pub stop_pending: bool,
    pub continued_pending: bool,
}

impl ProcessCore {
    pub const EMPTY: Self = Self {
        pid: 0,
        parent: 0,
        pgid: 0,
        sid: 0,
        state: State::Free,
        tasks: 0,
        status: 0,
        term_signal: 0,
        stopped: false,
        stop_signal: 0,
        stop_pending: false,
        continued_pending: false,
    };

    /// Create a live process with one expected task.  A leader starts in its
    /// own process group and session.
    pub const fn new(pid: u64, parent: u64) -> Self {
        Self {
            pid,
            parent,
            pgid: pid,
            sid: pid,
            state: State::Live,
            tasks: 1,
            ..Self::EMPTY
        }
    }

    /// Account for a new thread.  Returns false unless the process is live.
    pub fn add_task(&mut self) -> bool {
        if self.state != State::Live {
            return false;
        }
        self.tasks = self.tasks.saturating_add(1);
        true
    }

    /// Account for one exiting task.  Returns true when the last task is gone
    /// and the process became a zombie.
    pub fn exit_task(&mut self, status: i64, term_signal: u64) -> bool {
        if self.state != State::Live {
            return false;
        }
        self.tasks = self.tasks.saturating_sub(1);
        if self.tasks != 0 {
            return false;
        }
        self.status = status;
        if term_signal != 0 {
            self.term_signal = term_signal;
        }
        self.state = State::Zombie;
        true
    }

    pub fn stop(&mut self, signal: u64) {
        self.stopped = true;
        self.stop_signal = signal;
        self.stop_pending = true;
        self.continued_pending = false;
    }

    /// Resume a stopped process and queue a WCONTINUED event.  Returns true
    /// when the process actually was stopped.
    pub fn resume(&mut self) -> bool {
        let was_stopped = self.stopped;
        self.stopped = false;
        self.stop_pending = false;
        if was_stopped {
            self.continued_pending = true;
        }
        was_stopped
    }

    pub fn wait_action(&self, options: WaitOptions, pid_matches: bool) -> WaitAction {
        wait_action(
            self.state,
            true,
            pid_matches,
            options,
            self.stop_pending,
            self.continued_pending,
        )
    }

    pub fn take_stop(&mut self) -> Option<u64> {
        if !self.stop_pending {
            return None;
        }
        self.stop_pending = false;
        Some(self.stop_signal)
    }

    pub fn take_continued(&mut self) -> bool {
        let pending = self.continued_pending;
        self.continued_pending = false;
        pending
    }

    /// Reparent after the parent exits.  A zombie child has no waiter left and
    /// is reclaimed by the caller instead.
    pub fn orphan(&mut self) {
        self.parent = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_flags_round_trip() {
        let options = WaitOptions::from_bits(WNOHANG | WCONTINUED).unwrap();
        assert!(options.nohang);
        assert!(!options.untraced);
        assert!(options.continued);
        assert_eq!(options.bits(), WNOHANG | WCONTINUED);
        assert_eq!(WaitOptions::from_bits(0x10), None);
    }

    #[test]
    fn wait_scan_prefers_zombies_and_events() {
        let options = WaitOptions::from_bits(WUNTRACED | WCONTINUED).unwrap();
        assert_eq!(
            wait_action(State::Zombie, true, true, options, true, true),
            WaitAction::Reap
        );
        assert_eq!(
            wait_action(State::Live, true, true, options, true, true),
            WaitAction::Stopped
        );
        assert_eq!(
            wait_action(State::Live, true, true, options, false, true),
            WaitAction::Continued
        );
        assert_eq!(
            wait_action(State::Live, true, true, options, false, false),
            WaitAction::Running
        );
        assert_eq!(
            wait_action(State::Live, false, true, options, false, false),
            WaitAction::NoChild
        );
    }

    #[test]
    fn exit_reaches_zombie_after_last_task() {
        let mut core = ProcessCore::new(9, 1);
        assert!(core.add_task());
        assert!(!core.exit_task(3, 0));
        assert_eq!(core.state, State::Live);
        assert!(core.exit_task(3, 0));
        assert_eq!(core.state, State::Zombie);
        assert_eq!(core.status, 3);
        assert!(!core.exit_task(4, 0));
    }

    #[test]
    fn stop_and_resume_track_events() {
        let mut core = ProcessCore::new(4, 1);
        core.stop(19);
        assert!(core.take_stop() == Some(19));
        assert!(!core.take_stop().is_some());
        assert!(core.resume());
        assert!(core.take_continued());
        assert!(!core.resume());
    }

    #[test]
    fn wait_status_encoding() {
        assert_eq!(wait_status(7, 0), 7 << 8);
        assert_eq!(wait_status(7, 9), 9);
        assert_eq!(wait_status(-1, 0), 0xff00);
    }
}
