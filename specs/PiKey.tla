-------------------------------- MODULE PiKey -------------------------------
\* PI futex keying and address-space teardown.
\*
\* Private futexes are keyed by (page-table root, virtual address).  Shared
\* futexes must be keyed by the backing physical page plus offset, so two
\* processes mapping the same page at the same or different VAs share one
\* PI owner/waiter state.  When an address space is destroyed, private keys
\* for that root and waiters belonging to that root must be removed; shared
\* entries may survive for other roots.
\*
\* Shared = FALSE models the old root+VA key for everything.  Teardown =
\* FALSE models destroying a root without clearing its PI entries/waiters.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Roots, VAs, PhysPage, Tasks, Shared, Teardown

ASSUME Roots = {1, 2}
ASSUME VAs = {1}
ASSUME PhysPage \in Nat
ASSUME Tasks = {1, 2, 3}

TaskRoot == [t \in Tasks |-> IF t = 1 THEN 1 ELSE 2]

ASSUME Shared \in BOOLEAN
ASSUME Teardown \in BOOLEAN

KeyOf(r, v, shared) ==
    IF shared /\ Shared
    THEN [kind |-> "shared", a |-> PhysPage, v |-> v]
    ELSE [kind |-> "private", a |-> r, v |-> v]

KeySet ==
    { KeyOf(r, v, s) : r \in Roots, v \in VAs, s \in BOOLEAN }

VARIABLES used, owner, waiters, alive

vars == <<used, owner, waiters, alive>>

Init ==
    /\ used = [k \in KeySet |-> FALSE]
    /\ owner = [k \in KeySet |-> 0]
    /\ waiters = [k \in KeySet |-> {}]
    /\ alive = Roots

Acquire(r, v, shared, t) ==
    /\ r = TaskRoot[t]
    /\ r \in alive
    /\ LET k == KeyOf(r, v, shared)
       IN /\ ~used[k]
          /\ used' = [used EXCEPT ![k] = TRUE]
          /\ owner' = [owner EXCEPT ![k] = t]
          /\ UNCHANGED <<waiters, alive>>

Wait(r, v, shared, t) ==
    /\ r = TaskRoot[t]
    /\ r \in alive
    /\ LET k == KeyOf(r, v, shared)
       IN /\ used[k]
          /\ owner[k] /= t
          /\ t \notin waiters[k]
          /\ waiters' = [waiters EXCEPT ![k] = @ \cup {t}]
          /\ UNCHANGED <<used, owner, alive>>

DestroyRoot(r) ==
    /\ r \in alive
    /\ alive' = alive \ {r}
    /\ used' = [k \in KeySet |->
          IF Teardown /\ k.kind = "private" /\ k.a = r
          THEN FALSE ELSE used[k]]
    /\ owner' = [k \in KeySet |->
          IF Teardown /\ k.kind = "private" /\ k.a = r
          THEN 0 ELSE owner[k]]
    /\ waiters' = [k \in KeySet |->
          IF Teardown /\ k.kind = "private" /\ k.a = r
          THEN {}
          ELSE {t \in waiters[k] : TaskRoot[t] /= r}]

Stutter == UNCHANGED vars

Next ==
    \/ \E r \in Roots, v \in VAs, s \in BOOLEAN, t \in Tasks :
        Acquire(r, v, s, t) \/ Wait(r, v, s, t)
    \/ \E r \in Roots : DestroyRoot(r)
    \/ Stutter

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ used \in [KeySet -> BOOLEAN]
    /\ owner \in [KeySet -> Tasks \cup {0}]
    /\ waiters \in [KeySet -> SUBSET Tasks]
    /\ alive \subseteq Roots

\* Shared mappings of the same physical page must produce the same key.
SharedKeyAgrees ==
    \A v \in VAs, r1, r2 \in Roots :
        KeyOf(r1, v, TRUE) = KeyOf(r2, v, TRUE)

\* If both roots use the same shared mapping, they must observe one entry
\* and one owner.  With Shared = FALSE they get two private entries.
SharedSameEntry ==
    \A v \in VAs :
        used[KeyOf(1, v, TRUE)] /\ used[KeyOf(2, v, TRUE)]
        => owner[KeyOf(1, v, TRUE)] = owner[KeyOf(2, v, TRUE)]

\* Private mappings of different roots must not collide.
PrivateDistinct ==
    \A v \in VAs, r1, r2 \in Roots :
        r1 # r2 => KeyOf(r1, v, FALSE) # KeyOf(r2, v, FALSE)

\* No live private entry may name a destroyed root.
NoDeadRootEntry ==
    \A k \in KeySet :
        used[k] /\ k.kind = "private" => k.a \in alive

\* A waiter must belong to a live address space and have a live owner.
WaiterRootAlive ==
    \A k \in KeySet, t \in Tasks :
        t \in waiters[k] => TaskRoot[t] \in alive
NoLostWaiter ==
    \A k \in KeySet : waiters[k] /= {} => owner[k] /= 0

=============================================================================
