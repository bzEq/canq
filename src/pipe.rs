//! Small fixed-pool byte pipes for shell pipelines.

use crate::sync::IrqSpinLock;

/// Shell pipelines, GLib wakeup pipes and driver plumbing all share this
/// pool.  The old 32-pipe limit was exhausted by a long XFCE session.
const MAX_PIPES: usize = 128;
const CAPACITY: usize = 4096;
const EAGAIN: isize = -11;
const EPIPE: isize = -32;

#[derive(Clone, Copy)]
struct Pipe {
    used: bool,
    buf: [u8; CAPACITY],
    read: usize,
    write: usize,
    count: usize,
    readers: usize,
    writers: usize,
    nonblock: bool,
}

const EMPTY: Pipe = Pipe {
    used: false,
    buf: [0; CAPACITY],
    read: 0,
    write: 0,
    count: 0,
    readers: 0,
    writers: 0,
    nonblock: false,
};

static PIPES: IrqSpinLock<[Pipe; MAX_PIPES]> = IrqSpinLock::new([EMPTY; MAX_PIPES]);

pub fn create() -> Option<usize> {
    let mut pipes = PIPES.lock();
    let mut i = 0;
    while i < MAX_PIPES {
        if !pipes[i].used {
            pipes[i] = Pipe {
                used: true,
                readers: 1,
                writers: 1,
                ..EMPTY
            };
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Add a reference for a descriptor duplicated into another fd table.
pub fn retain(index: usize, read: bool) {
    let mut pipes = PIPES.lock();
    if index >= MAX_PIPES || !pipes[index].used {
        return;
    }
    if read {
        pipes[index].readers += 1;
    } else {
        pipes[index].writers += 1;
    }
}

pub fn release(index: usize, read: bool) {
    let mut pipes = PIPES.lock();
    if index >= MAX_PIPES || !pipes[index].used {
        return;
    }
    if read {
        pipes[index].readers = pipes[index].readers.saturating_sub(1);
    } else {
        pipes[index].writers = pipes[index].writers.saturating_sub(1);
    }
    if pipes[index].readers == 0 && pipes[index].writers == 0 {
        pipes[index].used = false;
        pipes[index].count = 0;
    }
}

pub fn set_nonblock(index: usize, nonblock: bool) {
    let mut pipes = PIPES.lock();
    if index < MAX_PIPES && pipes[index].used {
        pipes[index].nonblock = nonblock;
    }
}

pub fn nonblock(index: usize) -> bool {
    let pipes = PIPES.lock();
    index < MAX_PIPES && pipes[index].used && pipes[index].nonblock
}

pub fn read(index: usize, dst: &mut [u8]) -> Result<usize, isize> {
    let mut pipes = PIPES.lock();
    if index >= MAX_PIPES || !pipes[index].used {
        return Err(-2);
    }
    if pipes[index].count == 0 {
        return if pipes[index].writers == 0 {
            Ok(0)
        } else {
            Err(EAGAIN)
        };
    }
    let n = core::cmp::min(dst.len(), pipes[index].count);
    let mut done = 0;
    while done < n {
        let pos = pipes[index].read;
        dst[done] = pipes[index].buf[pos];
        pipes[index].read = (pos + 1) % CAPACITY;
        done += 1;
    }
    pipes[index].count -= n;
    Ok(n)
}

/// Readiness for `poll(2)`.  Returns `(ready, peer_gone)`; the caller maps
/// that to POLLIN/POLLOUT and POLLHUP/POLLERR.
pub fn poll(index: usize, read: bool) -> (bool, bool) {
    let pipes = PIPES.lock();
    if index >= MAX_PIPES || !pipes[index].used {
        return (false, true);
    }
    if read {
        (
            pipes[index].count != 0 || pipes[index].writers == 0,
            pipes[index].writers == 0,
        )
    } else {
        (
            pipes[index].readers != 0 && pipes[index].count < CAPACITY,
            pipes[index].readers == 0,
        )
    }
}

pub fn write(index: usize, src: &[u8]) -> Result<usize, isize> {
    let mut pipes = PIPES.lock();
    if index >= MAX_PIPES || !pipes[index].used {
        return Err(-2);
    }
    if pipes[index].readers == 0 {
        return Err(EPIPE);
    }
    let free = CAPACITY - pipes[index].count;
    if free == 0 {
        return Err(EAGAIN);
    }
    let n = core::cmp::min(src.len(), free);
    let mut done = 0;
    while done < n {
        let pos = pipes[index].write;
        pipes[index].buf[pos] = src[done];
        pipes[index].write = (pos + 1) % CAPACITY;
        done += 1;
    }
    pipes[index].count += n;
    Ok(n)
}
