//! Architecture-independent trap and syscall frame contracts.
//!
//! The hardware entry and return instructions stay in each architecture's
//! assembly, but the kernel core should not care whether a trap frame is an
//! RISC-V register array or an x86 syscall stack frame.  These traits expose
//! the semantic operations (user mode, PC/SP, syscall number/arguments,
//! return value, fault address) so signal delivery, syscall dispatch and
//! tracing can be written once.

pub const MAX_SYSCALL_ARGS: usize = 6;

/// Semantic view of a saved user/kernel trap frame.
pub trait TrapContext {
    fn user_mode(&self) -> bool;
    fn pc(&self) -> u64;
    fn set_pc(&mut self, pc: u64);
    fn sp(&self) -> u64;
    fn set_sp(&mut self, sp: u64);
    fn return_value(&self) -> u64;
    fn set_return_value(&mut self, value: i64);
    /// Faulting address for a page/access fault, or zero when not applicable.
    fn fault_address(&self) -> u64 {
        0
    }
}

/// A trap frame that entered through a syscall instruction.
pub trait SyscallFrame: TrapContext {
    fn syscall_number(&self) -> u64;
    fn syscall_arg(&self, index: usize) -> u64;

    /// Advance the saved user PC past the syscall instruction.  Architectures
    /// whose hardware already saves the next RIP implement this as a no-op.
    fn advance_syscall(&mut self);

    /// Store the result and make the syscall frame return to user mode.
    fn complete_syscall(&mut self, result: i64) {
        self.set_return_value(result);
        self.advance_syscall();
    }
}

/// Portable snapshot of one syscall's arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyscallArgs {
    pub number: u64,
    pub args: [u64; MAX_SYSCALL_ARGS],
}

impl SyscallArgs {
    pub fn capture<F: SyscallFrame>(frame: &F) -> Self {
        let mut args = [0u64; MAX_SYSCALL_ARGS];
        let mut i = 0;
        while i < MAX_SYSCALL_ARGS {
            args[i] = frame.syscall_arg(i);
            i += 1;
        }
        Self {
            number: frame.syscall_number(),
            args,
        }
    }

    pub fn arg(&self, index: usize) -> u64 {
        assert!(index < MAX_SYSCALL_ARGS);
        self.args[index]
    }
}

/// Result of a shared syscall dispatch step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyscallAction {
    /// Return this value to user mode and advance past the syscall.
    Return(i64),
    /// The handler already rewrote the full frame (exec/sigreturn/exit).
    Handled,
    /// Leave PC and return register untouched and retry after a signal
    /// handler (restartable blocking syscall).
    Restart,
}

/// Apply a handler result to the saved frame.
pub fn apply<F: SyscallFrame>(frame: &mut F, action: SyscallAction) {
    if let SyscallAction::Return(value) = action {
        frame.complete_syscall(value);
    }
}

/// Capture arguments, run a handler, and apply the common return protocol.
pub fn dispatch<F, R>(frame: &mut F, handler: R) -> SyscallAction
where
    F: SyscallFrame,
    R: FnOnce(&SyscallArgs) -> SyscallAction,
{
    let args = SyscallArgs::capture(frame);
    let action = handler(&args);
    apply(frame, action);
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockFrame {
        user: bool,
        pc: u64,
        sp: u64,
        ret: u64,
        nr: u64,
        args: [u64; MAX_SYSCALL_ARGS],
        step: u64,
    }

    impl TrapContext for MockFrame {
        fn user_mode(&self) -> bool {
            self.user
        }
        fn pc(&self) -> u64 {
            self.pc
        }
        fn set_pc(&mut self, pc: u64) {
            self.pc = pc;
        }
        fn sp(&self) -> u64 {
            self.sp
        }
        fn set_sp(&mut self, sp: u64) {
            self.sp = sp;
        }
        fn return_value(&self) -> u64 {
            self.ret
        }
        fn set_return_value(&mut self, value: i64) {
            self.ret = value as u64;
        }
    }

    impl SyscallFrame for MockFrame {
        fn syscall_number(&self) -> u64 {
            self.nr
        }
        fn syscall_arg(&self, index: usize) -> u64 {
            self.args[index]
        }
        fn advance_syscall(&mut self) {
            self.pc += self.step;
        }
    }

    fn frame(step: u64) -> MockFrame {
        MockFrame {
            user: true,
            pc: 0x1000,
            sp: 0x8000,
            ret: 0,
            nr: 7,
            args: [1, 2, 3, 4, 5, 6],
            step,
        }
    }

    #[test]
    fn capture_and_return_protocol() {
        let mut f = frame(4);
        let args = SyscallArgs::capture(&f);
        assert_eq!(args.number, 7);
        assert_eq!(args.arg(0), 1);
        assert_eq!(args.arg(5), 6);
        f.complete_syscall(42);
        assert_eq!(f.return_value(), 42);
        assert_eq!(f.pc(), 0x1004);
    }

    #[test]
    fn restart_leaves_the_frame_untouched() {
        let mut f = frame(4);
        let action = dispatch(&mut f, |_| SyscallAction::Restart);
        assert_eq!(action, SyscallAction::Restart);
        assert_eq!(f.pc(), 0x1000);
        assert_eq!(f.return_value(), 0);
    }

    #[test]
    fn handled_does_not_advance() {
        let mut f = frame(4);
        dispatch(&mut f, |_| SyscallAction::Handled);
        assert_eq!(f.pc(), 0x1000);
    }
}
