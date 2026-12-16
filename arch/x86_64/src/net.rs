//! AF_UNIX sockets, pipes and readiness polling for the x86_64 userland.
//!
//! Sockets are small in-kernel objects with a receive ring.  Stream sends
//! copy into the peer's ring, so a connected pair works without any network
//! stack.  Path bindings live in the socket table rather than the VFS.

use canq_kernel_core::epoll::EpollInterests;
use canq_kernel_core::syscall::Errno;
use canq_kernel_core::unix_socket::{
    stream_recv, stream_send, SocketKind, SocketReady, SocketTableEntry, UnixSocket,
};

use crate::sync::{IrqSpinLock, SyncUnsafeCell};

pub const MAX_SOCKETS: usize = 512;
pub const MAX_EPOLL: usize = 128;
pub const MAX_EPOLL_ENTRIES: usize = 64;
pub const BUF_SIZE: usize = 32 * 1024;

pub const AF_UNIX: u16 = canq_kernel_core::unix_socket::AF_UNIX;
pub const SOCK_STREAM: u16 = canq_kernel_core::unix_socket::SOCK_STREAM as u16;

pub const EAGAIN: i64 = canq_kernel_core::syscall::EAGAIN as i64;
pub const ECONNREFUSED: i64 = canq_kernel_core::syscall::ECONNREFUSED as i64;
pub const ENOTSOCK: i64 = canq_kernel_core::syscall::ENOTSOCK as i64;
pub const EAFNOSUPPORT: i64 = canq_kernel_core::syscall::EAFNOSUPPORT as i64;
pub const EINVAL: i64 = canq_kernel_core::syscall::EINVAL as i64;
pub const ENOMEM: i64 = canq_kernel_core::syscall::ENOMEM as i64;

const EADDRINUSE: i64 = canq_kernel_core::syscall::EADDRINUSE as i64;
const NO_SOCKET: u16 = u16::MAX;
const PENDING_MAX: usize = 8;

#[derive(Clone, Copy)]
struct Socket {
    core: UnixSocket<BUF_SIZE>,
    domain: u16,
    passcred: bool,
    backlog: u8,
    pending: [u16; PENDING_MAX],
    pending_len: u8,
}

impl Socket {
    const EMPTY: Self = Self {
        core: UnixSocket::EMPTY,
        domain: 0,
        passcred: false,
        backlog: 0,
        pending: [NO_SOCKET; PENDING_MAX],
        pending_len: 0,
    };
}

impl SocketTableEntry<BUF_SIZE> for Socket {
    fn socket(&self) -> &UnixSocket<BUF_SIZE> {
        &self.core
    }

    fn socket_mut(&mut self) -> &mut UnixSocket<BUF_SIZE> {
        &mut self.core
    }
}

#[derive(Clone, Copy)]
struct Epoll {
    used: bool,
    pid: u64,
    interests: EpollInterests<MAX_EPOLL_ENTRIES>,
}

impl Epoll {
    const EMPTY: Self = Self {
        used: false,
        pid: 0,
        interests: EpollInterests::new(),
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

fn map_err(error: Errno) -> i64 {
    -(error as i64)
}

fn free_slot() -> Option<u16> {
    let table = sockets();
    for slot in 0..MAX_SOCKETS {
        if !table[slot].core.used() {
            return Some(slot as u16);
        }
    }
    None
}

fn get(index: u16) -> Option<&'static mut Socket> {
    let table = sockets();
    if index as usize >= MAX_SOCKETS || !table[index as usize].core.used() {
        return None;
    }
    Some(&mut table[index as usize])
}

fn init_socket(sock: &mut Socket, domain: u16, kind: SocketKind) {
    sock.core.open(kind);
    sock.domain = domain;
    sock.passcred = false;
    sock.backlog = 0;
    sock.pending = [NO_SOCKET; PENDING_MAX];
    sock.pending_len = 0;
}

fn alloc(domain: u16, kind: SocketKind) -> Option<u16> {
    let _guard = LOCK.lock();
    let slot = free_slot()?;
    let table = sockets();
    init_socket(&mut table[slot as usize], domain, kind);
    Some(slot)
}

/// Create an unconnected socket.
pub fn socket(domain: u16, kind: u16) -> i64 {
    if domain != AF_UNIX {
        return -EAFNOSUPPORT;
    }
    let Some(kind) = SocketKind::from_raw(kind as u32) else {
        return -EAFNOSUPPORT;
    };
    if !kind.is_stream() {
        return -EAFNOSUPPORT;
    }
    match alloc(domain, kind) {
        Some(index) => index as i64,
        None => -ENOMEM,
    }
}

/// Create a connected stream pair.
pub fn socketpair(domain: u16, kind: u16) -> Option<(u16, u16)> {
    if domain != AF_UNIX {
        return None;
    }
    let kind = SocketKind::from_raw(kind as u32)?;
    if !kind.is_stream() {
        return None;
    }
    let _guard = LOCK.lock();
    let first = free_slot()?;
    let table = sockets();
    let mut second = None;
    for slot in first as usize + 1..MAX_SOCKETS {
        if !table[slot].core.used() {
            second = Some(slot as u16);
            break;
        }
    }
    let second = second?;
    init_socket(&mut table[first as usize], domain, kind);
    init_socket(&mut table[second as usize], domain, kind);
    table[first as usize]
        .core
        .pair_with(second as usize);
    table[second as usize]
        .core
        .pair_with(first as usize);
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
        if other.core.used() && other.core.path_matches(path, false) {
            return -EADDRINUSE;
        }
    }
    let Some(sock) = get(index) else {
        return -ENOTSOCK;
    };
    match sock.core.bind_path(path) {
        Ok(()) => 0,
        Err(error) => map_err(error),
    }
}

/// Mark a bound socket as listening.
pub fn listen(index: u16, backlog: u8) -> i64 {
    let _guard = LOCK.lock();
    let Some(sock) = get(index) else {
        return -ENOTSOCK;
    };
    if let Err(error) = sock.core.validate_listen() {
        return map_err(error);
    }
    sock.core.mark_listening();
    sock.backlog = core::cmp::min(core::cmp::max(backlog, 1), 8);
    0
}

/// Connect to a bound path.  Returns 0 or a negative errno.
pub fn connect(index: u16, path: &[u8]) -> i64 {
    let _guard = LOCK.lock();
    {
        let Some(client) = get(index) else {
            return -ENOTSOCK;
        };
        if let Err(error) = client.core.validate_connect() {
            return map_err(error);
        }
    }
    let table = sockets();
    let mut listener = None;
    for slot in 0..MAX_SOCKETS {
        let other = &table[slot];
        if other.core.used() && other.core.path_matches(path, true) {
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
    if server.pending_len as usize >= PENDING_MAX || server.pending_len >= server.backlog {
        return -EAGAIN;
    }
    let Some(server_id) = free_slot() else {
        return -ENOMEM;
    };
    let table = sockets();
    init_socket(
        &mut table[server_id as usize],
        AF_UNIX,
        SocketKind::STREAM,
    );
    table[server_id as usize].core.connect_peer(index as usize);
    let Some(client) = get(index) else {
        return -ENOTSOCK;
    };
    client.core.connect_peer(server_id as usize);
    let Some(listener) = get(listener) else {
        return -ECONNREFUSED;
    };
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
    if let Err(error) = sock.core.validate_accept() {
        return map_err(error);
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
    if get(index).is_none() {
        return -ENOTSOCK;
    }
    let table = sockets();
    match stream_send(&mut table[..], index as usize, bytes, false) {
        Ok(n) => {
            drop(_guard);
            crate::task::notify();
            n as i64
        }
        Err(error) => map_err(error),
    }
}

/// Receive bytes from the socket ring.
pub fn recv(index: u16, out: &mut [u8]) -> i64 {
    let _guard = LOCK.lock();
    if get(index).is_none() {
        return -ENOTSOCK;
    }
    let table = sockets();
    match stream_recv(&mut table[..], index as usize, out) {
        Ok(n) => {
            drop(_guard);
            if n > 0 {
                crate::task::notify();
            }
            n as i64
        }
        Err(error) => map_err(error),
    }
}

/// Readiness mask for `poll`/`epoll`.
pub fn events(index: u16, requested: u32) -> u32 {
    let poll_err = canq_kernel_core::poll::POLLERR as u32;
    let _guard = LOCK.lock();
    let table = sockets();
    let Some(sock) = get(index) else {
        return poll_err;
    };
    let peer = sock.core.peer();
    let peer_present = peer < MAX_SOCKETS && table[peer].core.used();
    let ready = SocketReady {
        accept_pending: sock.pending_len != 0,
        datagram_pending: false,
        peer_present,
        peer_write_shut: peer_present && table[peer].core.write_shut(),
        peer_writable: peer_present && table[peer].core.ring_free() != 0,
    };
    sock.core.poll_events(requested as u16, ready) as u32
}

/// Close a socket, waking its peer with EOF.
pub fn close(index: u16) {
    let _guard = LOCK.lock();
    let peer = match get(index) {
        Some(sock) => {
            let peer = sock.core.peer();
            sock.core.reset();
            peer
        }
        None => return,
    };
    if peer < MAX_SOCKETS {
        if let Some(other) = get(peer as u16) {
            other.core.detach_peer();
        }
    }
}

/// Shut down one or both directions of a connected socket.
pub fn shutdown(index: u16, how: u32) -> i64 {
    let _guard = LOCK.lock();
    let Some(sock) = get(index) else {
        return -ENOTSOCK;
    };
    match sock.core.shutdown(how) {
        Ok(()) => {
            drop(_guard);
            crate::task::notify();
            0
        }
        Err(error) => map_err(error),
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
        let entries = epoll
            .interests
            .iter()
            .filter(|entry| entry.used)
            .count();
        crate::println!(
            "canq-ps: epoll id={slot} pid={} entries={entries}",
            epoll.pid
        );
    }
    let table = sockets();
    for slot in 0..MAX_SOCKETS {
        let s = &table[slot];
        if !s.core.used() {
            continue;
        }
        let mut path = [0u8; 64];
        let bound = s.core.path();
        let used = core::cmp::min(bound.len(), path.len());
        path[..used].copy_from_slice(&bound[..used]);
        let peer = s.core.peer();
        let peer = if peer == canq_kernel_core::unix_socket::NONE {
            NO_SOCKET as usize
        } else {
            peer
        };
        crate::println!(
            "canq-ps: sock id={slot} state={} path_len={} path={:?} peer={} pending={} len={}",
            s.core.state_raw(),
            bound.len(),
            core::str::from_utf8(&path[..used]).unwrap_or("?"),
            peer,
            s.pending_len,
            s.core.ring_len()
        );
    }
}

/// Path a socket is bound to, if any.
pub fn bound_path(index: u16, out: &mut [u8; 108]) -> Option<usize> {
    let _guard = LOCK.lock();
    let sock = get(index)?;
    let path = sock.core.path();
    if path.is_empty() {
        return None;
    }
    let n = path.len();
    out[..n].copy_from_slice(path);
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
    let fd = fd as isize as usize;
    for epoll in epolls().iter_mut() {
        if !epoll.used || epoll.pid != pid {
            continue;
        }
        epoll.interests.remove_fd(fd);
    }
}

/// Control an epoll instance.  `op` is ADD=1, DEL=2, MOD=3.
pub fn epoll_ctl(index: u16, op: u64, fd: i32, events: u32, data: u64) -> i64 {
    if op > u32::MAX as u64 {
        return -EINVAL;
    }
    let _guard = LOCK.lock();
    if index as usize >= MAX_EPOLL || !epolls()[index as usize].used {
        return -9; // EBADF
    }
    let epoll = &mut epolls()[index as usize];
    match epoll
        .interests
        .ctl(op as u32, fd as isize as usize, events, data)
    {
        Ok(()) => 0,
        Err(error) => -(error as i64),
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
    for entry in epoll.interests.iter() {
        if entry.used && count < out.len() {
            out[count] = (entry.fd as isize as i32, entry.events, entry.data);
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
