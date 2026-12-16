//! PS/2 keyboard and mouse input.
//!
//! QEMU's q35 machine provides the legacy i8042 controller.  Both devices are
//! exposed to user space as Linux evdev event devices (`/dev/event0` and
//! `/dev/event1`): the keyboard reports EV_KEY, the mouse reports absolute
//! EV_ABS coordinates plus buttons.  Absolute coordinates match the
//! virtio-tablet configuration used by the RISC-V desktop, so Xorg runs the
//! same evdev input setup on both architectures.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::cpu::{inb, outb};
use crate::sync::IrqSpinLock;

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const COMMAND: u16 = 0x64;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_ABS: u16 = 3;
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

pub const KEY_ESC: u16 = 1;
pub const KEY_1: u16 = 2;
pub const KEY_0: u16 = 11;
pub const KEY_MINUS: u16 = 12;
pub const KEY_EQUAL: u16 = 13;
pub const KEY_BACKSPACE: u16 = 14;
pub const KEY_TAB: u16 = 15;
pub const KEY_Q: u16 = 16;
pub const KEY_A: u16 = 30;
pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_RIGHTSHIFT: u16 = 54;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_SPACE: u16 = 57;
pub const KEY_CAPSLOCK: u16 = 58;
pub const KEY_ENTER: u16 = 28;

const RING_SIZE: usize = 512;

#[derive(Clone, Copy)]
struct Event {
    kind: u16,
    code: u16,
    value: i32,
}

impl Event {
    const EMPTY: Self = Self {
        kind: 0,
        code: 0,
        value: 0,
    };
}

struct Ring {
    head: usize,
    tail: usize,
    events: [Event; RING_SIZE],
}

impl Ring {
    const fn new() -> Self {
        Self {
            head: 0,
            tail: 0,
            events: [Event::EMPTY; RING_SIZE],
        }
    }

    fn push(&mut self, kind: u16, code: u16, value: i32) {
        let next = (self.tail + 1) % RING_SIZE;
        if next == self.head {
            // Drop the oldest event rather than losing the newest; input
            // devices must never block the interrupt handler.
            self.head = (self.head + 1) % RING_SIZE;
        }
        self.events[self.tail] = Event { kind, code, value };
        self.tail = next;
    }

    fn pop(&mut self) -> Option<Event> {
        if self.head == self.tail {
            return None;
        }
        let event = self.events[self.head];
        self.head = (self.head + 1) % RING_SIZE;
        Some(event)
    }
}

struct Mouse {
    packet: [u8; 3],
    count: usize,
    buttons: u32,
    x: i32,
    y: i32,
}

impl Mouse {
    const fn new() -> Self {
        Self {
            packet: [0; 3],
            count: 0,
            buttons: 0,
            x: 16384,
            y: 16384,
        }
    }
}

struct State {
    rings: [Ring; 2],
    extended: bool,
    mouse: Mouse,
}

impl State {
    const fn new() -> Self {
        Self {
            rings: [Ring::new(), Ring::new()],
            extended: false,
            mouse: Mouse::new(),
        }
    }
}

static STATE: IrqSpinLock<State> = IrqSpinLock::new(State::new());
static INITIALIZED: AtomicBool = AtomicBool::new(false);

const SCANCODES: [u16; 128] = {
    let mut table = [0u16; 128];
    table[0x01] = KEY_ESC;
    table[0x02] = KEY_1;
    table[0x03] = KEY_1 + 1;
    table[0x04] = KEY_1 + 2;
    table[0x05] = KEY_1 + 3;
    table[0x06] = KEY_1 + 4;
    table[0x07] = KEY_1 + 5;
    table[0x08] = KEY_1 + 6;
    table[0x09] = KEY_1 + 7;
    table[0x0a] = KEY_1 + 8;
    table[0x0b] = KEY_0;
    table[0x0c] = KEY_MINUS;
    table[0x0d] = KEY_EQUAL;
    table[0x0e] = KEY_BACKSPACE;
    table[0x0f] = KEY_TAB;
    table[0x10] = KEY_Q;
    table[0x11] = KEY_Q + 1;
    table[0x12] = KEY_Q + 2;
    table[0x13] = KEY_Q + 3;
    table[0x14] = KEY_Q + 4;
    table[0x15] = KEY_Q + 5;
    table[0x16] = KEY_Q + 6;
    table[0x17] = KEY_Q + 7;
    table[0x18] = KEY_Q + 8;
    table[0x19] = KEY_Q + 9;
    table[0x1a] = 26; // KEY_LEFTBRACE
    table[0x1b] = 27; // KEY_RIGHTBRACE
    table[0x1c] = KEY_ENTER;
    table[0x1d] = KEY_LEFTCTRL;
    table[0x1e] = KEY_A;
    table[0x1f] = KEY_A + 1;
    table[0x20] = KEY_A + 2;
    table[0x21] = KEY_A + 3;
    table[0x22] = KEY_A + 4;
    table[0x23] = KEY_A + 5;
    table[0x24] = KEY_A + 6;
    table[0x25] = KEY_A + 7;
    table[0x26] = KEY_A + 8;
    table[0x27] = 39; // KEY_SEMICOLON
    table[0x28] = 40; // KEY_APOSTROPHE
    table[0x29] = 41; // KEY_GRAVE
    table[0x2a] = KEY_LEFTSHIFT;
    table[0x2b] = 43; // KEY_BACKSLASH
    table[0x2c] = 44; // KEY_Z
    table[0x2d] = 45;
    table[0x2e] = 46;
    table[0x2f] = 47;
    table[0x30] = 48;
    table[0x31] = 49;
    table[0x32] = 50;
    table[0x33] = 51; // KEY_COMMA
    table[0x34] = 52; // KEY_DOT
    table[0x35] = 53; // KEY_SLASH
    table[0x36] = KEY_RIGHTSHIFT;
    table[0x37] = 55; // KEY_KPASTERISK
    table[0x38] = KEY_LEFTALT;
    table[0x39] = KEY_SPACE;
    table[0x3a] = KEY_CAPSLOCK;
    table[0x3b] = 59; // KEY_F1
    table[0x3c] = 60;
    table[0x3d] = 61;
    table[0x3e] = 62;
    table[0x3f] = 63;
    table[0x40] = 64;
    table[0x41] = 65;
    table[0x42] = 66;
    table[0x43] = 67;
    table[0x44] = 68;
    table[0x45] = 69; // KEY_NUMLOCK
    table[0x46] = 70; // KEY_SCROLLLOCK
    table[0x47] = 71;
    table[0x48] = 72;
    table[0x49] = 73;
    table[0x4a] = 74;
    table[0x4b] = 75;
    table[0x4c] = 76;
    table[0x4d] = 77;
    table[0x4e] = 78;
    table[0x4f] = 79;
    table[0x50] = 80;
    table[0x51] = 81;
    table[0x52] = 82;
    table[0x53] = 83;
    table[0x57] = 87;
    table[0x58] = 88;
    table
};

const EXTENDED_SCANCODES: [u16; 128] = {
    let mut table = [0u16; 128];
    table[0x1c] = 96; // KEY_KPENTER
    table[0x1d] = 97; // KEY_RIGHTCTRL
    table[0x35] = 98; // KEY_KPSLASH
    table[0x38] = 100; // KEY_RIGHTALT
    table[0x47] = 102; // KEY_HOME
    table[0x48] = 103; // KEY_UP
    table[0x49] = 104; // KEY_PAGEUP
    table[0x4b] = 105; // KEY_LEFT
    table[0x4d] = 106; // KEY_RIGHT
    table[0x4f] = 107; // KEY_END
    table[0x50] = 108; // KEY_DOWN
    table[0x51] = 109; // KEY_PAGEDOWN
    table[0x52] = 110; // KEY_INSERT
    table[0x53] = 111; // KEY_DELETE
    table[0x5b] = 125; // KEY_LEFTMETA
    table[0x5c] = 126; // KEY_RIGHTMETA
    table[0x5d] = 139; // KEY_MENU
    table
};

unsafe fn wait_input() {
    for _ in 0..100_000 {
        if inb(STATUS) & 0x02 == 0 {
            return;
        }
        core::hint::spin_loop();
    }
}

unsafe fn wait_output() -> bool {
    for _ in 0..100_000 {
        if inb(STATUS) & 0x01 != 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

unsafe fn write_command(command: u8) {
    wait_input();
    outb(COMMAND, command);
}

unsafe fn write_data(value: u8) {
    wait_input();
    outb(DATA, value);
}

unsafe fn read_data() -> u8 {
    if wait_output() {
        inb(DATA)
    } else {
        0xff
    }
}

unsafe fn flush_output() {
    for _ in 0..64 {
        if inb(STATUS) & 0x01 == 0 {
            return;
        }
        let _ = inb(DATA);
    }
}

/// Program the i8042 controller and enable both device interrupts.
///
/// # Safety
/// Must run once on the BSP after the IOAPIC routes IRQ1 and IRQ12.
pub unsafe fn init() {
    if INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }
    write_command(0xad); // disable keyboard port
    write_command(0xa7); // disable mouse port
    flush_output();

    write_command(0x20); // read configuration byte
    let mut config = read_data();
    config |= 0x03; // IRQ1 and IRQ12
    config |= 0x40; // translate scancode set 2 to set 1
    config &= !0x30; // both clocks enabled
    write_command(0x60);
    write_data(config);

    write_command(0xae); // enable keyboard port
    write_command(0xa8); // enable mouse port

    flush_output();
    write_data(0xf4); // keyboard: enable scanning
    let _ = read_data(); // ACK
    write_command(0xd4); // next byte goes to the mouse
    write_data(0xf4); // mouse: enable data reporting
    let _ = read_data(); // ACK
    flush_output();

    crate::println!("canq-x86: PS/2 keyboard and mouse enabled");
}

fn push_keyboard(state: &mut State, code: u16, value: i32) {
    if code != 0 {
        state.rings[0].push(EV_KEY, code, value);
        state.rings[0].push(EV_SYN, 0, 0);
    }
}

/// Handle one keyboard interrupt.
pub fn keyboard_irq() {
    let mut guard = STATE.lock();
    let before = guard.rings[0].tail;
    let state = &mut *guard;
    for _ in 0..32 {
        let status = unsafe { inb(STATUS) };
        if status & 0x01 == 0 {
            break;
        }
        if status & 0x20 != 0 {
            break; // byte belongs to the mouse
        }
        let byte = unsafe { inb(DATA) };
        if byte == 0xe0 {
            state.extended = true;
            continue;
        }
        if byte == 0xe1 {
            // Pause/Break sends a longer sequence; ignore it.
            state.extended = false;
            continue;
        }
        if byte == 0xfa || byte == 0xfe || byte == 0xff || byte == 0xee {
            continue; // ACK/resend/error/echo
        }
        let released = byte & 0x80 != 0;
        let index = (byte & 0x7f) as usize;
        let table = if state.extended {
            &EXTENDED_SCANCODES
        } else {
            &SCANCODES
        };
        let code = table[index];
        state.extended = false;
        push_keyboard(state, code, if released { 0 } else { 1 });
    }
    let changed = state.rings[0].tail != before;
    drop(guard);
    if changed {
        crate::task::notify();
    }
}

fn push_mouse_button(state: &mut State, mask: u32, code: u16) {
    let pressed = state.mouse.buttons & mask != 0;
    state.rings[1].push(EV_KEY, code, if pressed { 1 } else { 0 });
}

/// Handle one mouse interrupt.
pub fn mouse_irq() {
    let mut guard = STATE.lock();
    let before = guard.rings[1].tail;
    let state = &mut *guard;
    for _ in 0..32 {
        let status = unsafe { inb(STATUS) };
        if status & 0x01 == 0 {
            break;
        }
        if status & 0x20 == 0 {
            break; // byte belongs to the keyboard
        }
        let byte = unsafe { inb(DATA) };
        if state.mouse.count == 0 && byte & 0x08 == 0 {
            continue; // not the first byte of a packet
        }
        state.mouse.packet[state.mouse.count] = byte;
        state.mouse.count += 1;
        if state.mouse.count != 3 {
            continue;
        }
        state.mouse.count = 0;
        let flags = state.mouse.packet[0];
        let dx = state.mouse.packet[1] as i32 - if flags & 0x10 != 0 { 256 } else { 0 };
        let dy = state.mouse.packet[2] as i32 - if flags & 0x20 != 0 { 256 } else { 0 };
        let buttons = (flags & 0x07) as u32;
        let changed = buttons ^ state.mouse.buttons;
        state.mouse.buttons = buttons;
        if changed & 1 != 0 {
            push_mouse_button(state, 1, BTN_LEFT);
        }
        if changed & 2 != 0 {
            push_mouse_button(state, 2, BTN_RIGHT);
        }
        if changed & 4 != 0 {
            push_mouse_button(state, 4, BTN_MIDDLE);
        }
        if dx != 0 || dy != 0 {
            state.mouse.x = (state.mouse.x + dx * 48).clamp(0, 32767);
            // PS/2 reports positive Y for upward motion.
            state.mouse.y = (state.mouse.y - dy * 48).clamp(0, 32767);
            state.rings[1].push(EV_ABS, ABS_X, state.mouse.x);
            state.rings[1].push(EV_ABS, ABS_Y, state.mouse.y);
        }
        state.rings[1].push(EV_SYN, 0, 0);
    }
    let changed = state.rings[1].tail != before;
    drop(guard);
    if changed {
        crate::task::notify();
    }
}

fn has(index: usize) -> bool {
    if index > 1 {
        return false;
    }
    let guard = STATE.lock();
    let state = &*guard;
    state.rings[index].head != state.rings[index].tail
}

/// True when `index` has at least one queued event.
pub fn has_event(index: usize) -> bool {
    has(index)
}

/// Pop one event from device `index`.
pub fn read_event(index: usize) -> Option<(u16, u16, i32)> {
    if index > 1 {
        return None;
    }
    let mut guard = STATE.lock();
    let state = &mut *guard;
    state.rings[index]
        .pop()
        .map(|event| (event.kind, event.code, event.value))
}

pub fn name(index: usize) -> &'static [u8] {
    match index {
        0 => b"QEMU PS/2 Keyboard",
        1 => b"QEMU PS/2 Tablet",
        _ => b"QEMU PS/2 Input",
    }
}
