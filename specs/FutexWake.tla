------------------------------ MODULE FutexWake ------------------------------
\* Futex wait/wake registration model.
\*
\* The waiter publishes its futex table entry while it is still Running, then
\* calls the scheduler to block.  A waker may run in that window.  If the
\* waker only wakes a task whose state is already Blocked, it sees Running,
\* drops the wake and removes the table entry; the waiter is still armed and
\* then blocks forever.
\*
\* The fixed protocol records a pending wake even when the waiter has not
\* blocked yet.  The waiter snapshots the pending bit before it publishes the
\* entry, and only sleeps when no wake arrived after the snapshot.  Running
\* the waiter consumes the pending bit.
\*
\*   Rust                                  TLA+
\*   ----                                  ----
\*   sys_futex WAIT: snapshot wake_seq     Register
\*   FUTEX_WAITERS[...] = waiter           Register
\*   task::block_current()                 Block
\*   sys_futex WAKE: wake_task(id)         Wake
\*   task::wake_task()                     Wake (Fixed = TRUE)
\*   task::block_current() checks seq      Block
\*   timer sweep: wake_at expired          Timeout (Timed = TRUE)
\*
\* A lost wake is a state where the waiter is Blocked, no longer in the table,
\* and no wake is pending for it.  A timeout is a legitimate second way out
\* of Block, but it must win the table entry: either the waker removed the
\* entry and the waiter returns from the wake, or the deadline expired first
\* and no wake can be recorded afterwards.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, Fixed, Timed

ASSUME Tasks # {}
ASSUME Fixed \in BOOLEAN
ASSUME Timed \in BOOLEAN

RUNNING == "running"
BLOCKED == "blocked"
READY == "ready"
State == {RUNNING, BLOCKED, READY}

VARIABLES state, table, pending, seen, armed, timed_out, lost

vars == <<state, table, pending, seen, armed, timed_out, lost>>

Init ==
    /\ state = [t \in Tasks |-> RUNNING]
    /\ table = {}
    /\ pending = [t \in Tasks |-> FALSE]
    /\ seen = [t \in Tasks |-> FALSE]
    /\ armed = [t \in Tasks |-> FALSE]
    /\ timed_out = [t \in Tasks |-> FALSE]
    /\ lost = FALSE

\* Snapshot the pending-wake bit and publish the futex entry.  The task
\* remains Running; only Block changes its scheduler state.
Register(t) ==
    /\ state[t] = RUNNING
    /\ ~armed[t]
    /\ t \notin table
    /\ seen' = [seen EXCEPT ![t] = pending[t]]
    /\ armed' = [armed EXCEPT ![t] = TRUE]
    /\ timed_out' = [timed_out EXCEPT ![t] = FALSE]
    /\ table' = table \cup {t}
    /\ UNCHANGED <<state, pending, lost>>

\* The waiter asks the scheduler to sleep.  The fixed path checks whether a
\* wake was recorded after the snapshot; if so it does not block.  The entry
\* stays in the table while the task is asleep.
Block(t) ==
    /\ armed[t]
    /\ state[t] = RUNNING
    /\ LET ok == ~Fixed \/ pending[t] = seen[t]
       IN /\ state' = (IF ok
                          THEN [state EXCEPT ![t] = BLOCKED]
                          ELSE [state EXCEPT ![t] = RUNNING])
          /\ pending' = (IF ok
                            THEN pending
                            ELSE [pending EXCEPT ![t] = FALSE])
          /\ armed' = [armed EXCEPT ![t] = FALSE]
          /\ UNCHANGED <<table, seen, timed_out, lost>>

\* A waker sees the entry.  Buggy code only notices a Blocked task and drops
\* the wake if the task is still Running.  Fixed code always records a
\* pending wake and only queues the task when it is already Blocked.
Wake(t) ==
    /\ t \in table
    /\ table' = table \ {t}
    /\ pending' = (IF Fixed
                     THEN [pending EXCEPT ![t] = TRUE]
                     ELSE pending)
    /\ state' = [state EXCEPT ![t] =
          (IF state[t] = BLOCKED THEN READY ELSE state[t])]
    /\ lost' = (lost \/ (~Fixed /\ state[t] = RUNNING))
    /\ UNCHANGED <<seen, armed, timed_out>>

\* The scheduler picks a ready waiter.  Returning to the task consumes the
\* pending wake; a later wait snapshots the now-clear bit.
Run(t) ==
    /\ state[t] = READY
    /\ state' = [state EXCEPT ![t] = RUNNING]
    /\ pending' = [pending EXCEPT ![t] = FALSE]
    /\ armed' = [armed EXCEPT ![t] = FALSE]
    /\ UNCHANGED <<table, seen, timed_out, lost>>

\* The timer sweep wakes a blocked waiter whose deadline passed.  It must
\* still own its table entry: a waker that removed the entry first won, and
\* the waiter observes that wake instead of a timeout.
Timeout(t) ==
    /\ Timed
    /\ state[t] = BLOCKED
    /\ t \in table
    /\ state' = [state EXCEPT ![t] = RUNNING]
    /\ table' = table \ {t}
    /\ timed_out' = [timed_out EXCEPT ![t] = TRUE]
    /\ UNCHANGED <<pending, seen, armed, lost>>

Stutter == UNCHANGED vars

Next ==
    \/ \E t \in Tasks : Register(t) \/ Block(t) \/ Wake(t) \/ Run(t) \/ Timeout(t)
    \/ Stutter

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ state \in [Tasks -> State]
    /\ table \subseteq Tasks
    /\ pending \in [Tasks -> BOOLEAN]
    /\ seen \in [Tasks -> BOOLEAN]
    /\ armed \in [Tasks -> BOOLEAN]
    /\ timed_out \in [Tasks -> BOOLEAN]
    /\ lost \in BOOLEAN

\* A wake that raced with registration must not disappear.
NoLostWake == lost = FALSE

\* A blocked waiter still has a futex entry through which a future waker can
\* find it.  The buggy protocol can remove the entry and then block.
BlockedHasReason ==
    \A t \in Tasks :
        state[t] = BLOCKED => t \in table

\* A timeout and a wake cannot both be recorded for the same wait: the
\* timeout requires the table entry that the waker removes first.
TimeoutHasNoWake ==
    \A t \in Tasks :
        timed_out[t] => ~pending[t]

=============================================================================
