------------------------------- MODULE FutexPi ------------------------------
\* PI futex + per-priority global ready buckets.
\*
\* This model combines the two pieces the x86_64 port needs:
\*
\*   - READY[p] is a FIFO sequence per effective priority.  A queued owner
\*     whose priority is raised by a donor must move to the new bucket
\*     (BucketMatchesEprio).
\*   - A single PI futex has an owner, a priority-ordered waiter queue and a
\*     direct ownership handoff.  A waiter donates its effective priority to
\*     the owner; Unlock transfers the donations to the next owner and drops
\*     the old owner back to its base priority.
\*
\* The implementation mapping is:
\*
\*   q[p]             READY[p]
\*   run[c]           CURRENT[c]
\*   on_cpu           Task.on_cpu / PREV_TASK
\*   owner            futex owner
\*   waiters          futex wait list (ticket breaks equal-priority ties)
\*   woken            direct handoff pending; LockAcquire consumes it
\*   eprio            Task.eprio
\*   pc               task state (init/ready/running/blocking/blocked/dead)
\*
\* Donate = FALSE reproduces the missing-inheritance bug (OwnerInherits).
\* MoveBuckets = FALSE reproduces raising eprio without moving a queued owner
\* to its new bucket (BucketMatchesEprio).

EXTENDS Naturals, Sequences, FiniteSets, TLC

CONSTANTS CPUs, Tasks, Prios, Pinned, HomeCpu, MaxTickets, Donate, MoveBuckets

ASSUME CPUs # {}
ASSUME Tasks # {}
ASSUME Prios # {}
ASSUME Tasks \subseteq Prios
ASSUME HomeCpu \in CPUs
ASSUME Pinned \subseteq Tasks
ASSUME MaxTickets \in Nat /\ MaxTickets > 0

None == 0
NO_OWNER == 0
IDLE == 0

Base(t) == t

S_INIT     == 0
S_READY    == 1
S_RUNNING  == 2
S_BLOCKING == 3
S_BLOCKED  == 4
S_DEAD     == 5

VARIABLES
    q, run, pc, on_cpu,
    owner, waiters, woken, in_cs,
    eprio, ticket, nextTicket

vars == <<q, run, pc, on_cpu, owner, waiters, woken, in_cs,
          eprio, ticket, nextTicket>>

max2(a, b) == IF a >= b THEN a ELSE b

InSeq(s, t) == \E i \in 1..Len(s): s[i] = t
QCount(t) == \E p \in Prios: InSeq(q[p], t)

Running(t) == \E c \in CPUs: run[c] = t
Eligible(t, c) ==
    (t \notin Pinned \/ c = HomeCpu)
    /\ t \notin on_cpu

EligibleAt(p, c) == \E i \in 1..Len(q[p]): Eligible(q[p][i], c)

Highest(c) ==
    CHOOSE p \in Prios:
        EligibleAt(p, c)
        /\ \A r \in Prios: EligibleAt(r, c) => r <= p

FirstIndex(c) ==
    CHOOSE i \in 1..Len(q[Highest(c)]):
        Eligible(q[Highest(c)][i], c)
        /\ \A j \in 1..i-1: ~Eligible(q[Highest(c)][j], c)

Best(s) ==
    CHOOSE x \in s:
        \A y \in s:
            eprio[y] < eprio[x]
            \/ (eprio[y] = eprio[x] /\ ticket[x] <= ticket[y])

MaxEprio(s) == IF s = {} THEN 0 ELSE eprio[Best(s)]

RECURSIVE RemoveAt(_, _)
RemoveAt(s, i) ==
    IF i = 1 THEN Tail(s)
    ELSE <<Head(s)>> \o RemoveAt(Tail(s), i - 1)

Index(s, t) == CHOOSE i \in 1..Len(s): s[i] = t
RemoveTask(s, t) == RemoveAt(s, Index(s, t))

Places(t) ==
    IF Running(t) THEN 1
    ELSE IF pc[t] \in {S_INIT, S_DEAD} THEN 1
    ELSE IF QCount(t) \/ t \in waiters THEN 1
    ELSE 0

Init ==
    /\ q = [p \in Prios |-> <<>>]
    /\ run = [c \in CPUs |-> None]
    /\ pc = [t \in Tasks |-> S_INIT]
    /\ on_cpu = {}
    /\ owner = NO_OWNER
    /\ waiters = {}
    /\ woken = [t \in Tasks |-> FALSE]
    /\ in_cs = [t \in Tasks |-> FALSE]
    /\ eprio = [t \in Tasks |-> Base(t)]
    /\ ticket = [t \in Tasks |-> 0]
    /\ nextTicket = 1

Spawn(t) ==
    /\ pc[t] = S_INIT
    /\ pc' = [pc EXCEPT ![t] = S_READY]
    /\ q' = [q EXCEPT ![Base(t)] = Append(q[Base(t)], t)]
    /\ UNCHANGED <<run, on_cpu, owner, waiters, woken, in_cs,
                    eprio, ticket, nextTicket>>

Schedule(c) ==
    /\ run[c] = None
    /\ \E p \in Prios: EligibleAt(p, c)
    /\ LET p == Highest(c)
           i == FirstIndex(c)
           t == q[p][i]
       IN /\ run' = [run EXCEPT ![c] = t]
          /\ pc' = [pc EXCEPT ![t] = S_RUNNING]
          /\ q' = [q EXCEPT ![p] = RemoveAt(q[p], i)]
          /\ on_cpu' = on_cpu \cup {t}
          /\ UNCHANGED <<owner, waiters, woken, in_cs,
                          eprio, ticket, nextTicket>>

\* Yield and timer preemption both put the current task back in the bucket
\* for its current effective priority.  It stays on_cpu until Switch.
Yield(c) ==
    /\ run[c] # None
    /\ LET t == run[c] IN
       /\ pc[t] = S_RUNNING
       /\ ~QCount(t)
       /\ t \notin waiters
       /\ q' = [q EXCEPT ![eprio[t]] = Append(q[eprio[t]], t)]
       /\ pc' = [pc EXCEPT ![t] = S_READY]
       /\ UNCHANGED <<run, on_cpu, owner, waiters, woken, in_cs,
                       eprio, ticket, nextTicket>>

Preempt(c) ==
    /\ run[c] # None
    /\ LET t == run[c] IN
       /\ pc[t] = S_RUNNING
       /\ ~QCount(t)
       /\ t \notin waiters
       /\ q' = [q EXCEPT ![eprio[t]] = Append(q[eprio[t]], t)]
       /\ pc' = [pc EXCEPT ![t] = S_READY]
       /\ UNCHANGED <<run, on_cpu, owner, waiters, woken, in_cs,
                       eprio, ticket, nextTicket>>

\* Take a free futex, or consume a direct handoff.
LockAcquire(t) ==
    /\ pc[t] = S_RUNNING
    /\ ~QCount(t)
    /\ ~in_cs[t]
    /\ \/ owner = NO_OWNER
       \/ (owner = t /\ woken[t])
    /\ owner' = t
    /\ woken' = [woken EXCEPT ![t] = FALSE]
    /\ in_cs' = [in_cs EXCEPT ![t] = TRUE]
    /\ UNCHANGED <<q, run, pc, on_cpu, waiters, eprio, ticket, nextTicket>>

\* Block on the futex and donate eprio[t] to its owner.  If the owner is
\* queued (ready but not running), it must also move to the new bucket.
LockEnqueue(t) ==
    /\ pc[t] = S_RUNNING
    /\ ~QCount(t)
    /\ ~in_cs[t]
    /\ ~woken[t]
    /\ owner /= NO_OWNER
    /\ owner /= t
    /\ t \notin waiters
    /\ nextTicket <= MaxTickets
    /\ LET oldp == eprio[owner]
           newp == IF Donate THEN max2(oldp, eprio[t]) ELSE oldp
           move == MoveBuckets /\ newp > oldp /\ QCount(owner)
       IN /\ pc' = [pc EXCEPT ![t] = S_BLOCKING]
          /\ waiters' = waiters \cup {t}
          /\ ticket' = [ticket EXCEPT ![t] = nextTicket]
          /\ nextTicket' = nextTicket + 1
          /\ eprio' = IF Donate
                      THEN [x \in Tasks |->
                             IF x = owner THEN max2(eprio[x], eprio[t])
                             ELSE eprio[x]]
                      ELSE eprio
          /\ q' = IF move
                  THEN [q EXCEPT ![oldp] = RemoveTask(q[oldp], owner),
                                 ![newp] = Append(q[newp], owner)]
                  ELSE q
          /\ UNCHANGED <<run, on_cpu, owner, woken, in_cs>>

\* Release the futex.  The highest-priority waiter gets ownership directly
\* and inherits the remaining waiters' priorities; the old owner drops to its
\* base priority.
Unlock(p) ==
    /\ owner = p
    /\ in_cs[p]
    /\ pc[p] = S_RUNNING
    /\ LET noW == waiters = {}
           w == IF noW THEN p ELSE Best(waiters)
           rest == IF noW THEN {} ELSE waiters \ {w}
           newp == IF noW THEN 0
                   ELSE IF Donate THEN max2(Base(w), MaxEprio(rest))
                   ELSE Base(w)
       IN /\ in_cs' = [in_cs EXCEPT ![p] = FALSE]
          /\ owner' = IF noW THEN NO_OWNER ELSE w
          /\ waiters' = rest
          /\ woken' = [x \in Tasks |->
                         IF ~noW /\ x = w THEN TRUE ELSE woken[x]]
          /\ pc' = IF noW THEN pc
                  ELSE [pc EXCEPT ![w] = S_READY]
          /\ eprio' = [x \in Tasks |->
                         IF x = p THEN Base(p)
                         ELSE IF ~noW /\ x = w THEN newp
                         ELSE eprio[x]]
          /\ q' = IF noW THEN q
                  ELSE [q EXCEPT ![newp] = Append(q[newp], w)]
          /\ UNCHANGED <<run, on_cpu, ticket, nextTicket>>

Done(t) ==
    /\ pc[t] = S_RUNNING
    /\ ~in_cs[t]
    /\ ~woken[t]
    /\ owner /= t
    /\ t \notin waiters
    /\ pc' = [pc EXCEPT ![t] = S_DEAD]
    /\ UNCHANGED <<q, run, on_cpu, owner, waiters, woken, in_cs,
                    eprio, ticket, nextTicket>>

\* Complete the handoff.  A task blocked on the futex becomes S_BLOCKED
\* only after its stack is saved; a woken task is already S_READY.
Switch(c) ==
    /\ run[c] # None
    /\ LET t == run[c] IN
        /\ (QCount(t) \/ t \in waiters \/ pc[t] = S_DEAD)
        /\ run' = [run EXCEPT ![c] = None]
        /\ on_cpu' = on_cpu \ {t}
        /\ pc' = [pc EXCEPT ![t] =
                    IF pc[t] = S_BLOCKING /\ ~QCount(t)
                    THEN S_BLOCKED
                    ELSE pc[t]]
        /\ UNCHANGED <<q, owner, waiters, woken, in_cs,
                        eprio, ticket, nextTicket>>

Next ==
    \/ \E t \in Tasks: Spawn(t) \/ LockAcquire(t) \/ LockEnqueue(t) \/
                       Unlock(t) \/ Done(t)
    \/ \E c \in CPUs:
        Schedule(c) \/ Yield(c) \/ Preempt(c) \/ Switch(c)

Fairness ==
    /\ \A t \in Tasks:
        WF_vars(Spawn(t)) /\ WF_vars(LockAcquire(t)) /\
        WF_vars(LockEnqueue(t)) /\ WF_vars(Unlock(t)) /\ WF_vars(Done(t))
    /\ \A c \in CPUs: WF_vars(Schedule(c)) /\
        WF_vars(Yield(c) \/ Preempt(c) \/ Switch(c))

Spec == Init /\ [][Next]_vars /\ Fairness

TypeOK ==
    /\ q \in [Prios -> Seq(Tasks)]
    /\ run \in [CPUs -> Tasks \cup {None}]
    /\ pc \in [Tasks -> 0..5]
    /\ on_cpu \subseteq Tasks
    /\ owner \in Tasks \cup {NO_OWNER}
    /\ waiters \subseteq Tasks
    /\ woken \in [Tasks -> BOOLEAN]
    /\ in_cs \in [Tasks -> BOOLEAN]
    /\ eprio \in [Tasks -> Prios]
    /\ ticket \in [Tasks -> Nat]
    /\ nextTicket \in Nat

UniquePlacement == \A t \in Tasks: Places(t) <= 1
NoLost == \A t \in Tasks: Places(t) = 1

NoDuplicateInQueue ==
    /\ \A p \in Prios: \A t \in Tasks:
        Cardinality({i \in 1..Len(q[p]): q[p][i] = t}) <= 1
    /\ \A t \in Tasks:
        Cardinality({p \in Prios: InSeq(q[p], t)}) <= 1

NoDoubleRun == \A t \in Tasks: Cardinality({c \in CPUs: run[c] = t}) <= 1
OnCpuMatchesRun == \A t \in Tasks: (t \in on_cpu) <=> Running(t)
PinnedStaysHome ==
    \A c \in CPUs:
        run[c] # None /\ run[c] \in Pinned => c = HomeCpu

\* The bucket index is the task's current effective priority.  This is what
\* makes a PI boost visible to the scheduler.
BucketMatchesEprio ==
    \A p \in Prios: \A t \in Tasks: InSeq(q[p], t) => eprio[t] = p

MutualExclusion ==
    \A p1, p2 \in Tasks:
        p1 /= p2 => ~(in_cs[p1] /\ in_cs[p2])

OwnerConsistent ==
    \A p \in Tasks:
        /\ in_cs[p] => owner = p
        /\ (owner = p /\ ~in_cs[p]) => woken[p]

NoLostWaiter == waiters /= {} => owner /= NO_OWNER
OwnerNotWaiter == owner = NO_OWNER \/ owner \notin waiters
WokenNotWaiter == \A t \in Tasks: woken[t] => t \notin waiters
WaitersBlocked ==
    \A t \in Tasks: t \in waiters => pc[t] \in {S_BLOCKING, S_BLOCKED}

EprioAtLeastBase == \A t \in Tasks: eprio[t] >= Base(t)
OwnerInherits ==
    \A t \in Tasks:
        t \in waiters /\ owner /= NO_OWNER => eprio[owner] >= eprio[t]
RestoredWhenIdle ==
    \A t \in Tasks:
        /\ ~in_cs[t] /\ owner = t /\ waiters = {}
        => eprio[t] = Base(t)

\* With fairness, every blocked waiter eventually acquires the futex.
BlockedGetsLock ==
    \A t \in Tasks: (pc[t] = S_BLOCKED) ~> in_cs[t]
AllDead == <>(\A t \in Tasks: pc[t] = S_DEAD)

=============================================================================
