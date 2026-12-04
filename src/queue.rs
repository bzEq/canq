//! Fixed-capacity FIFO message queue of `usize` messages with blocking
//! send/recv.
//!
//! Classic Dijkstra bounded-buffer solution: two counting semaphores
//! (`empty` = free slots, `filled` = queued messages) guard a
//! mutex-protected ring buffer. The mutex is only ever held for the
//! ring bookkeeping — never across a blocking wait — so there is no
//! wait-while-holding deadlock, and `send`/`recv` block exactly when
//! the queue is full/empty.

use crate::sem::Semaphore;
use crate::sync::Mutex;

struct Ring<const N: usize> {
    buf: [usize; N],
    head: usize,
    tail: usize,
    count: usize,
}

pub struct MsgQueue<const N: usize> {
    empty: Semaphore,
    filled: Semaphore,
    ring: Mutex<Ring<N>>,
}

impl<const N: usize> MsgQueue<N> {
    pub const fn new() -> Self {
        Self {
            empty: Semaphore::new(N),
            filled: Semaphore::new(0),
            ring: Mutex::new(Ring {
                buf: [0; N],
                head: 0,
                tail: 0,
                count: 0,
            }),
        }
    }

    /// Block until there is free space, then enqueue `msg`.
    pub fn send(&self, msg: usize) {
        self.empty.wait();
        {
            let mut g = self.ring.lock();
            let tail = g.tail;
            g.buf[tail] = msg;
            g.tail = (tail + 1) % N;
            g.count += 1;
        }
        self.filled.post();
    }

    /// Block until a message is available, then dequeue it.
    pub fn recv(&self) -> usize {
        self.filled.wait();
        let msg = {
            let mut g = self.ring.lock();
            let head = g.head;
            let msg = g.buf[head];
            g.head = (head + 1) % N;
            g.count -= 1;
            msg
        };
        self.empty.post();
        msg
    }

    /// Number of queued messages (snapshot; inherently racy).
    pub fn len(&self) -> usize {
        let g = self.ring.lock();
        g.count
    }
}
