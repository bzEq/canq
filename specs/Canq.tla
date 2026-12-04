------------------------------ MODULE Canq ------------------------------
\* A TLA+ model of the Canq scheduler + Solaris-style turnstile mutex.
\*
\* The model mirrors the Rust implementation:
\*
\*   Rust                               TLA+
\*   ----                               ----
\*   spawn_on()                         Spawn
\*   schedule()                         Switch
\*   Mutex::lock() slow path            LockEnqueue
\*   Mutex::lock() handoff acquire      LockAcquire
\*   Mutex::unlock()                    Unlock
\*   task_exit()                        Done
\*   Task.on_rq                         onrq
\*   turnstile owner                    owner
\*   turnstile wait queue               q
\*   blocked-but-not-yet-scheduled      pc = S_BLOCKING
\*   direct ownership handoff           woken
\*
\* The interesting race is a waiter that is still running (pc = S_BLOCKING,
\* interrupts disabled, about to call schedule()) being handed the lock by
\* an unlocker on another CPU.  The waiter is then both queued in the
\* runqueue and still on its CPU; `onrq` makes enqueueing idempotent and
\* `woken` makes the return from schedule() observe the handoff.
\*
\* v0 models CPU-affine tasks and does not model priority inheritance.

EXTENDS Naturals, Sequences, FiniteSets, TLC

CONSTANTS Procs, NCpu, MaxTickets

ASSUME Procs # {} /\ NCpu \in Nat /\ NCpu > 0
ASSUME MaxTickets \in Nat /\ MaxTickets > 0

CPU == 0 .. (NCpu - 1)
home(p) == (p - 1) % NCpu

\* pc values
S_INIT     == 0
S_READY    == 1
S_RUNNING  == 2
S_BLOCKING == 3
S_BLOCKED  == 4
S_DEAD     == 5

NO_OWNER   == 0
IDLE       == 0

VARIABLES
    pc,          \* [Procs -> 0..5]
    cur,         \* [CPU -> Procs \cup {IDLE}]
    rq,          \* [CPU -> Seq(Procs)]
    onrq,        \* [Procs -> BOOLEAN]
    owner,       \* Procs \cup {NO_OWNER}
    q,           \* turnstile FIFO
    inq,         \* [Procs -> BOOLEAN]  in turnstile queue
    woken,       \* [Procs -> BOOLEAN]  handoff pending
    in_cs,       \* [Procs -> BOOLEAN]  executing critical section
    ticket,      \* [Procs -> Nat]      FIFO ticket
    nextTicket,
    granted,
    lastGrant

vars == <<pc, cur, rq, onrq, owner, q, inq, woken, in_cs,
          ticket, nextTicket, granted, lastGrant>>

SeqToSet(s) == { s[i] : i \in 1 .. Len(s) }

Init ==
    /\ pc = [p \in Procs |-> S_INIT]
    /\ cur = [c \in CPU |-> IDLE]
    /\ rq = [c \in CPU |-> <<>>]
    /\ onrq = [p \in Procs |-> FALSE]
    /\ owner = NO_OWNER
    /\ q = <<>>
    /\ inq = [p \in Procs |-> FALSE]
    /\ woken = [p \in Procs |-> FALSE]
    /\ in_cs = [p \in Procs |-> FALSE]
    /\ ticket = [p \in Procs |-> 0]
    /\ nextTicket = 1
    /\ granted = 0
    /\ lastGrant = 0

\* ---------------------------------------------------------------- spawn
Spawn(p) ==
    /\ pc[p] = S_INIT
    /\ pc' = [pc EXCEPT ![p] = S_READY]
    /\ rq' = [rq EXCEPT ![home(p)] = Append(@, p)]
    /\ onrq' = [onrq EXCEPT ![p] = TRUE]
    /\ UNCHANGED <<cur, owner, q, inq, woken, in_cs,
                    ticket, nextTicket, granted, lastGrant>>

\* ------------------------------------------------------------- schedule
\* Pick the next task on a CPU.  A running task is put back at the tail
\* (unless a waker already queued it); blocking/blocked/dead tasks are
\* not enqueued.
Switch(c) ==
    LET prev == cur[c]
        prevPc == IF prev = IDLE THEN S_INIT ELSE pc[prev]
        enq == prevPc = S_RUNNING /\ ~onrq[prev]
        q1 == IF prev = IDLE THEN rq[c]
              ELSE IF enq THEN Append(rq[c], prev)
              ELSE rq[c]
        nxt == IF q1 = <<>> THEN IDLE ELSE Head(q1)
        q2 == IF q1 = <<>> THEN q1 ELSE Tail(q1)
    IN
    /\ prev = IDLE \/ prevPc \in {S_RUNNING, S_BLOCKING, S_BLOCKED, S_DEAD}
    /\ cur' = [cur EXCEPT ![c] = nxt]
    /\ rq' = [rq EXCEPT ![c] = q2]
    /\ onrq' = [p \in Procs |->
          IF p = nxt THEN FALSE
          ELSE IF p = prev /\ enq THEN TRUE
          ELSE onrq[p]]
    /\ pc' = [p \in Procs |->
          IF p = nxt THEN S_RUNNING
          ELSE IF p = prev /\ prevPc = S_RUNNING THEN S_READY
          ELSE IF p = prev /\ prevPc = S_BLOCKING THEN
                 IF onrq[p] THEN S_READY ELSE S_BLOCKED
          ELSE pc[p]]
    /\ UNCHANGED <<owner, q, inq, woken, in_cs,
                    ticket, nextTicket, granted, lastGrant>>

\* ------------------------------------------------------ mutex slow path
\* Contended lock: enqueue in the turnstile and mark ourselves as about
\* to block.  We are still executing until the following Switch.
LockEnqueue(p) ==
    /\ pc[p] = S_RUNNING
    /\ ~onrq[p]
    /\ ~in_cs[p]
    /\ ~woken[p]
    /\ owner /= NO_OWNER
    /\ owner /= p
    /\ ~inq[p]
    /\ pc' = [pc EXCEPT ![p] = S_BLOCKING]
    /\ q' = Append(q, p)
    /\ inq' = [inq EXCEPT ![p] = TRUE]
    /\ ticket' = [ticket EXCEPT ![p] = nextTicket]
    /\ nextTicket <= MaxTickets   \* bound the model: finitely many contended lock attempts
    /\ nextTicket' = nextTicket + 1
    /\ UNCHANGED <<cur, rq, onrq, owner, woken, in_cs,
                    granted, lastGrant>>

\* --------------------------------------------------- mutex acquire path
\* Either the mutex was free, or unlock() handed it to us.
LockAcquire(p) ==
    /\ pc[p] = S_RUNNING
    /\ ~onrq[p]
    /\ ~in_cs[p]
    /\ \/ owner = NO_OWNER
       \/ (owner = p /\ woken[p])
    /\ owner' = p
    /\ woken' = [woken EXCEPT ![p] = FALSE]
    /\ in_cs' = [in_cs EXCEPT ![p] = TRUE]
    /\ UNCHANGED <<pc, cur, rq, onrq, q, inq,
                    ticket, nextTicket, granted, lastGrant>>

\* ---------------------------------------------------------------- unlock
\* Leave the critical section; either release or hand off to the FIFO
\* head.  The woken task is queued on its home CPU and flagged woken.
Unlock(p) ==
    /\ owner = p
    /\ in_cs[p]
    /\ pc[p] = S_RUNNING
    /\ LET noW == q = <<>>
           w == IF noW THEN p ELSE Head(q)
       IN
       /\ in_cs' = [in_cs EXCEPT ![p] = FALSE]
       /\ owner' = IF noW THEN NO_OWNER ELSE w
       /\ q' = IF noW THEN q ELSE Tail(q)
       /\ inq' = [x \in Procs |-> IF ~noW /\ x = w THEN FALSE ELSE inq[x]]
       /\ woken' = [x \in Procs |-> IF ~noW /\ x = w THEN TRUE ELSE woken[x]]
       /\ rq' = [c \in CPU |-> IF ~noW /\ home(w) = c THEN Append(rq[c], w) ELSE rq[c]]
       /\ onrq' = [x \in Procs |-> IF ~noW /\ x = w THEN TRUE ELSE onrq[x]]
       /\ pc' = [x \in Procs |-> IF ~noW /\ x = w /\ pc[w] = S_BLOCKED
                                   THEN S_READY ELSE pc[x]]
       /\ granted' = IF noW THEN granted ELSE granted + 1
       /\ lastGrant' = IF noW THEN lastGrant ELSE ticket[w]
       /\ UNCHANGED <<cur, ticket, nextTicket>>

\* ------------------------------------------------------------------ exit
Done(p) ==
    /\ pc[p] = S_RUNNING
    /\ ~onrq[p]
    /\ ~in_cs[p]
    /\ owner /= p
    /\ pc' = [pc EXCEPT ![p] = S_DEAD]
    /\ UNCHANGED <<cur, rq, onrq, owner, q, inq, woken, in_cs,
                    ticket, nextTicket, granted, lastGrant>>

Next ==
    \/ \E p \in Procs :
         \/ Spawn(p)
         \/ LockEnqueue(p)
         \/ LockAcquire(p)
         \/ Unlock(p)
         \/ Done(p)
    \/ \E c \in CPU : Switch(c)

Spec == Init /\ [][Next]_vars

\* ------------------------------------------------------------- invariants
TypeOK ==
    /\ pc \in [Procs -> 0 .. 5]
    /\ cur \in [CPU -> Procs \cup {IDLE}]
    /\ rq \in [CPU -> Seq(Procs)]
    /\ onrq \in [Procs -> BOOLEAN]
    /\ owner \in Procs \cup {NO_OWNER}
    /\ q \in Seq(Procs)
    /\ inq \in [Procs -> BOOLEAN]
    /\ woken \in [Procs -> BOOLEAN]
    /\ in_cs \in [Procs -> BOOLEAN]
    /\ ticket \in [Procs -> Nat]
    /\ nextTicket \in Nat
    /\ granted \in Nat
    /\ lastGrant \in Nat

MutualExclusion ==
    \A p1, p2 \in Procs :
        p1 /= p2 => ~(in_cs[p1] /\ in_cs[p2])

\* The owner is exactly the task executing the CS, or a task that has
\* been handed ownership and has not yet returned from lock().
OwnerConsistent ==
    \A p \in Procs :
        /\ in_cs[p] => owner = p
        /\ (owner = p /\ ~in_cs[p]) => woken[p]

NoLostWaiter ==
    q /= <<>> => owner /= NO_OWNER

WokenNotQueued ==
    \A p \in Procs : woken[p] => ~inq[p]

QueueMatchesInq ==
    \A p \in Procs : inq[p] <=> p \in SeqToSet(q)

QueueUnique ==
    \A i, j \in 1 .. Len(q) : i /= j => q[i] /= q[j]

OnRqConsistent ==
    \A p \in Procs :
        onrq[p] <=> \E c \in CPU : p \in SeqToSet(rq[c])

RqUnique ==
    \A p \in Procs :
        \A c1, c2 \in CPU :
            c1 /= c2 => ~(p \in SeqToSet(rq[c1]) /\ p \in SeqToSet(rq[c2]))
    /\ \A c \in CPU :
        \A i, j \in 1 .. Len(rq[c]) : i /= j => rq[c][i] /= rq[c][j]

OnCpuState ==
    \A p \in Procs :
        /\ (pc[p] = S_RUNNING \/ pc[p] = S_BLOCKING)
               => (\E c \in CPU : cur[c] = p)
        /\ pc[p] = S_READY => ~(\E c \in CPU : cur[c] = p)

BlockedState ==
    \A p \in Procs :
        /\ pc[p] = S_BLOCKED => (~onrq[p] /\ ~(\E c \in CPU : cur[c] = p))
        /\ pc[p] = S_READY => onrq[p]
        \* A TASK_DEAD task may still be cur until the next Switch.
        /\ pc[p] = S_DEAD => ~onrq[p]

CsState ==
    \A p \in Procs :
        in_cs[p] => pc[p] \in {S_RUNNING, S_READY}

\* Reachability witness: a waiter that is still running (about to call
\* schedule) has already been handed ownership.  Used by CanqRace.cfg to
\* prove that the interesting interleaving is reachable.
RaceState == \E p \in Procs : woken[p] /\ pc[p] = S_BLOCKING

\* Direct handoff must serve waiters strictly in FIFO ticket order.
Fifo == lastGrant = granted

NoRace == ~RaceState

Liveness ==
    \A p \in Procs :
        (pc[p] = S_BLOCKED) ~> in_cs[p]

Fairness ==
    \A p \in Procs :
           WF_vars(Spawn(p))
        /\ WF_vars(LockAcquire(p))
        /\ WF_vars(Unlock(p))
        /\ WF_vars(Done(p))
    /\ \A c \in CPU : WF_vars(Switch(c))

LiveSpec == Spec /\ Fairness

=============================================================================
