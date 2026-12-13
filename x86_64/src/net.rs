//! AF_UNIX sockets, pipes and readiness polling for the x86_64 userland.
//!
//! Sockets are small in-kernel objects with a receive ring.  Stream sends
//! copy into the peer's ring, so a connected pair works without any network
//! stack.  Path bindings live in the socket table rather than the VFS.

use crate::sync::{IrqSpinLock, SyncUnsafeCell};

pub const MAX_SOCKETS: usize = 512;
pub const MAX_EPOLL: usize = 128;
pub const MAX_EPOLL_ENTRIES: usize = 64;
pub const BUF_SIZE: usize = 32 * 1024;
pub const NONE: u16 = 0xffff;

pub const AF_UNIX: u16 = 1;
pub const SOCK_STREAM: u16 = 1;

pub const EAGAIN: i64 = 11;
pub const EPIPE: i64 = 32;
pub const ECONNREFUSED: i64 = 111;
pub const ENOTSOCK: i64 = 88;
pub const EAFNOSUPPORT: i64 = 97;
pub const ENOENT: i64 = 2;
pub const EINVAL: i64 = 22;
pub const ENOMEM: i64 = 12;

const STATE_FREE: u8 = 0;
const STATE_UNBOUND: u8 = 1;
const STATE_BOUND: u8 = 2;
const STATE_LISTENING: u8 = 3;
const STATE_CONNECTED: u8 = 4;

#[derive(Clone, Copy)]
struct Socket {
    used: bool,
    state: u8,
    domain: u16,
    kind: u16,
    path: [u8; 108],
    path_len: u8,
    peer: u16,
    peer_closed: bool,
    passcred: bool,
    backlog: u8,
    pending: [u16; 8],
    pending_len: u8,
    head: usize,
    tail: usize,
    len: usize,
    recv: [u8; BUF_SIZE],
}

impl Socket {
    const EMPTY: Self = Self {
        used: false,
        state: STATE_FREE,
        domain: 0,
        kind: 0,
        path: [0; 108],
        path_len: 0,
        peer: NONE,
        peer_closed: false,
        passcred: false,
        backlog: 0,
        pending: [NONE; 8],
        pending_len: 0,
        head: 0,
        tail: 0,
        len: 0,
        recv: [0; BUF_SIZE],
    };

    fn path(&self) -> &[u8] {
        &self.path[..self.path_len as usize]
    }
}

#[derive(Clone, Copy)]
struct EpollEntry {
    used: bool,
    fd: i32,
    events: u32,
    data: u64,
}

impl EpollEntry {
    const EMPTY: Self = Self {
        used: false,
        fd: -1,
        events: 0,
        data: 0,
    };
}

#[derive(Clone, Copy)]
struct Epoll {
    used: bool,
    pid: u64,
    entries: [EpollEntry; MAX_EPOLL_ENTRIES],
}

impl Epoll {
    const EMPTY: Self = Self {
        used: false,
        pid: 0,
        entries: [EpollEntry::EMPTY; MAX_EPOLL_ENTRIES],
    };
}

static SOCKETS: SyncUnsafeCell<[Socket; MAX_SOCKETS]> =
    SyncUnsafeCell::new([Socket::EMPTY; MAX_SOCKETS]);
static EPOLLS: SyncUnsafeCell<[Epoll; MAX_EPOLL]> = SyncUnsafeCell::new([Epoll::EMPTY; MAX_EPOLL]);
static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

fn sockets() -> &'static mut [Socket; MAX_SOCKETS] {
    unsafe { &mut *SOCKETS.get() }
}

fn epolls() -> &'static mut [Epoll; MAX_EPOLL] {
    unsafe { &mut *EPOLLS.get() }
}

fn free_slot() -> Option<u16> {
    let table = sockets();
    for slot in 0..MAX_SOCKETS {
        if !table[slot].used {
            return Some(slot as u16);
        }
    }
    None
}

fn get(index: u16) -> Option<&'static mut Socket> {
    let table = sockets();
    if index as usize >= MAX_SOCKETS || !table[index as usize].used {
        return None;
    }
    Some(&mut table[index as usize])
}

fn init_socket(sock: &mut Socket, state: u8, domain: u16, kind: u16, peer: u16) {
    sock.used = true;
    sock.state = state;
    sock.domain = domain;
    sock.kind = kind;
    sock.path_len = 0;
    sock.peer = peer;
    sock.peer_closed = false;
    sock.passcred = false;
    sock.backlog = 0;
    sock.pending_len = 0;
    sock.head = 0;
    sock.tail = 0;
    sock.len = 0;
}

fn alloc(domain: u16, kind: u16) -> Option<u16> {
    let _guard = LOCK.lock();
    let slot = free_slot()?;
    let table = sockets();
    init_socket(&mut table[slot as usize], STATE_UNBOUND, domain, kind, NONE);
    Some(slot)
}

/// Create an unconnected socket.
pub fn socket(domain: u16, kind: u16) -> i64 {
    if domain != AF_UNIX || kind & 0xf != SOCK_STREAM {
        return -EAFNOSUPPORT;
    }
    match alloc(domain, kind) {
        Some(index) => index as i64,
        None => -ENOMEM,
    }
}

/// Create a connected stream pair.
pub fn socketpair(domain: u16, kind: u16) -> Option<(u16, u16)> {
    if domain != AF_UNIX || kind & 0xf != SOCK_STREAM {
        return None;
    }
    let _guard = LOCK.lock();
    let first = free_slot()?;
    let table = sockets();
    let mut second = None;
    for slot in first as usize + 1..MAX_SOCKETS {
        if !table[slot].used {
            second = Some(slot as u16);
            break;
        }
    }
    let second = second?;
    init_socket(
        &mut table[first as usize],
        STATE_CONNECTED,
        domain,
        kind,
        second,
    );
    init_socket(
        &mut table[second as usize],
        STATE_CONNECTED,
        domain,
        kind,
        first,
    );
    Some((first, second))
}

/// Bind a socket to an absolute path.
pub fn bind(index: u16, path: &[u8]) -> i64 {
    if path.is_empty() || path.len() >= 108 || (path[0] != b'/' && path[0] != 0) {
        return -EINVAL;
    }
    let _guard = LOCK.lock();
    let table = sockets();
    for slot in 0..MAX_SOCKETS {
        let other = &table[slot];
        if other.used
            && other.path_len as usize == path.len()
            && other.path() == path
            && matches!(other.state, STATE_BOUND | STATE_LISTENING)
        {
            return -98; // EADDRINUSE
        }
    }
    let Some(sock) = get(index) else {
        return -ENOTSOCK;
    };
    sock.path[..path.len()].copy_from_slice(path);
    sock.path_len = path.len() as u8;
    sock.state = STATE_BOUND;
    0
}

/// Mark a bound socket as listening.
pub fn listen(index: u16, backlog: u8) -> i64 {
    let _guard = LOCK.lock();
    let Some(sock) = get(index) else {
        return -ENOTSOCK;
    };
    if sock.state == STATE_CONNECTED || sock.state == STATE_UNBOUND {
        return -EINVAL;
    }
    sock.state = STATE_LISTENING;
    sock.backlog = core::cmp::min(core::cmp::max(backlog, 1), 8);
    0
}

/// Connect to a bound path.  Returns 0 or a negative errno.
pub fn connect(index: u16, path: &[u8]) -> i64 {
    let _guard = LOCK.lock();
    let table = sockets();
    let Some(client) = get(index) else {
        return -ENOTSOCK;
    };
    if client.state == STATE_CONNECTED {
        return -106; // EISCONN
    }
    let mut listener = None;
    for slot in 0..MAX_SOCKETS {
        let other = &table[slot];
        if other.used
            && other.state == STATE_LISTENING
            && other.path_len as usize == path.len()
            && other.path() == path
        {
            listener = Some(slot as u16);
            break;
        }
    }
    let Some(listener) = listener else {
        return -ECONNREFUSED;
    };
    let Some(server) = get(listener) else {
        return -ECONNREFUSED;
    };
    if server.pending_len as usize >= 8 || server.pending_len >= server.backlog {
        return -EAGAIN;
    }
    let Some(server_id) = free_slot() else {
        return -ENOMEM;
    };
    let table = sockets();
    init_socket(
        &mut table[server_id as usize],
        STATE_CONNECTED,
        AF_UNIX,
        SOCK_STREAM,
        index,
    );
    client.state = STATE_CONNECTED;
    client.peer = server_id;
    let listener = get(listener).unwrap();
    listener.pending[listener.pending_len as usize] = server_id;
    listener.pending_len += 1;
    drop(_guard);
    crate::task::notify();
    0
}

/// Pop a completed connection from a listening socket.
pub fn accept(index: u16) -> i64 {
    let _guard = LOCK.lock();
    let Some(sock) = get(index) else {
        return -ENOTSOCK;
    };
    if sock.state != STATE_LISTENING {
        return -EINVAL;
    }
    if sock.pending_len == 0 {
        return -EAGAIN;
    }
    let server = sock.pending[0];
    for slot in 1..sock.pending_len as usize {
        sock.pending[slot - 1] = sock.pending[slot];
    }
    sock.pending_len -= 1;
    drop(_guard);
    crate::task::notify();
    server as i64
}

/// Enable `SO_PASSCRED` on a socket.
pub fn set_passcred(index: u16, enabled: bool) -> bool {
    let _guard = LOCK.lock();
    match get(index) {
        Some(sock) => {
            sock.passcred = enabled;
            true
        }
        None => false,
    }
}

/// Whether the receiver asked for `SCM_CREDENTIALS` with `SO_PASSCRED`.
pub fn wants_cred(index: u16) -> bool {
    let _guard = LOCK.lock();
    match get(index) {
        Some(sock) => sock.passcred,
        None => false,
    }
}

/// Send bytes to the peer's receive ring.  Returns bytes accepted.
pub fn send(index: u16, bytes: &[u8]) -> i64 {
    let _guard = LOCK.lock();
    let Some(sock) = get(index) else {
        return -ENOTSOCK;
    };
    if sock.state != STATE_CONNECTED {
        return -107; // ENOTCONN
    }
    let peer = sock.peer;
    let Some(peer) = get(peer) else {
        return -EPIPE;
    };
    if peer.peer_closed || !peer.used {
        return -EPIPE;
    }
    let space = BUF_SIZE - peer.len;
    let n = core::cmp::min(bytes.len(), space);
    for &byte in &bytes[..n] {
        peer.recv[peer.tail] = byte;
        peer.tail = (peer.tail + 1) % BUF_SIZE;
    }
    peer.len += n;
    drop(_guard);
    crate::task::notify();
    n as i64
}

/// Receive bytes from the socket ring.
pub fn recv(index: u16, out: &mut [u8]) -> i64 {
    let _guard = LOCK.lock();
    let Some(sock) = get(index) else {
        return -ENOTSOCK;
    };
    if sock.state != STATE_CONNECTED {
        return -107; // ENOTCONN
    }
    if sock.len == 0 {
        if sock.peer_closed {
            return 0;
        }
        return -EAGAIN;
    }
    let n = core::cmp::min(out.len(), sock.len);
    for slot in 0..n {
        out[slot] = sock.recv[sock.head];
        sock.head = (sock.head + 1) % BUF_SIZE;
    }
    sock.len -= n;
    drop(_guard);
    crate::task::notify();
    n as i64
}

/// Readiness mask for `poll`/`epoll`.
pub fn events(index: u16, requested: u32) -> u32 {
    const POLLIN: u32 = canq_common::poll::POLLIN as u32;
    const POLLOUT: u32 = canq_common::poll::POLLOUT as u32;
    const POLLERR: u32 = canq_common::poll::POLLERR as u32;
    const POLLHUP: u32 = canq_common::poll::POLLHUP as u32;
    let _guard = LOCK.lock();
    let Some(sock) = get(index) else {
        return POLLERR;
    };
    let mut ready = 0;
    if sock.len > 0 || sock.peer_closed {
        if requested & POLLIN != 0 {
            ready |= POLLIN;
        }
        if sock.peer_closed && sock.len == 0 {
            ready |= POLLHUP;
        }
    }
    if sock.state == STATE_LISTENING && sock.pending_len > 0 && requested & POLLIN != 0 {
        ready |= POLLIN;
    }
    if sock.peer_closed {
        ready |= POLLHUP;
        if requested & POLLOUT != 0 {
            ready |= POLLOUT;
        }
    } else if sock.state == STATE_CONNECTED {
        if let Some(peer) = get(sock.peer) {
            if peer.len < BUF_SIZE && requested & POLLOUT != 0 {
                ready |= POLLOUT;
            }
        }
    } else if requested & POLLOUT != 0 {
        ready |= POLLOUT;
    }
    ready
}

/// Close a socket, waking its peer with EOF.
pub fn close(index: u16) {
    let _guard = LOCK.lock();
    let peer = match get(index) {
        Some(sock) => {
            let peer = sock.peer;
            sock.used = false;
            peer
        }
        None => return,
    };
    if peer != NONE {
        if let Some(other) = get(peer) {
            other.peer_closed = true;
            other.peer = NONE;
        }
    }
}

/// Print the socket table with states and bound paths.
pub fn dump() {
    let _guard = LOCK.lock();
    for slot in 0..MAX_EPOLL {
        let epoll = &epolls()[slot];
        if !epoll.used {
            continue;
        }
        let entries = epoll.entries.iter().filter(|entry| entry.used).count();
        crate::println!(
            "canq-ps: epoll id={slot} pid={} entries={entries}",
            epoll.pid
        );
    }
    let table = sockets();
    for slot in 0..MAX_SOCKETS {
        let s = &table[slot];
        if !s.used {
            continue;
        }
        let mut path = [0u8; 64];
        let used = core::cmp::min(s.path_len as usize, path.len());
        path[..used].copy_from_slice(&s.path[..used]);
        crate::println!(
            "canq-ps: sock id={slot} state={} path_len={} path={:?} peer={} pending={} len={}",
            s.state,
            s.path_len,
            core::str::from_utf8(&path[..used]).unwrap_or("?"),
            s.peer,
            s.pending_len,
            s.len
        );
    }
}

/// Path a socket is bound to, if any.
pub fn bound_path(index: u16, out: &mut [u8; 108]) -> Option<usize> {
    let _guard = LOCK.lock();
    let sock = get(index)?;
    if sock.path_len == 0 {
        return None;
    }
    let n = sock.path_len as usize;
    out[..n].copy_from_slice(sock.path());
    Some(n)
}

/// Create an epoll instance and return its id.
pub fn epoll_create(pid: u64) -> i64 {
    let _guard = LOCK.lock();
    for slot in 0..MAX_EPOLL {
        if !epolls()[slot].used {
            epolls()[slot] = Epoll::EMPTY;
            epolls()[slot].used = true;
            epolls()[slot].pid = pid;
            return slot as i64;
        }
    }
    -28 // ENOSPC
}

/// Remove `fd` from every epoll instance owned by `pid`.
pub fn epoll_forget(pid: u64, fd: i32) {
    let _guard = LOCK.lock();
    for epoll in epolls().iter_mut() {
        if !epoll.used || epoll.pid != pid {
            continue;
        }
        for entry in epoll.entries.iter_mut() {
            if entry.used && entry.fd == fd {
                *entry = EpollEntry::EMPTY;
            }
        }
    }
}

/// Control an epoll instance.  `op` is ADD=1, DEL=2, MOD=3.
pub fn epoll_ctl(index: u16, op: u64, fd: i32, events: u32, data: u64) -> i64 {
    let _guard = LOCK.lock();
    if index as usize >= MAX_EPOLL || !epolls()[index as usize].used {
        return -9; // EBADF
    }
    let epoll = &mut epolls()[index as usize];
    match op {
        1 | 3 => {
            let mut slot = None;
            for (position, entry) in epoll.entries.iter().enumerate() {
                if entry.used && entry.fd == fd {
                    slot = Some(position);
                    break;
                }
            }
            if op == 1 && slot.is_some() {
                return -17; // EEXIST
            }
            if op == 3 && slot.is_none() {
                return -ENOENT;
            }
            let position = match slot {
                Some(position) => position,
                None => {
                    let mut free = None;
                    for (position, entry) in epoll.entries.iter().enumerate() {
                        if !entry.used {
                            free = Some(position);
                            break;
                        }
                    }
                    match free {
                        Some(position) => position,
                        None => return -28,
                    }
                }
            };
            epoll.entries[position] = EpollEntry {
                used: true,
                fd,
                events,
                data,
            };
            0
        }
        2 => {
            for entry in epoll.entries.iter_mut() {
                if entry.used && entry.fd == fd {
                    *entry = EpollEntry::EMPTY;
                    return 0;
                }
            }
            -ENOENT
        }
        _ => -EINVAL,
    }
}

/// Epoll entries for one instance.
pub fn epoll_entries(index: u16, out: &mut [(i32, u32, u64)]) -> usize {
    let _guard = LOCK.lock();
    if index as usize >= MAX_EPOLL || !epolls()[index as usize].used {
        return 0;
    }
    let epoll = &epolls()[index as usize];
    let mut count = 0;
    for entry in epoll.entries.iter() {
        if entry.used && count < out.len() {
            out[count] = (entry.fd, entry.events, entry.data);
            count += 1;
        }
    }
    count
}

pub fn epoll_close(index: u16) {
    let _guard = LOCK.lock();
    if (index as usize) < MAX_EPOLL {
        epolls()[index as usize] = Epoll::EMPTY;
    }
}
