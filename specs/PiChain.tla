------------------------------- MODULE PiChain ------------------------------
\* PI donation through a chain of locks.
\*
\* The single-lock FutexPi model covers one owner/waiters relation.  This
\* small model adds the case the x86 port must also handle: the owner of a
\* lock is itself blocked on another lock, so the waiter's priority has to
\* propagate through the ownership chain.
\*
\* Effective priority is a pure function of the ownership/wait graph:
\*
\*   Eprio(t) = max(Base(t), max Eprio(w) for w waiting on a lock owned by t)
\*
\* with cycle/depth handling.  The old kernels used MAX_PI_CHAIN = 8;
\* FixedChain = TRUE uses the number of live tasks instead, which is the
\* longest possible acyclic ownership chain.  Propagate = FALSE keeps only
\* the base priority and makes the missing chain donation visible as an
\* OwnerInherits violation.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, Locks, MaxChain, Propagate, FixedChain

ASSUME Tasks # {}
ASSUME Locks # {}
ASSUME MaxChain \in Nat /\ MaxChain > 0
ASSUME FixedChain \in BOOLEAN

T_INIT    == 0
T_RUN     == 1
T_BLOCKED == 2
T_DONE    == 3

Base(t) == t

VARIABLES owner, owns, waiters, blocked, pc

vars == <<owner, owns, waiters, blocked, pc>>

max2(a, b) == IF a >= b THEN a ELSE b

RECURSIVE MaxSet(_)
MaxSet(S) ==
    IF S = {} THEN 0
    ELSE LET x == CHOOSE x \in S: TRUE
         IN max2(x, MaxSet(S \ {x}))

RECURSIVE Fetch(_, _)
Fetch(t, k) ==
    IF k = 0 THEN Base(t)
    ELSE LET owned == {l \in Locks: owner[l] = t}
             ws == UNION {waiters[l]: l \in owned}
             vals == {Fetch(w, k - 1): w \in ws}
         IN MaxSet({Base(t)} \cup vals)

Eprio(t) ==
    IF Propagate
    THEN Fetch(t, IF FixedChain THEN Cardinality(Tasks) ELSE MaxChain)
    ELSE Base(t)

BestWaiter(l) ==
    CHOOSE x \in waiters[l]:
        \A y \in waiters[l]:
            Eprio(y) < Eprio(x)
            \/ (Eprio(y) = Eprio(x) /\ x <= y)

Init ==
    /\ owner = [l \in Locks |-> 0]
    /\ owns = [t \in Tasks |-> {}]
    /\ waiters = [l \in Locks |-> {}]
    /\ blocked = [t \in Tasks |-> 0]
    /\ pc = [t \in Tasks |-> T_INIT]

Start(t) ==
    /\ pc[t] = T_INIT
    /\ pc' = [pc EXCEPT ![t] = T_RUN]
    /\ UNCHANGED <<owner, owns, waiters, blocked>>

Acquire(t, l) ==
    /\ pc[t] = T_RUN
    /\ owner[l] = 0
    /\ blocked[t] = 0
    /\ l \notin owns[t]
    /\ owner' = [owner EXCEPT ![l] = t]
    /\ owns' = [owns EXCEPT ![t] = @ \cup {l}]
    /\ UNCHANGED <<waiters, blocked, pc>>

Block(t, l) ==
    /\ pc[t] = T_RUN
    /\ owner[l] /= 0
    /\ owner[l] /= t
    /\ blocked[t] = 0
    /\ t \notin waiters[l]
    /\ waiters' = [waiters EXCEPT ![l] = @ \cup {t}]
    /\ blocked' = [blocked EXCEPT ![t] = l]
    /\ pc' = [pc EXCEPT ![t] = T_BLOCKED]
    /\ UNCHANGED <<owner, owns>>

Unlock(t, l) ==
    /\ owner[l] = t
    /\ pc[t] = T_RUN
    /\ l \in owns[t]
    /\ LET noW == waiters[l] = {}
           w == IF noW THEN 0 ELSE BestWaiter(l)
       IN /\ owner' = [owner EXCEPT ![l] = IF noW THEN 0 ELSE w]
          /\ waiters' = [waiters EXCEPT ![l] =
                           IF noW THEN {} ELSE @ \ {w}]
          /\ owns' = [x \in Tasks |->
                        IF x = t THEN owns[t] \ {l}
                        ELSE IF ~noW /\ x = w THEN owns[w] \cup {l}
                        ELSE owns[x]]
          /\ blocked' = [x \in Tasks |->
                           IF ~noW /\ x = w THEN 0 ELSE blocked[x]]
          /\ pc' = [x \in Tasks |->
                      IF ~noW /\ x = w THEN T_RUN ELSE pc[x]]

Done(t) ==
    /\ pc[t] = T_RUN
    /\ owns[t] = {}
    /\ blocked[t] = 0
    /\ \A l \in Locks: t \notin waiters[l]
    /\ pc' = [pc EXCEPT ![t] = T_DONE]
    /\ UNCHANGED <<owner, owns, waiters, blocked>>

Next ==
    \/ \E t \in Tasks:
        \/ Start(t)
        \/ Done(t)
        \/ \E l \in Locks: Acquire(t, l) \/ Block(t, l) \/ Unlock(t, l)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ owner \in [Locks -> Tasks \cup {0}]
    /\ owns \in [Tasks -> SUBSET Locks]
    /\ waiters \in [Locks -> SUBSET Tasks]
    /\ blocked \in [Tasks -> Locks \cup {0}]
    /\ pc \in [Tasks -> 0..3]

NoLostWaiter == \A l \in Locks: waiters[l] /= {} => owner[l] /= 0
WaitNotOwner == \A t \in Tasks, l \in Locks:
    blocked[t] = l => owner[l] /= t
WaitersBlocked == \A l \in Locks, t \in Tasks:
    t \in waiters[l] => blocked[t] = l /\ pc[t] = T_BLOCKED
OwnerConsistent ==
    /\ \A t \in Tasks, l \in Locks: l \in owns[t] => owner[l] = t
    /\ \A l \in Locks, t \in Tasks: owner[l] = t => l \in owns[t]

EprioAtLeastBase == \A t \in Tasks: Eprio(t) >= Base(t)

\* Every waiter's priority is reflected in its lock's owner, including an
\* owner that is itself blocked on another lock (Fetch walks the chain).
OwnerInherits ==
    \A l \in Locks, t \in Tasks:
        t \in waiters[l] /\ owner[l] /= 0
        => Eprio(owner[l]) >= Eprio(t)

=============================================================================
