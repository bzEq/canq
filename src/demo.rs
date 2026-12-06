//! A small application running on top of the canq RTOS API.
//!
//! This is canq's "hello world": unlike the self-tests (which validate
//! the kernel), this module is written the way an application would be —
//! using only the public RTOS surface:
//!
//! * three application tasks are spawned with `task_spawn` and reaped
//!   with `task_join`;
//! * the blinker paces its periodic work with `task_sleep` (timer
//!   driven, one-tick granularity);
//! * a one-shot timer alarm expires in the tick interrupt, and its
//!   callback posts a semaphore — the interrupt-safe handoff path;
//! * a producer/consumer pair exchanges messages through a bounded
//!   [`MsgQueue`]; more messages than capacity, so both `send` and
//!   `recv` block at least once;
//! * the demo is self-validating: [`run`] returns whether every service
//!   behaved, and the boot self-test folds that into its verdict.
//!
//! Printing: every `println!` takes the console lock, so concurrent
//! output from several tasks stays line-atomic. Timer callbacks must stay
//! short (they run on the timer bottom half), so the alarm is only
//! *reported* by the task that waited on the semaphore.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::queue::MsgQueue;
use crate::sched::{task_exit, task_join, task_spawn, PRIO_MED};
use crate::sem::Semaphore;
use crate::timers::{self, TimerSlot};
use crate::trap::{rdtime, TICK_INTERVAL};

/// Heartbeats the blinker prints, paced by `task_sleep`.
const HEARTBEATS: u32 = 5;
/// Messages the producer sends — more than the queue capacity, so the
/// producer blocks on a full queue and the consumer on an empty one.
const MESSAGES: usize = 6;
/// Ticks between heartbeats (10 ms each).
const BEAT_TICKS: u32 = 2;
/// Ticks after arming until the alarm one-shot expires.
const ALARM_TICKS: u32 = 3;

static ALARM: Semaphore = Semaphore::new(0);
static QUEUE: MsgQueue<4> = MsgQueue::new();
static HEARTBEAT_N: AtomicU32 = AtomicU32::new(0);
static ALARM_N: AtomicU32 = AtomicU32::new(0);
static QUEUE_BAD: AtomicU32 = AtomicU32::new(0);

/// Run the demo; returns true when every service behaved.
///
/// Blocks until the alarm fired and all three application tasks have been
/// joined, so the whole demo is self-terminating.
pub fn run() -> bool {
    crate::println!(
        "[demo] canq RTOS demo: {} heartbeats, {} queued messages, 1 alarm",
        HEARTBEATS,
        MESSAGES
    );

    // Application tasks (round-robin CPUs); each exits on its own, which
    // posts its join semaphore.
    let blinker = task_spawn("demo-blink", blinker_task, 0, PRIO_MED);
    let producer = task_spawn("demo-prod", producer_task, 0, PRIO_MED);
    let consumer = task_spawn("demo-cons", consumer_task, 0, PRIO_MED);

    // Arm the alarm one-shot. Its callback runs on the timer bottom half
    // and only posts the semaphore (callbacks must not print or block).
    let deadline = rdtime() + u64::from(ALARM_TICKS) * TICK_INTERVAL;
    timers::timer_start(deadline, alarm_cb, 0).expect("demo: alarm slot");

    // Wait for the alarm, then reap all three tasks.
    ALARM.wait();
    ALARM_N.fetch_add(1, Ordering::Relaxed);
    crate::println!("[demo] alarm fired: timer bottom-half callback posted the semaphore");

    task_join(blinker);
    task_join(producer);
    task_join(consumer);

    let beats = HEARTBEAT_N.load(Ordering::Relaxed);
    let alarms = ALARM_N.load(Ordering::Relaxed);
    let bad = QUEUE_BAD.load(Ordering::Relaxed);
    let ok = beats == HEARTBEATS && alarms == 1 && bad == 0;
    crate::println!(
        "[demo] {}: beats={}/{} msgs_ok={}/{} alarms={}",
        if ok { "complete" } else { "FAILED" },
        beats,
        HEARTBEATS,
        MESSAGES - bad as usize,
        MESSAGES,
        alarms
    );
    ok
}

/// Periodic worker: sleeps (timer driven) and prints, HEARTBEATS times.
extern "C" fn blinker_task(_arg: usize) {
    for i in 1..=HEARTBEATS {
        timers::task_sleep(BEAT_TICKS);
        HEARTBEAT_N.fetch_add(1, Ordering::Relaxed);
        crate::println!("[demo] heartbeat {}/{}", i, HEARTBEATS);
    }
    task_exit();
}

/// Sends MESSAGES messages into the queue; blocks while it is full.
extern "C" fn producer_task(_arg: usize) {
    for i in 0..MESSAGES {
        QUEUE.send(i);
    }
    task_exit();
}

/// Receives MESSAGES messages; blocks while empty, checks FIFO order.
extern "C" fn consumer_task(_arg: usize) {
    for i in 0..MESSAGES {
        let got = QUEUE.recv();
        if got != i {
            QUEUE_BAD.fetch_add(1, Ordering::Relaxed);
        }
    }
    task_exit();
}

/// Timer callback: task context on the timer bottom half — short and
/// non-blocking; posting the semaphore is exactly what it is for.
fn alarm_cb(_slot: &TimerSlot) {
    ALARM.post();
}
