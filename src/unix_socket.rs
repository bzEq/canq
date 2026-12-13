//! AF_UNIX stream and datagram sockets.
//!
//! The implementation uses a fixed object pool with per-endpoint byte rings.
//! File-system socket names are tracked here; the VFS consults `path_bound`
//! so `stat`/`unlink` see the same namespace.  Ancillary `SCM_RIGHTS`
//! descriptors are carried as tokens owned by the `mm` layer.

use crate::sync::IrqSpinLock;

// Xorg, both D-Bus daemons, GVFS and their clients share this pool.  A full
// XFCE session exhausted the old 64 endpoints and GVFS reported EMFILE, so
// keep enough for the X client tree plus peer-to-peer GVFS connections.
const MAX_SOCKETS: usize = 256;
const RING_CAP: usize = 16 * 1024;
const MAX_BACKLOG: usize = 8;
const MAX_PACKETS: usize = 8;
const PACKET_CAP: usize = 512;
const MAX_CTRL: usize = 8;
const MAX_FDS: usize = 4;
const MAX_TOKENS: usize = MAX_PACKETS * MAX_FDS + MAX_CTRL * MAX_FDS;
const PATH_MAX: usize = 108;

const EBADF: isize = -9;
const EAGAIN: isize = -11;
const EEXIST: isize = -17;
const EINVAL: isize = -22;
const EMFILE: isize = -24;
const ENOSPC: isize = -28;
const EPIPE: isize = -32;
const ECONNREFUSED: isize = -111;

const NONE: usize = usize::MAX;

pub const AF_UNIX: u16 = 1;
pub const SOCK_STREAM: u32 = 1;
pub const SOCK_DGRAM: u32 = 2;
pub const SOCK_SEQPACKET: u32 = 5;
pub const SOCK_NONBLOCK: u32 = 0x800;

#[derive(Clone, Copy)]
struct Ring {
    buf: [u8; RING_CAP],
    read: usize,
    write: usize,
    count: usize,
}

const EMPTY_RING: Ring = Ring {
    buf: [0; RING_CAP],
    read: 0,
    write: 0,
    count: 0,
};

#[derive(Clone, Copy)]
struct Packet {
    used: bool,
    len: usize,
    data: [u8; PACKET_CAP],
    from_len: usize,
    from: [u8; PATH_MAX],
    fds: [usize; MAX_FDS],
    fd_count: usize,
}

const EMPTY_PACKET: Packet = Packet {
    used: false,
    len: 0,
    data: [0; PACKET_CAP],
    from_len: 0,
    from: [0; PATH_MAX],
    fds: [0; MAX_FDS],
    fd_count: 0,
};

#[derive(Clone, Copy)]
struct Ctrl {
    used: bool,
    seq: u64,
    fds: [usize; MAX_FDS],
    fd_count: usize,
}

const EMPTY_CTRL: Ctrl = Ctrl {
    used: false,
    seq: 0,
    fds: [0; MAX_FDS],
    fd_count: 0,
};

#[derive(Clone, Copy)]
struct Socket {
    used: bool,
    kind: u32,
    refs: usize,
    bound: bool,
    path_len: usize,
    path: [u8; PATH_MAX],
    listening: bool,
    backlog: [usize; MAX_BACKLOG],
    backlog_len: usize,
    peer: usize,
    creator_pid: u32,
    peer_pid: u32,
    read_shut: bool,
    write_shut: bool,
    nonblock: bool,
    ring: Ring,
    read_seq: u64,
    write_seq: u64,
    packets: [Packet; MAX_PACKETS],
    packet_head: usize,
    packet_tail: usize,
    packet_count: usize,
    ctrls: [Ctrl; MAX_CTRL],
    ctrl_head: usize,
    ctrl_tail: usize,
    ctrl_count: usize,
}

const EMPTY_SOCKET: Socket = Socket {
    used: false,
    kind: 0,
    refs: 0,
    bound: false,
    path_len: 0,
    path: [0; PATH_MAX],
    listening: false,
    backlog: [NONE; MAX_BACKLOG],
    backlog_len: 0,
    peer: NONE,
    creator_pid: 0,
    peer_pid: 0,
    read_shut: false,
    write_shut: false,
    nonblock: false,
    ring: EMPTY_RING,
    read_seq: 0,
    write_seq: 0,
    packets: [EMPTY_PACKET; MAX_PACKETS],
    packet_head: 0,
    packet_tail: 0,
    packet_count: 0,
    ctrls: [EMPTY_CTRL; MAX_CTRL],
    ctrl_head: 0,
    ctrl_tail: 0,
    ctrl_count: 0,
};

static SOCKETS: IrqSpinLock<[Socket; MAX_SOCKETS]> = IrqSpinLock::new([EMPTY_SOCKET; MAX_SOCKETS]);

fn valid_kind(kind: u32) -> bool {
    matches!(kind, SOCK_STREAM | SOCK_DGRAM | SOCK_SEQPACKET)
}

fn current_pid() -> u32 {
    let task = crate::sched::current_task();
    if task.is_null() {
        0
    } else {
        unsafe { (*task).tgid.load(core::sync::atomic::Ordering::Acquire) }
    }
}

/// Clear an endpoint in place.  Assigning `EMPTY_SOCKET` would build a
/// multi-kilobyte socket (including its byte ring) on the kernel stack.
#[inline(never)]
fn clear_socket(s: &mut Socket) {
    // `s` is a valid `&mut Socket`; every field accepts the all-zero pattern
    // except `peer`, which uses NONE as its empty sentinel.
    unsafe {
        core::ptr::write_bytes(
            s as *mut Socket as *mut u8,
            0,
            core::mem::size_of::<Socket>(),
        );
    }
    s.peer = NONE;
}

fn alloc_locked(table: &mut [Socket; MAX_SOCKETS], kind: u32) -> Option<usize> {
    let mut i = 0;
    while i < MAX_SOCKETS {
        if !table[i].used {
            let s = &mut table[i];
            clear_socket(s);
            s.used = true;
            s.kind = kind;
            s.refs = 1;
            s.creator_pid = current_pid();
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_path_locked(table: &[Socket; MAX_SOCKETS], path: &[u8], listening: bool) -> Option<usize> {
    let mut i = 0;
    while i < MAX_SOCKETS {
        if table[i].used
            && table[i].bound
            && table[i].path_len == path.len()
            && &table[i].path[..path.len()] == path
            && (!listening || table[i].listening)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn copy_path(src: &[u8]) -> Result<([u8; PATH_MAX], usize), isize> {
    if src.len() > PATH_MAX {
        return Err(EINVAL);
    }
    let mut path = [0u8; PATH_MAX];
    path[..src.len()].copy_from_slice(src);
    Ok((path, src.len()))
}

pub fn create(kind: u32, flags: u32) -> Result<usize, isize> {
    let kind = kind & 0xf;
    if !valid_kind(kind) {
        return Err(EINVAL);
    }
    let mut table = SOCKETS.lock();
    let index = alloc_locked(&mut table, kind).ok_or(EMFILE)?;
    let pid = current_pid();
    table[index].nonblock = flags & SOCK_NONBLOCK != 0;
    table[index].creator_pid = pid;
    table[index].peer_pid = pid;
    Ok(index)
}

pub fn create_pair(kind: u32, flags: u32) -> Result<(usize, usize), isize> {
    let kind = kind & 0xf;
    if !valid_kind(kind) {
        return Err(EINVAL);
    }
    let mut table = SOCKETS.lock();
    let a = alloc_locked(&mut table, kind).ok_or(EMFILE)?;
    let b = match alloc_locked(&mut table, kind) {
        Some(b) => b,
        None => {
            clear_socket(&mut table[a]);
            return Err(EMFILE);
        }
    };
    let pid = current_pid();
    for index in [a, b] {
        table[index].nonblock = flags & SOCK_NONBLOCK != 0;
        table[index].creator_pid = pid;
        table[index].peer_pid = pid;
    }
    table[a].peer = b;
    table[b].peer = a;
    Ok((a, b))
}

pub fn retain(index: usize) {
    let mut table = SOCKETS.lock();
    if index < MAX_SOCKETS && table[index].used {
        table[index].refs += 1;
    }
}

fn collect_tokens(sock: &Socket, out: &mut [usize; MAX_TOKENS]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < MAX_PACKETS {
        let packet = &sock.packets[i];
        if packet.used {
            let mut j = 0;
            while j < packet.fd_count && n < out.len() {
                out[n] = packet.fds[j];
                n += 1;
                j += 1;
            }
        }
        i += 1;
    }
    let mut i = 0;
    while i < MAX_CTRL {
        let ctrl = &sock.ctrls[i];
        if ctrl.used {
            let mut j = 0;
            while j < ctrl.fd_count && n < out.len() {
                out[n] = ctrl.fds[j];
                n += 1;
                j += 1;
            }
        }
        i += 1;
    }
    n
}

fn drop_tokens(fds: &[usize], count: usize) {
    let mut i = 0;
    while i < count {
        crate::mm::scm_release(fds[i]);
        i += 1;
    }
}

pub fn release(index: usize) {
    let mut tokens = [0usize; MAX_TOKENS];
    let count;
    {
        let mut table = SOCKETS.lock();
        if index >= MAX_SOCKETS || !table[index].used {
            return;
        }
        table[index].refs = table[index].refs.saturating_sub(1);
        if table[index].refs != 0 {
            return;
        }
        let peer = table[index].peer;
        let listening = table[index].listening;
        let backlog = table[index].backlog;
        let backlog_len = table[index].backlog_len;
        count = collect_tokens(&table[index], &mut tokens);
        clear_socket(&mut table[index]);
        if peer < MAX_SOCKETS && table[peer].used {
            table[peer].peer = NONE;
        }
        if listening {
            let mut n = 0;
            while n < backlog_len {
                let pending = backlog[n];
                if pending < MAX_SOCKETS {
                    table[pending].used = false;
                }
                n += 1;
            }
        }
    }
    drop_tokens(&tokens, count);
}

pub fn path_bound(path: &[u8]) -> bool {
    let table = SOCKETS.lock();
    find_path_locked(&table, path, false).is_some()
}

/// Remove a file-system binding, as `unlink(2)` does.
pub fn unbind(path: &[u8]) -> bool {
    let mut table = SOCKETS.lock();
    if let Some(index) = find_path_locked(&table, path, false) {
        table[index].bound = false;
        table[index].path_len = 0;
        return true;
    }
    false
}


pub fn kind(index: usize) -> Option<u32> {
    let table = SOCKETS.lock();
    if index < MAX_SOCKETS && table[index].used {
        Some(table[index].kind)
    } else {
        None
    }
}

pub fn set_nonblock(index: usize, nonblock: bool) {
    let mut table = SOCKETS.lock();
    if index < MAX_SOCKETS && table[index].used {
        table[index].nonblock = nonblock;
    }
}

pub fn nonblock(index: usize) -> bool {
    let table = SOCKETS.lock();
    index < MAX_SOCKETS && table[index].used && table[index].nonblock
}

pub fn bind(index: usize, path: &[u8]) -> Result<(), isize> {
    let (path, path_len) = copy_path(path)?;
    let mut table = SOCKETS.lock();
    if index >= MAX_SOCKETS || !table[index].used {
        return Err(EBADF);
    }
    if table[index].bound || table[index].listening {
        return Err(EINVAL);
    }
    if find_path_locked(&table, &path[..path_len], false).is_some() {
        return Err(EEXIST);
    }
    table[index].path = path;
    table[index].path_len = path_len;
    table[index].bound = true;
    Ok(())
}

pub fn listen(index: usize, backlog: usize) -> Result<(), isize> {
    let mut table = SOCKETS.lock();
    if index >= MAX_SOCKETS || !table[index].used {
        return Err(EBADF);
    }
    if table[index].kind != SOCK_STREAM && table[index].kind != SOCK_SEQPACKET {
        return Err(EINVAL);
    }
    table[index].listening = true;
    table[index].backlog_len = 0;
    let _ = backlog;
    Ok(())
}

pub fn connect(index: usize, path: &[u8]) -> Result<(), isize> {
    let (path, path_len) = copy_path(path)?;
    let mut table = SOCKETS.lock();
    if index >= MAX_SOCKETS || !table[index].used {
        return Err(EBADF);
    }
    let datagram = table[index].kind == SOCK_DGRAM;
    let listener = find_path_locked(&table, &path[..path_len], !datagram)
        .ok_or(ECONNREFUSED)?;
    if table[index].kind != table[listener].kind {
        return Err(ECONNREFUSED);
    }
    if datagram {
        table[index].peer = listener;
        table[index].peer_pid = table[listener].creator_pid;
        return Ok(());
    }
    if table[listener].backlog_len == MAX_BACKLOG {
        return Err(EAGAIN);
    }
    let kind = table[index].kind;
    let server = alloc_locked(&mut table, kind).ok_or(EMFILE)?;
    table[server].peer = index;
    table[server].peer_pid = table[index].creator_pid;
    table[index].peer = server;
    table[index].peer_pid = table[listener].creator_pid;
    let slot = table[listener].backlog_len;
    table[listener].backlog[slot] = server;
    table[listener].backlog_len += 1;
    Ok(())
}

pub fn accept(index: usize) -> Result<usize, isize> {
    let mut table = SOCKETS.lock();
    if index >= MAX_SOCKETS || !table[index].used {
        return Err(EBADF);
    }
    if !table[index].listening {
        return Err(EINVAL);
    }
    if table[index].backlog_len == 0 {
        return Err(EAGAIN);
    }
    let server = table[index].backlog[0];
    let mut i = 1;
    while i < table[index].backlog_len {
        table[index].backlog[i - 1] = table[index].backlog[i];
        i += 1;
    }
    table[index].backlog_len -= 1;
    table[server].nonblock = table[index].nonblock;
    Ok(server)
}

fn ring_write(ring: &mut Ring, src: &[u8]) -> usize {
    let free = RING_CAP - ring.count;
    let n = core::cmp::min(src.len(), free);
    let mut done = 0;
    while done < n {
        ring.buf[ring.write] = src[done];
        ring.write = (ring.write + 1) % RING_CAP;
        done += 1;
    }
    ring.count += n;
    n
}

fn ring_read(ring: &mut Ring, dst: &mut [u8]) -> usize {
    let n = core::cmp::min(dst.len(), ring.count);
    let mut done = 0;
    while done < n {
        dst[done] = ring.buf[ring.read];
        ring.read = (ring.read + 1) % RING_CAP;
        done += 1;
    }
    ring.count -= n;
    n
}

/// Write stream data (and optional ancillary fds) to `index`'s peer.
pub fn write(index: usize, src: &[u8]) -> Result<usize, isize> {
    write_msg(index, src, &[], 0)
}

/// True when the endpoint is a datagram socket.  Stream sockets may return
/// short writes for oversized messages; datagrams must stay atomic.
pub fn is_datagram(index: usize) -> bool {
    let table = SOCKETS.lock();
    index < MAX_SOCKETS && table[index].used && table[index].kind == SOCK_DGRAM
}

pub fn write_msg(
    index: usize,
    src: &[u8],
    fds: &[usize],
    fd_count: usize,
) -> Result<usize, isize> {
    let mut table = SOCKETS.lock();
    if index >= MAX_SOCKETS || !table[index].used {
        return Err(EBADF);
    }
    if table[index].write_shut {
        return Err(EPIPE);
    }
    if table[index].kind == SOCK_DGRAM {
        let target = table[index].peer;
        if target == NONE || target >= MAX_SOCKETS || !table[target].used {
            return Err(ECONNREFUSED);
        }
        return enqueue_packet(&mut table, index, target, src, fds, fd_count);
    }
    let peer = table[index].peer;
    if peer == NONE || peer >= MAX_SOCKETS || !table[peer].used {
        return Err(EPIPE);
    }
    if fd_count != 0 {
        if table[peer].ctrl_count == MAX_CTRL {
            return Err(EAGAIN);
        }
        if src.len() > RING_CAP - table[peer].ring.count {
            return Err(EAGAIN);
        }
    }
    let n = ring_write(&mut table[peer].ring, src);
    if n == 0 {
        return Err(EAGAIN);
    }
    table[peer].write_seq += n as u64;
    if fd_count != 0 {
        let seq = table[peer].write_seq;
        let slot = table[peer].ctrl_tail;
        table[peer].ctrls[slot] = Ctrl {
            used: true,
            seq,
            fds: [0; MAX_FDS],
            fd_count,
        };
        table[peer].ctrls[slot].fds[..fd_count].copy_from_slice(&fds[..fd_count]);
        table[peer].ctrl_tail = (slot + 1) % MAX_CTRL;
        table[peer].ctrl_count += 1;
    }
    Ok(n)
}

fn enqueue_packet(
    table: &mut [Socket; MAX_SOCKETS],
    from: usize,
    target: usize,
    src: &[u8],
    fds: &[usize],
    fd_count: usize,
) -> Result<usize, isize> {
    if table[target].packet_count == MAX_PACKETS {
        return Err(EAGAIN);
    }
    if src.len() > PACKET_CAP {
        return Err(ENOSPC);
    }
    let slot = table[target].packet_tail;
    table[target].packets[slot] = Packet {
        used: true,
        len: src.len(),
        data: [0; PACKET_CAP],
        from_len: table[from].path_len,
        from: table[from].path,
        fds: [0; MAX_FDS],
        fd_count,
    };
    table[target].packets[slot].data[..src.len()].copy_from_slice(src);
    table[target].packets[slot].fds[..fd_count].copy_from_slice(&fds[..fd_count]);
    table[target].packet_tail = (slot + 1) % MAX_PACKETS;
    table[target].packet_count += 1;
    Ok(src.len())
}

pub fn sendto(
    index: usize,
    src: &[u8],
    path: Option<&[u8]>,
    fds: &[usize],
    fd_count: usize,
) -> Result<usize, isize> {
    {
        let table = SOCKETS.lock();
        if index >= MAX_SOCKETS || !table[index].used {
            return Err(EBADF);
        }
        if table[index].kind != SOCK_DGRAM && path.is_some() {
            return Err(EINVAL);
        }
        if table[index].kind != SOCK_DGRAM {
            drop(table);
            return write_msg(index, src, fds, fd_count);
        }
    }
    let mut table = SOCKETS.lock();
    let target = if let Some(path) = path {
        find_path_locked(&table, path, false).ok_or(ECONNREFUSED)?
    } else {
        let peer = table[index].peer;
        if peer == NONE || peer >= MAX_SOCKETS || !table[peer].used {
            return Err(ECONNREFUSED);
        }
        peer
    };
    enqueue_packet(&mut table, index, target, src, fds, fd_count)
}

/// Read stream bytes and return the ancillary tokens attached to the range.
pub fn read(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    let mut freed = [0usize; MAX_TOKENS];
    let freed_count;
    let n = {
        let mut table = SOCKETS.lock();
        if index >= MAX_SOCKETS || !table[index].used {
            return Err(EBADF);
        }
        if table[index].read_shut {
            return Ok(0);
        }
        if table[index].kind == SOCK_DGRAM {
            return Err(EINVAL);
        }
        let n = ring_read(&mut table[index].ring, dst);
        if n == 0 {
            let peer = table[index].peer;
            if peer == NONE || peer >= MAX_SOCKETS || !table[peer].used {
                return Ok(0);
            }
            if table[index].kind == SOCK_STREAM && table[peer].write_shut {
                return Ok(0);
            }
            return Err(EAGAIN);
        }
        table[index].read_seq += n as u64;
        freed_count = discard_ready_ctrls(&mut table[index], &mut freed);
        n
    };
    drop_tokens(&freed, freed_count);
    Ok(n)
}

fn discard_ready_ctrls(sock: &mut Socket, out: &mut [usize; MAX_TOKENS]) -> usize {
    let mut count = 0usize;
    while sock.ctrl_count != 0 {
        let ctrl = sock.ctrls[sock.ctrl_head];
        if ctrl.seq > sock.read_seq {
            break;
        }
        let mut j = 0;
        while j < ctrl.fd_count && count < out.len() {
            out[count] = ctrl.fds[j];
            count += 1;
            j += 1;
        }
        let head = sock.ctrl_head;
        sock.ctrls[head] = EMPTY_CTRL;
        sock.ctrl_head = (head + 1) % MAX_CTRL;
        sock.ctrl_count -= 1;
    }
    count
}

/// Read a stream/datagram message and collect ancillary fds plus sender
/// address.  The caller installs the fd tokens into its descriptor table.
pub fn recv(
    index: usize,
    dst: &mut [u8],
    fds: &mut [usize; MAX_FDS],
) -> Result<(usize, usize, usize, [u8; PATH_MAX], usize), isize> {
    let mut table = SOCKETS.lock();
    if index >= MAX_SOCKETS || !table[index].used {
        return Err(EBADF);
    }
    if table[index].read_shut {
        return Ok((0, 0, 0, [0; PATH_MAX], 0));
    }
    if table[index].kind == SOCK_DGRAM {
        if table[index].packet_count == 0 {
            return Err(EAGAIN);
        }
        let slot = table[index].packet_head;
        let packet = table[index].packets[slot];
        let n = core::cmp::min(dst.len(), packet.len);
        dst[..n].copy_from_slice(&packet.data[..n]);
        fds[..packet.fd_count].copy_from_slice(&packet.fds[..packet.fd_count]);
        table[index].packets[slot] = EMPTY_PACKET;
        table[index].packet_head = (slot + 1) % MAX_PACKETS;
        table[index].packet_count -= 1;
        return Ok((n, packet.fd_count, packet.from_len, packet.from, 0));
    }
    let n = ring_read(&mut table[index].ring, dst);
    if n == 0 {
        let peer = table[index].peer;
        if peer == NONE || peer >= MAX_SOCKETS || !table[peer].used {
            return Ok((0, 0, 0, [0; PATH_MAX], 0));
        }
        return Err(EAGAIN);
    }
    table[index].read_seq += n as u64;
    let mut fd_count = 0;
    if table[index].ctrl_count != 0 {
        let ctrl = table[index].ctrls[table[index].ctrl_head];
        if ctrl.seq <= table[index].read_seq {
            fds[..ctrl.fd_count].copy_from_slice(&ctrl.fds[..ctrl.fd_count]);
            fd_count = ctrl.fd_count;
            let head = table[index].ctrl_head;
            table[index].ctrls[head] = EMPTY_CTRL;
            table[index].ctrl_head = (head + 1) % MAX_CTRL;
            table[index].ctrl_count -= 1;
        }
    }
    Ok((n, fd_count, 0, [0; PATH_MAX], 0))
}

pub fn shutdown(index: usize, how: usize) -> Result<(), isize> {
    let mut table = SOCKETS.lock();
    if index >= MAX_SOCKETS || !table[index].used {
        return Err(EBADF);
    }
    match how {
        0 => table[index].read_shut = true,
        1 => table[index].write_shut = true,
        2 => {
            table[index].read_shut = true;
            table[index].write_shut = true;
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

pub fn poll(index: usize, events: u16) -> u16 {
    const POLLIN: u16 = canq_common::poll::POLLIN;
    const POLLOUT: u16 = canq_common::poll::POLLOUT;
    const POLLERR: u16 = canq_common::poll::POLLERR;
    const POLLHUP: u16 = canq_common::poll::POLLHUP;
    let table = SOCKETS.lock();
    if index >= MAX_SOCKETS || !table[index].used {
        return POLLERR;
    }
    let mut revents = 0;
    if table[index].listening {
        if table[index].backlog_len != 0 {
            revents |= POLLIN;
        }
    } else if table[index].kind == SOCK_DGRAM {
        if table[index].packet_count != 0 {
            revents |= POLLIN;
        }
        revents |= POLLOUT;
    } else {
        if table[index].read_shut {
            revents |= POLLIN;
        } else if table[index].ring.count != 0 {
            revents |= POLLIN;
        } else {
            let peer = table[index].peer;
            if peer == NONE || peer >= MAX_SOCKETS || !table[peer].used {
                revents |= POLLIN | POLLHUP;
            }
        }
        if table[index].write_shut {
            revents |= POLLERR;
        } else {
            let peer = table[index].peer;
            if peer != NONE
                && peer < MAX_SOCKETS
                && table[peer].used
                && table[peer].ring.count < RING_CAP
            {
                revents |= POLLOUT;
            }
        }
    }
    revents & (events | POLLIN | POLLOUT | POLLERR | POLLHUP)
}

pub fn path(index: usize) -> Option<([u8; PATH_MAX], usize)> {
    let table = SOCKETS.lock();
    if index < MAX_SOCKETS && table[index].used {
        Some((table[index].path, table[index].path_len))
    } else {
        None
    }
}

pub fn peer_path(index: usize) -> Option<([u8; PATH_MAX], usize)> {
    let table = SOCKETS.lock();
    if index >= MAX_SOCKETS || !table[index].used {
        return None;
    }
    let peer = table[index].peer;
    if peer < MAX_SOCKETS && table[peer].used {
        Some((table[peer].path, table[peer].path_len))
    } else {
        Some(([0; PATH_MAX], 0))
    }
}

pub fn peer_cred(index: usize) -> (u32, u32, u32) {
    let table = SOCKETS.lock();
    if index < MAX_SOCKETS && table[index].used {
        (table[index].peer_pid, 0, 0)
    } else {
        (0, 0, 0)
    }
}

