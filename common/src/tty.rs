//! Shared Linux termios ABI and terminal settings.
//!
//! The numeric constants, defaults and native 36-byte `termios` wire layout
//! are identical on both kernels.  Console and PTY storage/wakeups remain with
//! the ports.

pub const NCCS: usize = 19;
pub const TERMIOS_SIZE: usize = 36;

pub const VINTR: usize = 0;
pub const VQUIT: usize = 1;
pub const VERASE: usize = 2;
pub const VKILL: usize = 3;
pub const VEOF: usize = 4;
pub const VSUSP: usize = 10;

pub const ICRNL: u32 = 0x100;
pub const IXON: u32 = 0x400;
pub const OPOST: u32 = 0x1;
pub const ONLCR: u32 = 0x4;
pub const CS8: u32 = 0x30;
pub const CREAD: u32 = 0x80;
pub const B38400: u32 = 0x0000_000f;
pub const ISIG: u32 = 0x1;
pub const ICANON: u32 = 0x2;
pub const ECHO: u32 = 0x8;
pub const ECHOE: u32 = 0x10;
pub const ECHOK: u32 = 0x20;
pub const ECHOCTL: u32 = 0x200;
pub const IEXTEN: u32 = 0x8000;
pub const TOSTOP: u32 = 0x100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Termios {
    pub iflag: u32,
    pub oflag: u32,
    pub cflag: u32,
    pub lflag: u32,
    pub c_line: u8,
    pub c_cc: [u8; NCCS],
}

pub const DEFAULT: Termios = Termios {
    iflag: ICRNL | IXON,
    oflag: OPOST | ONLCR,
    cflag: CS8 | CREAD | B38400,
    lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | IEXTEN,
    c_line: 0,
    c_cc: [
        3, 28, 127, 21, 4, 0, 1, 0, 17, 19, 26, 0, 18, 22, 23, 24, 0, 0, 0,
    ],
};

impl Termios {
    pub fn to_bytes(&self) -> [u8; TERMIOS_SIZE] {
        let mut raw = [0u8; TERMIOS_SIZE];
        raw[0..4].copy_from_slice(&self.iflag.to_ne_bytes());
        raw[4..8].copy_from_slice(&self.oflag.to_ne_bytes());
        raw[8..12].copy_from_slice(&self.cflag.to_ne_bytes());
        raw[12..16].copy_from_slice(&self.lflag.to_ne_bytes());
        raw[16] = self.c_line;
        raw[17..17 + NCCS].copy_from_slice(&self.c_cc);
        raw
    }

    pub fn from_bytes(raw: &[u8; TERMIOS_SIZE]) -> Self {
        let mut c_cc = [0u8; NCCS];
        c_cc.copy_from_slice(&raw[17..17 + NCCS]);
        Self {
            iflag: u32::from_ne_bytes(raw[0..4].try_into().unwrap()),
            oflag: u32::from_ne_bytes(raw[4..8].try_into().unwrap()),
            cflag: u32::from_ne_bytes(raw[8..12].try_into().unwrap()),
            lflag: u32::from_ne_bytes(raw[12..16].try_into().unwrap()),
            c_line: raw[16],
            c_cc,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn termios_wire_layout_round_trips() {
        let mut term = DEFAULT;
        term.iflag = 0x1234_5678;
        term.oflag = 0x90ab_cdef;
        term.cflag = 0x0f1e_2d3c;
        term.lflag = ISIG | ICANON | ECHO | TOSTOP;
        term.c_line = 7;
        term.c_cc[VINTR] = 9;
        term.c_cc[NCCS - 1] = 42;
        let raw = term.to_bytes();
        assert_eq!(raw.len(), TERMIOS_SIZE);
        assert_eq!(u32::from_ne_bytes(raw[0..4].try_into().unwrap()), 0x1234_5678);
        assert_eq!(raw[16], 7);
        assert_eq!(raw[17 + VINTR], 9);
        assert_eq!(Termios::from_bytes(&raw), term);
    }

    #[test]
    fn default_line_discipline_flags() {
        assert_eq!(DEFAULT.c_cc[VINTR], 3);
        assert_eq!(DEFAULT.c_cc[VQUIT], 28);
        assert_eq!(DEFAULT.c_cc[VSUSP], 26);
        assert!(DEFAULT.lflag & ISIG != 0);
        assert!(DEFAULT.lflag & ECHO != 0);
        assert_eq!(DEFAULT.oflag & (OPOST | ONLCR), OPOST | ONLCR);
    }
}
