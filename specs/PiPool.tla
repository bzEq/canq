------------------------------ MODULE PiPool -------------------------------
\* PI waiter pool accounting.
\*
\* The old table had a fixed [PiWaiter; 8] array in every PI futex, so a
\* ninth waiter on one futex was rejected with ENOMEM.  The fixed design
\* allocates waiter entries from one global free list; a futex has no private
\* cap, only the total pool size.  Entries must be returned on wake, unlock,
\* owner exit and waiter death.
\*
\* PerFutexCap = 8 models the old per-futex array; UseGlobalPool = FALSE
\* rejects a ninth waiter and records it in `rejected`.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, Futexes, PoolSize, PerFutexCap, UseGlobalPool

ASSUME Tasks # {}
ASSUME Futexes # {}
ASSUME PoolSize \in Nat /\ PoolSize > 0
ASSUME PerFutexCap \in Nat /\ PerFutexCap > 0
ASSUME UseGlobalPool \in BOOLEAN

VARIABLES table, free, rejected

vars == <<table, free, rejected>>

Init ==
    /\ table = [f \in Futexes |-> {}]
    /\ free = PoolSize
    /\ rejected = [t \in Tasks |-> FALSE]

Block(t, f) ==
    /\ t \notin table[f]
    /\ \A g \in Futexes : t \notin table[g]
    /\ free > 0
    /\ IF UseGlobalPool \/ Cardinality(table[f]) < PerFutexCap
       THEN /\ table' = [table EXCEPT ![f] = @ \cup {t}]
            /\ free' = free - 1
            /\ UNCHANGED <<rejected>>
       ELSE /\ rejected' = [rejected EXCEPT ![t] = TRUE]
            /\ UNCHANGED <<table, free>>

\* Wake/unlock/owner-exit/waiter-exit all return one entry.
Release(t, f) ==
    /\ t \in table[f]
    /\ table' = [table EXCEPT ![f] = @ \ {t}]
    /\ free' = free + 1
    /\ UNCHANGED <<rejected>>

\* Deadline/exit cleanup for a waiter that was rejected or is leaving.
ClearRejected(t) ==
    /\ rejected[t]
    /\ rejected' = [rejected EXCEPT ![t] = FALSE]
    /\ UNCHANGED <<table, free>>

Stutter == UNCHANGED vars

Next ==
    \/ \E t \in Tasks, f \in Futexes : Block(t, f) \/ Release(t, f)
    \/ \E t \in Tasks : ClearRejected(t)
    \/ Stutter

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ table \in [Futexes -> SUBSET Tasks]
    /\ free \in 0..PoolSize
    /\ rejected \in [Tasks -> BOOLEAN]

Allocated ==
    { <<f, t>> \in Futexes \X Tasks : t \in table[f] }

Accounting ==
    free + Cardinality(Allocated) = PoolSize

NoDoubleWait ==
    \A t \in Tasks :
        \A f, g \in Futexes : f # g => ~(t \in table[f] /\ t \in table[g])

NoLeak ==
    (\A f \in Futexes : table[f] = {}) => free = PoolSize

NoRejectedWaiter ==
    \A t \in Tasks : ~rejected[t]

=============================================================================
