------------------------------- MODULE Canq -------------------------------
\* A TLA+ model of the Canq scheduler + Solaris-style turnstile mutex
\* with priority inheritance.
\*
\* The model mirrors the Rust implementation:
\*
\*   Rust                               TLA+
\*   ----                               ----
\*   spawn_on()                         Spawn
\*   schedule()                         Switch  (highest eprio, FIFO on ties)
\*   Mutex::lock() slow path            LockEnqueue  (+ donation)
\*   Mutex::lock() handoff acquire      LockAcquire
\*   Mutex::unlock()                    Unlock  (highest waiter, restore)
\*   task_exit()                        Done
\*   Task.on_rq                         p \in ready[c]
\*   Task.base_prio                     Prio[p]
\*   Task.eprio                         eprio[p]
\*   turnstile owner                    owner
\*   turnstile wait queue               q (set; ticket breaks ties)
\*   blocked-but-not-yet-scheduled      pc = S_BLOCKING
\*   direct ownership handoff           woken
\*
\* Run/wait queues are modelled as sets (not sequences) to keep TLC's
\* state space tractable.  FIFO within equal priority is modelled by the
\* ticket tie-break in Pick/Best.
\*
\* v0 models one turnstile and CPU-affine tasks.  Multi-hop turnstile
\* chains are implemented in the kernel (bounded walk) but not modelled
\* here yet; OwnerInherits is the one-hop PI safety property.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Procs, NCpu, MaxTickets

ASSUME Procs # {} /\ NCpu \in Nat /\ NCpu > 0
ASSUME MaxTickets \in Nat /\ MaxTickets > 0

CPU == 0 .. (NCpu - 1)
home(p) == (p - 1) % NCpu

\* Static priorities: task id doubles as its base priority.
Prio == [p \in Procs |-> p]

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
    ready,       \* [CPU -> SUBSET Procs]
    owner,       \* Procs \cup {NO_OWNER}
    q,           \* SUBSET Procs: turnstile waiters
    woken,       \* [Procs -> BOOLEAN]  handoff pending
    in_cs,       \* [Procs -> BOOLEAN]  executing critical section
    eprio,       \* [Procs -> Nat]      effective priority
    ticket,      \* [Procs -> Nat]      FIFO ticket
    nextTicket,
    granted,
    lastGrant

vars == <<pc, cur, ready, owner, q, woken, in_cs,
          eprio, ticket, nextTicket, granted, lastGrant>>

max2(a, b) == IF a >= b THEN a ELSE b

onrq(p) == \E c \in CPU : p \in ready[c]
is_cur(p) == \E c \in CPU : cur[c] = p
inq(p) == p \in q

\* Highest-eprio element, FIFO among equals.
Best(s) ==
    CHOOSE x \in s :
        \A y \in s :
            eprio[y] < eprio[x]
            \/ (eprio[y] = eprio[x] /\ ticket[x] <= ticket[y])

Pick(s) == IF s = {} THEN IDLE ELSE Best(s)

MaxEprio(s) == IF s = {} THEN 0 ELSE eprio[Best(s)]

Init ==
    /\ pc = [p \in Procs |-> S_INIT]
    /\ cur = [c \in CPU |-> IDLE]
    /\ ready = [c \in CPU |-> {}]
    /\ owner = NO_OWNER
    /\ q = {}
    /\ woken = [p \in Procs |-> FALSE]
    /\ in_cs = [p \in Procs |-> FALSE]
    /\ eprio = [p \in Procs |-> Prio[p]]
    /\ ticket = [p \in Procs |-> 0]
    /\ nextTicket = 1
    /\ granted = 0
    /\ lastGrant = 0

\* ---------------------------------------------------------------- spawn
Spawn(p) ==
    /\ pc[p] = S_INIT
    /\ pc' = [pc EXCEPT ![p] = S_READY]
    /\ ready' = [ready EXCEPT ![home(p)] = @ \cup {p}]
    /\ UNCHANGED <<cur, owner, q, woken, in_cs,
                    eprio, ticket, nextTicket, granted, lastGrant>>

\* ------------------------------------------------------------- schedule
Switch(c) ==
    LET prev == cur[c]
        prevPc == IF prev = IDLE THEN S_INIT ELSE pc[prev]
        enq == prevPc = S_RUNNING
        ready1 == [d \in CPU |->
            IF d = c /\ enq /\ prev /= IDLE THEN ready[d] \cup {prev}
            ELSE ready[d]]
        nxt == Pick(ready1[c])
        ready2 == [d \in CPU |->
            IF d = c /\ nxt /= IDLE THEN ready1[d] \ {nxt}
            ELSE ready1[d]]
    IN
    /\ prev = IDLE \/ prevPc \in {S_RUNNING, S_BLOCKING, S_BLOCKED, S_DEAD}
    /\ cur' = [cur EXCEPT ![c] = nxt]
    /\ ready' = ready2
    /\ pc' = [p \in Procs |->
          IF p = nxt THEN S_RUNNING
          ELSE IF p = prev /\ prevPc = S_RUNNING THEN S_READY
          ELSE IF p = prev /\ prevPc = S_BLOCKING THEN
                 IF \E d \in CPU : p \in ready1[d] THEN S_READY ELSE S_BLOCKED
          ELSE pc[p]]
    /\ UNCHANGED <<owner, q, woken, in_cs,
                    eprio, ticket, nextTicket, granted, lastGrant>>

\* ------------------------------------------------------ mutex slow path
LockEnqueue(p) ==
    /\ pc[p] = S_RUNNING
    /\ ~onrq(p)
    /\ ~in_cs[p]
    /\ ~woken[p]
    /\ owner /= NO_OWNER
    /\ owner /= p
    /\ ~inq(p)
    /\ nextTicket <= MaxTickets
    /\ pc' = [pc EXCEPT ![p] = S_BLOCKING]
    /\ q' = q \cup {p}
    /\ ticket' = [ticket EXCEPT ![p] = nextTicket]
    /\ nextTicket' = nextTicket + 1
    /\ eprio' = [x \in Procs |->
          IF x = owner THEN max2(eprio[x], eprio[p]) ELSE eprio[x]]
    /\ UNCHANGED <<cur, ready, owner, woken, in_cs, granted, lastGrant>>

\* --------------------------------------------------- mutex acquire path
LockAcquire(p) ==
    /\ pc[p] = S_RUNNING
    /\ ~onrq(p)
    /\ ~in_cs[p]
    /\ \/ owner = NO_OWNER
       \/ (owner = p /\ woken[p])
    /\ owner' = p
    /\ woken' = [woken EXCEPT ![p] = FALSE]
    /\ in_cs' = [in_cs EXCEPT ![p] = TRUE]
    /\ UNCHANGED <<pc, cur, ready, q,
                    eprio, ticket, nextTicket, granted, lastGrant>>

\* ---------------------------------------------------------------- unlock
Unlock(p) ==
    /\ owner = p
    /\ in_cs[p]
    /\ pc[p] = S_RUNNING
    /\ LET noW == q = {}
           w == IF noW THEN p ELSE Best(q)
           q2 == IF noW THEN q ELSE q \ {w}
       IN
       /\ in_cs' = [in_cs EXCEPT ![p] = FALSE]
       /\ owner' = IF noW THEN NO_OWNER ELSE w
       /\ q' = q2
       /\ woken' = [x \in Procs |-> IF ~noW /\ x = w THEN TRUE ELSE woken[x]]
       /\ ready' = [d \in CPU |->
              IF ~noW /\ home(w) = d THEN ready[d] \cup {w} ELSE ready[d]]
       /\ pc' = [x \in Procs |->
              IF ~noW /\ x = w /\ pc[w] = S_BLOCKED THEN S_READY ELSE pc[x]]
       /\ eprio' = [x \in Procs |->
              IF x = p THEN Prio[p]
              ELSE IF ~noW /\ x = w THEN max2(Prio[w], MaxEprio(q2))
              ELSE eprio[x]]
       /\ granted' = IF noW THEN granted ELSE granted + 1
       /\ lastGrant' = IF noW THEN lastGrant ELSE ticket[w]
       /\ UNCHANGED <<cur, ticket, nextTicket>>

\* ------------------------------------------------------------------ exit
Done(p) ==
    /\ pc[p] = S_RUNNING
    /\ ~onrq(p)
    /\ ~in_cs[p]
    /\ owner /= p
    /\ pc' = [pc EXCEPT ![p] = S_DEAD]
    /\ UNCHANGED <<cur, ready, owner, q, woken, in_cs,
                    eprio, ticket, nextTicket, granted, lastGrant>>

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
    /\ ready \in [CPU -> SUBSET Procs]
    /\ owner \in Procs \cup {NO_OWNER}
    /\ q \in SUBSET Procs
    /\ woken \in [Procs -> BOOLEAN]
    /\ in_cs \in [Procs -> BOOLEAN]
    /\ eprio \in [Procs -> Nat]
    /\ ticket \in [Procs -> Nat]
    /\ nextTicket \in Nat
    /\ granted \in Nat
    /\ lastGrant \in Nat

MutualExclusion ==
    \A p1, p2 \in Procs :
        p1 /= p2 => ~(in_cs[p1] /\ in_cs[p2])

OwnerConsistent ==
    \A p \in Procs :
        /\ in_cs[p] => owner = p
        /\ (owner = p /\ ~in_cs[p]) => woken[p]

NoLostWaiter ==
    q /= {} => owner /= NO_OWNER

WokenNotQueued ==
    \A p \in Procs : woken[p] => ~inq(p)

OnRqState ==
    \A p \in Procs :
        /\ pc[p] = S_READY => onrq(p)
        /\ pc[p] = S_RUNNING => is_cur(p) /\ ~onrq(p)
        /\ pc[p] = S_BLOCKING => is_cur(p)
        /\ pc[p] = S_BLOCKED => ~onrq(p) /\ ~is_cur(p)
        /\ pc[p] = S_DEAD => ~onrq(p)

CsState ==
    \A p \in Procs :
        in_cs[p] => pc[p] \in {S_RUNNING, S_READY}

\* ---- priority inheritance ----

EprioAtLeastBase ==
    \A p \in Procs : eprio[p] >= Prio[p]

\* While p waits, the owner inherits at least p's effective priority.
OwnerInherits ==
    \A p \in Procs :
        inq(p) /\ owner /= NO_OWNER => eprio[owner] >= eprio[p]

\* After a handoff with no waiters left, the old owner is back at base.
RestoredWhenIdle ==
    \A p \in Procs :
        /\ ~in_cs[p] /\ owner = p /\ q = {}
        => eprio[p] = Prio[p]

\* Reachability witness: a waiter that is still running (about to call
\* schedule) has already been handed ownership.  Used by CanqRace.cfg.
RaceState == \E p \in Procs : woken[p] /\ pc[p] = S_BLOCKING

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
