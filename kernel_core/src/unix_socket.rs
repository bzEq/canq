//! Shared AF_UNIX endpoint semantics.
//!
//! Each kernel owns its fixed socket table, descriptor/refcount bookkeeping,
//! accept queues, ancillary-data queues and wakeups.  The endpoint kind/state
//! machine, path binding, stream ring transfers, shutdown flags and poll
//! readiness live here so the two ports cannot drift apart.

use crate::poll::{POLLERR, POLLHUP, POLLIN, POLLOUT};
use canq_common::ring::ByteRing;
use crate::syscall::{Errno, EAGAIN, EBADF, EINVAL, EISCONN, ENOTCONN, EPIPE};

pub const AF_UNIX: u16 = 1;
pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;
pub const SOCK_SEQPACKET: u32 = 5;
pub const SOCK_NONBLOCK: u32 = 0x800;
pub const SOCK_CLOEXEC: u32 = 0x8_0000;
pub const SOCK_TYPE_MASK: u32 = 0xf;
pub const UNIX_PATH_MAX: usize = 108;
pub const MAX_BACKLOG: usize = 8;

pub const SHUT_RD: u32 = 0;
pub const SHUT_WR: u32 = 1;
pub const SHUT_RDWR: u32 = 2;

pub const NONE: usize = usize::MAX;

/// Validated socket type (`SOCK_STREAM`/`SOCK_DGRAM`/`SOCK_SEQPACKET`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketKind(u8);

impl SocketKind {
    pub const STREAM: Self = Self(SOCK_STREAM as u8);
    pub const DATAGRAM: Self = Self(SOCK_DGRAM as u8);
    pub const SEQPACKET: Self = Self(SOCK_SEQPACKET as u8);

    pub const fn from_raw(kind: u32) -> Option<Self> {
        match kind & SOCK_TYPE_MASK {
            SOCK_STREAM => Some(Self::STREAM),
            SOCK_DGRAM => Some(Self::DATAGRAM),
            SOCK_SEQPACKET => Some(Self::SEQPACKET),
            _ => None,
        }
    }

    pub const fn raw(self) -> u32 {
        self.0 as u32
    }

    pub const fn is_stream(self) -> bool {
        self.0 == SOCK_STREAM as u8
    }

    pub const fn is_datagram(self) -> bool {
        self.0 == SOCK_DGRAM as u8
    }

    pub const fn can_listen(self) -> bool {
        !self.is_datagram()
    }
}

/// Endpoint lifecycle state.  Numeric values match the x86 diagnostic dump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketState(u8);

impl SocketState {
    pub const UNBOUND: Self = Self(0);
    pub const BOUND: Self = Self(1);
    pub const LISTENING: Self = Self(2);
    pub const CONNECTED: Self = Self(3);

    pub const fn raw(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Copy)]
struct SocketPath {
    bytes: [u8; UNIX_PATH_MAX],
    len: u8,
}

impl SocketPath {
    const EMPTY: Self = Self {
        bytes: [0; UNIX_PATH_MAX],
        len: 0,
    };

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    fn set(&mut self, path: &[u8]) -> Result<(), Errno> {
        if path.len() > UNIX_PATH_MAX {
            return Err(EINVAL);
        }
        self.bytes.fill(0);
        self.bytes[..path.len()].copy_from_slice(path);
        self.len = path.len() as u8;
        Ok(())
    }

    fn clear(&mut self) {
        self.bytes = [0; UNIX_PATH_MAX];
        self.len = 0;
    }
}

/// Shared state of one AF_UNIX endpoint, embedded in each kernel's socket
/// table entry.
#[derive(Clone, Copy)]
pub struct UnixSocket<const CAP: usize> {
    used: bool,
    kind: SocketKind,
    state: SocketState,
    bound: bool,
    path: SocketPath,
    peer: usize,
    read_shut: bool,
    write_shut: bool,
    ring: ByteRing<CAP>,
}

impl<const CAP: usize> UnixSocket<CAP> {
    pub const EMPTY: Self = Self {
        used: false,
        kind: SocketKind::STREAM,
        state: SocketState::UNBOUND,
        bound: false,
        path: SocketPath::EMPTY,
        peer: NONE,
        read_shut: false,
        write_shut: false,
        ring: ByteRing::new(),
    };

    /// Reset all endpoint state without building a large temporary value.
    pub fn reset(&mut self) {
        self.used = false;
        self.kind = SocketKind::STREAM;
        self.state = SocketState::UNBOUND;
        self.bound = false;
        self.path.clear();
        self.peer = NONE;
        self.read_shut = false;
        self.write_shut = false;
        self.ring.clear();
    }

    /// Initialize an empty slot for a freshly created endpoint.
    pub fn open(&mut self, kind: SocketKind) {
        self.reset();
        self.used = true;
        self.kind = kind;
    }

    pub const fn used(&self) -> bool {
        self.used
    }

    pub const fn kind(&self) -> SocketKind {
        self.kind
    }

    pub const fn state(&self) -> SocketState {
        self.state
    }

    pub const fn state_raw(&self) -> u8 {
        self.state.raw()
    }

    pub const fn peer(&self) -> usize {
        self.peer
    }

    pub const fn read_shut(&self) -> bool {
        self.read_shut
    }

    pub const fn write_shut(&self) -> bool {
        self.write_shut
    }

    pub fn path(&self) -> &[u8] {
        self.path.as_bytes()
    }

    pub const fn is_path_bound(&self) -> bool {
        self.bound
    }

    pub fn path_matches(&self, path: &[u8], listening_only: bool) -> bool {
        self.bound
            && self.path.as_bytes() == path
            && (!listening_only || self.state == SocketState::LISTENING)
    }

    pub const fn ring_len(&self) -> usize {
        self.ring.len()
    }

    pub const fn ring_free(&self) -> usize {
        self.ring.free()
    }

    pub const fn ring_is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    pub fn ring_read(&mut self, dst: &mut [u8]) -> usize {
        self.ring.read(dst)
    }

    pub fn ring_write(&mut self, src: &[u8]) -> usize {
        self.ring.write(src)
    }

    pub fn validate_bind(&self, path: &[u8]) -> Result<(), Errno> {
        if path.len() > UNIX_PATH_MAX || self.bound || self.state != SocketState::UNBOUND {
            return Err(EINVAL);
        }
        Ok(())
    }

    /// Bind an unbound endpoint to a filesystem/abstract name.  Duplicate
    /// name detection against the other table entries stays with the caller.
    pub fn bind_path(&mut self, path: &[u8]) -> Result<(), Errno> {
        self.validate_bind(path)?;
        self.path.set(path)?;
        self.bound = true;
        self.state = SocketState::BOUND;
        Ok(())
    }

    /// Remove the namespace binding (as `unlink(2)` does), keeping the
    /// endpoint itself alive.
    pub fn clear_binding(&mut self) {
        self.bound = false;
        self.path.clear();
        if self.state == SocketState::BOUND {
            self.state = SocketState::UNBOUND;
        }
    }

    pub fn validate_listen(&self) -> Result<(), Errno> {
        if !self.kind.can_listen() {
            return Err(EINVAL);
        }
        match self.state {
            SocketState::BOUND | SocketState::LISTENING => Ok(()),
            _ => Err(EINVAL),
        }
    }

    pub fn mark_listening(&mut self) {
        self.state = SocketState::LISTENING;
    }

    pub fn validate_accept(&self) -> Result<(), Errno> {
        if self.state == SocketState::LISTENING {
            Ok(())
        } else {
            Err(EINVAL)
        }
    }

    /// Validate a connect request before the listener lookup.
    pub fn validate_connect(&self) -> Result<(), Errno> {
        if self.kind.is_datagram() {
            return Ok(());
        }
        match self.state {
            SocketState::CONNECTED => Err(EISCONN),
            SocketState::LISTENING => Err(EINVAL),
            _ => Ok(()),
        }
    }

    /// Complete a connection to `peer` (client, accepted server or dgram
    /// target).  The namespace binding, if any, is retained.
    pub fn connect_peer(&mut self, peer: usize) {
        self.peer = peer;
        self.state = SocketState::CONNECTED;
    }

    /// Mark both ends of a freshly allocated socketpair connected.
    pub fn pair_with(&mut self, peer: usize) {
        self.connect_peer(peer);
    }

    /// Detach the peer reference when the other endpoint closes.
    pub fn detach_peer(&mut self) {
        self.peer = NONE;
    }

    /// Mark an unbound/listening entry free without releasing external
    /// ancillary state (used by listener backlog cleanup).
    pub fn mark_unused(&mut self) {
        self.used = false;
    }

    pub fn shutdown(&mut self, how: u32) -> Result<(), Errno> {
        match how {
            SHUT_RD => self.read_shut = true,
            SHUT_WR => self.write_shut = true,
            SHUT_RDWR => {
                self.read_shut = true;
                self.write_shut = true;
            }
            _ => return Err(EINVAL),
        }
        Ok(())
    }

    /// Readiness mask for `poll`/`epoll`.  `ready` carries the table-level
    /// facts (accept and datagram queues, peer existence and peer ring space)
    /// that the caller computes while holding its socket-table lock.
    pub fn poll_events(&self, requested: u16, ready: SocketReady) -> u16 {
        if !self.used {
            return POLLERR;
        }
        let mut revents = 0u16;
        if self.kind.is_datagram() {
            if ready.datagram_pending && requested & POLLIN != 0 {
                revents |= POLLIN;
            }
            if self.write_shut {
                revents |= POLLERR;
            } else if requested & POLLOUT != 0 {
                revents |= POLLOUT;
            }
        } else if self.state == SocketState::LISTENING {
            if ready.accept_pending && requested & POLLIN != 0 {
                revents |= POLLIN;
            }
            if self.write_shut {
                revents |= POLLERR;
            }
        } else if self.state == SocketState::CONNECTED {
            let readable = self.read_shut
                || !self.ring.is_empty()
                || !ready.peer_present
                || ready.peer_write_shut;
            if readable && requested & POLLIN != 0 {
                revents |= POLLIN;
            }
            if !ready.peer_present {
                revents |= POLLHUP;
            }
            if self.write_shut {
                revents |= POLLERR;
            } else if ready.peer_present && ready.peer_writable && requested & POLLOUT != 0 {
                revents |= POLLOUT;
            }
        } else {
            if (self.read_shut || !self.ring.is_empty()) && requested & POLLIN != 0 {
                revents |= POLLIN;
            }
            if !ready.peer_present {
                revents |= POLLHUP;
            }
            if self.write_shut {
                revents |= POLLERR;
            }
        }
        revents & (requested | POLLERR | POLLHUP)
    }
}

impl<const CAP: usize> Default for UnixSocket<CAP> {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Table-level readiness facts needed by `UnixSocket::poll_events`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketReady {
    pub accept_pending: bool,
    pub datagram_pending: bool,
    pub peer_present: bool,
    pub peer_write_shut: bool,
    pub peer_writable: bool,
}

/// Access the shared endpoint embedded in a per-kernel socket table entry.
pub trait SocketTableEntry<const CAP: usize> {
    fn socket(&self) -> &UnixSocket<CAP>;
    fn socket_mut(&mut self) -> &mut UnixSocket<CAP>;
}

fn split_table<'a, const CAP: usize, S: SocketTableEntry<CAP>>(
    table: &'a mut [S],
    a: usize,
    b: usize,
) -> Option<(&'a mut UnixSocket<CAP>, &'a mut UnixSocket<CAP>)> {
    if a == b || a >= table.len() || b >= table.len() {
        return None;
    }
    if a < b {
        let (left, right) = table.split_at_mut(b);
        Some((left[a].socket_mut(), right[0].socket_mut()))
    } else {
        let (left, right) = table.split_at_mut(a);
        Some((right[0].socket_mut(), left[b].socket_mut()))
    }
}

/// Copy stream bytes into the peer's receive ring.
///
/// Returns `EPIPE` when the peer is gone, `ENOTCONN` when the sender is not
/// connected, `EAGAIN` when no byte fits, and otherwise the accepted count.
/// `all_or_nothing` is used by messages that carry ancillary descriptors so
/// the control record and payload cannot be split across calls.
pub fn stream_send<const CAP: usize, S: SocketTableEntry<CAP>>(
    table: &mut [S],
    index: usize,
    src: &[u8],
    all_or_nothing: bool,
) -> Result<usize, Errno> {
    let sender = table.get(index).ok_or(EBADF)?.socket();
    if !sender.used() {
        return Err(EBADF);
    }
    if sender.kind().is_datagram() {
        return Err(EINVAL);
    }
    if sender.state() != SocketState::CONNECTED {
        return Err(ENOTCONN);
    }
    if sender.write_shut() {
        return Err(EPIPE);
    }
    let peer = sender.peer();
    if peer == NONE || peer >= table.len() || !table[peer].socket().used() {
        return Err(EPIPE);
    }
    let (_sender, peer_sock) = split_table(table, index, peer).ok_or(EPIPE)?;
    if all_or_nothing && src.len() > peer_sock.ring_free() {
        return Err(EAGAIN);
    }
    let n = peer_sock.ring_write(src);
    if n == 0 {
        return Err(EAGAIN);
    }
    Ok(n)
}

/// Read stream bytes from the endpoint's receive ring, applying EOF and
/// would-block rules from the shared state machine.
pub fn stream_recv<const CAP: usize, S: SocketTableEntry<CAP>>(
    table: &mut [S],
    index: usize,
    dst: &mut [u8],
) -> Result<usize, Errno> {
    let receiver = table.get(index).ok_or(EBADF)?.socket();
    if !receiver.used() {
        return Err(EBADF);
    }
    if receiver.kind().is_datagram() {
        return Err(EINVAL);
    }
    if receiver.state() != SocketState::CONNECTED {
        return Err(ENOTCONN);
    }
    if receiver.read_shut() {
        return Ok(0);
    }
    let n = table[index].socket_mut().ring_read(dst);
    if n > 0 {
        return Ok(n);
    }
    let receiver = table[index].socket();
    let peer = receiver.peer();
    if peer < table.len() && peer != NONE && table[peer].socket().used() {
        if receiver.kind().is_stream() && table[peer].socket().write_shut() {
            return Ok(0);
        }
        return Err(EAGAIN);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct MockSocket<const CAP: usize> {
        core: UnixSocket<CAP>,
    }

    impl<const CAP: usize> SocketTableEntry<CAP> for MockSocket<CAP> {
        fn socket(&self) -> &UnixSocket<CAP> {
            &self.core
        }

        fn socket_mut(&mut self) -> &mut UnixSocket<CAP> {
            &mut self.core
        }
    }

    fn pair<const CAP: usize>() -> [MockSocket<CAP>; 2] {
        let mut table = [MockSocket {
            core: UnixSocket::EMPTY,
        }; 2];
        table[0].core.open(SocketKind::STREAM);
        table[1].core.open(SocketKind::STREAM);
        table[0].core.pair_with(1);
        table[1].core.pair_with(0);
        table
    }

    #[test]
    fn kinds_and_flags_parse() {
        assert_eq!(SocketKind::from_raw(SOCK_STREAM | SOCK_NONBLOCK), Some(SocketKind::STREAM));
        assert_eq!(SocketKind::from_raw(SOCK_DGRAM), Some(SocketKind::DATAGRAM));
        assert_eq!(SocketKind::from_raw(SOCK_SEQPACKET), Some(SocketKind::SEQPACKET));
        assert_eq!(SocketKind::from_raw(3), None);
        assert!(!SocketKind::DATAGRAM.can_listen());
        assert!(SocketKind::STREAM.can_listen());
    }

    #[test]
    fn bind_listen_and_connect_transitions() {
        let mut sock = UnixSocket::<16>::EMPTY;
        sock.open(SocketKind::STREAM);
        assert_eq!(sock.state(), SocketState::UNBOUND);
        sock.bind_path(b"/tmp/a").unwrap();
        assert_eq!(sock.state(), SocketState::BOUND);
        assert!(sock.path_matches(b"/tmp/a", false));
        assert!(!sock.path_matches(b"/tmp/a", true));
        assert_eq!(sock.bind_path(b"/tmp/b"), Err(EINVAL));
        sock.mark_listening();
        assert_eq!(sock.validate_accept(), Ok(()));
        assert!(sock.path_matches(b"/tmp/a", true));
        assert_eq!(sock.validate_connect(), Err(EINVAL));
        sock.connect_peer(7);
        assert_eq!(sock.state(), SocketState::CONNECTED);
        assert_eq!(sock.validate_connect(), Err(EISCONN));
        sock.clear_binding();
        assert!(!sock.is_path_bound());
        assert!(sock.path().is_empty());

        let mut dgram = UnixSocket::<16>::EMPTY;
        dgram.open(SocketKind::DATAGRAM);
        dgram.bind_path(b"/tmp/d").unwrap();
        assert_eq!(dgram.validate_listen(), Err(EINVAL));
        assert_eq!(dgram.validate_connect(), Ok(()));
        dgram.connect_peer(9);
        assert_eq!(dgram.peer(), 9);
        assert!(dgram.path_matches(b"/tmp/d", false));
        assert_eq!(dgram.validate_listen(), Err(EINVAL));
        assert_eq!(dgram.bind_path(b""), Err(EINVAL));
        assert_eq!(UnixSocket::<16>::EMPTY.shutdown(3), Err(EINVAL));
    }

    #[test]
    fn shutdown_flags_and_invalid_how() {
        let mut sock = UnixSocket::<16>::EMPTY;
        sock.open(SocketKind::STREAM);
        sock.shutdown(SHUT_RD).unwrap();
        assert!(sock.read_shut());
        assert!(!sock.write_shut());
        sock.shutdown(SHUT_WR).unwrap();
        assert!(sock.read_shut() && sock.write_shut());
        let mut other = UnixSocket::<16>::EMPTY;
        other.open(SocketKind::STREAM);
        other.shutdown(SHUT_RDWR).unwrap();
        assert!(other.read_shut() && other.write_shut());
        assert_eq!(other.shutdown(9), Err(EINVAL));
    }

    #[test]
    fn stream_transfer_and_eof() {
        let mut table = pair::<8>();
        let mut buf = [0u8; 4];
        assert_eq!(
            stream_send(&mut table, 0, b"hello", false),
            Ok(5)
        );
        assert_eq!(stream_recv(&mut table, 1, &mut buf), Ok(4));
        assert_eq!(&buf, b"hell");
        let mut rest = [0u8; 8];
        assert_eq!(stream_recv(&mut table, 1, &mut rest), Ok(1));
        assert_eq!(&rest[..1], b"o");
        assert_eq!(stream_recv(&mut table, 1, &mut rest), Err(EAGAIN));

        // Peer close detaches the endpoint, turning reads into EOF.
        table[0].core.reset();
        assert_eq!(stream_recv(&mut table, 1, &mut rest), Ok(0));
        assert_eq!(stream_send(&mut table, 1, b"x", false), Err(EPIPE));

        // A full ring rejects all-or-nothing sends and reports EAGAIN.
        let mut table = pair::<8>();
        assert_eq!(stream_send(&mut table, 0, b"12345678", false), Ok(8));
        assert_eq!(stream_send(&mut table, 0, b"x", false), Err(EAGAIN));
        assert_eq!(stream_send(&mut table, 0, b"xy", true), Err(EAGAIN));
        assert_eq!(stream_recv(&mut table, 1, &mut buf), Ok(4));
        assert_eq!(stream_send(&mut table, 0, b"ab", false), Ok(2));
        let mut fill = [0u8; 8];
        assert_eq!(stream_recv(&mut table, 1, &mut fill), Ok(6));
        assert_eq!(&fill[..6], b"5678ab");

        table[0].core.shutdown(SHUT_WR).unwrap();
        assert_eq!(stream_send(&mut table, 0, b"x", false), Err(EPIPE));
        let mut fresh = pair::<8>();
        fresh[0].core.shutdown(SHUT_WR).unwrap();
        assert_eq!(stream_recv(&mut fresh, 1, &mut buf), Ok(0));
    }

    #[test]
    fn stream_state_errors() {
        let mut table = [MockSocket {
            core: UnixSocket::<8>::EMPTY,
        }; 2];
        table[0].core.open(SocketKind::STREAM);
        table[1].core.open(SocketKind::STREAM);
        let mut buf = [0u8; 4];
        assert_eq!(stream_send(&mut table, 0, b"x", false), Err(ENOTCONN));
        assert_eq!(stream_recv(&mut table, 0, &mut buf), Err(ENOTCONN));
        assert_eq!(stream_send(&mut table, 9, b"x", false), Err(EBADF));
        table[0].core.connect_peer(1);
        table[1].core.connect_peer(0);
        table[1].core.shutdown(SHUT_RD).unwrap();
        assert_eq!(stream_recv(&mut table, 1, &mut buf), Ok(0));
    }

    #[test]
    fn poll_readiness_covers_modes() {
        let mut consumer = UnixSocket::<8>::EMPTY;
        consumer.open(SocketKind::STREAM);
        consumer.pair_with(1);
        let peer_ready = SocketReady {
            peer_present: true,
            peer_writable: true,
            ..SocketReady::default()
        };
        assert_eq!(consumer.poll_events(POLLIN | POLLOUT, peer_ready), POLLOUT);
        assert_eq!(consumer.ring_write(b"x"), 1);
        assert_eq!(
            consumer.poll_events(POLLIN | POLLOUT, peer_ready),
            POLLIN | POLLOUT
        );
        assert_eq!(
            consumer.poll_events(
                POLLIN,
                SocketReady {
                    peer_present: false,
                    ..SocketReady::default()
                }
            ),
            POLLIN | POLLHUP
        );

        let mut listener = UnixSocket::<8>::EMPTY;
        listener.open(SocketKind::STREAM);
        listener.bind_path(b"/tmp/l").unwrap();
        listener.mark_listening();
        assert_eq!(
            listener.poll_events(
                POLLIN,
                SocketReady {
                    accept_pending: true,
                    ..SocketReady::default()
                }
            ),
            POLLIN
        );

        let mut dgram = UnixSocket::<8>::EMPTY;
        dgram.open(SocketKind::DATAGRAM);
        assert_eq!(
            dgram.poll_events(
                POLLIN | POLLOUT,
                SocketReady {
                    datagram_pending: true,
                    ..SocketReady::default()
                }
            ),
            POLLIN | POLLOUT
        );
        dgram.shutdown(SHUT_WR).unwrap();
        assert_eq!(dgram.poll_events(POLLOUT, SocketReady::default()), POLLERR);

        let mut shut = UnixSocket::<8>::EMPTY;
        shut.open(SocketKind::STREAM);
        shut.pair_with(1);
        shut.shutdown(SHUT_WR).unwrap();
        assert_eq!(shut.poll_events(POLLOUT, peer_ready), POLLERR);
    }
}
