---------------------------- MODULE PiChainDepth ----------------------------
\* Reachability witness for the arbitrary MAX_PI_CHAIN = 8 bound.
\*
\* The full PiChain.tla explores every acquire/block order and is too large
\* with ten tasks.  This witness starts directly in the worst-case chain:
\*
\*   task 1 waits on lock 2 owned by task 2
\*   task 2 waits on lock 3 owned by task 3
\*   ...
\*   task 9 waits on lock 10 owned by task 10
\*
\* Task 1 has the high base priority; everybody else is low.  With
\* FixedChain = FALSE the recursive Fetch stops at MaxChain and the high
\* priority never reaches task 2, violating OwnerInherits.  With FixedChain
\* = TRUE the bound is Cardinality(Tasks), so the chain is fully traversed.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, Locks, MaxChain, FixedChain

ASSUME Tasks = {1, 2, 3, 4, 5, 6, 7, 8, 9, 10}
ASSUME Locks = {2, 3, 4, 5, 6, 7, 8, 9, 10}
ASSUME MaxChain \in Nat /\ MaxChain > 0
ASSUME FixedChain \in BOOLEAN

Base(t) == IF t = 1 THEN 100 ELSE 1

VARIABLES owner, waiters, blocked, pc

vars == <<owner, waiters, blocked, pc>>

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
    Fetch(t, IF FixedChain THEN Cardinality(Tasks) ELSE MaxChain)

Init ==
    /\ owner = [l \in Locks |-> l]
    /\ waiters = [l \in Locks |->
          IF l = 2 THEN {1}
          ELSE IF l > 2 THEN {l - 1}
          ELSE {}]
    /\ blocked = [t \in Tasks |->
          IF t < 10 THEN t + 1 ELSE 0]
    /\ pc = [t \in Tasks |->
          IF t = 10 THEN "run" ELSE "blocked"]

Next == UNCHANGED vars

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ owner \in [Locks -> Tasks]
    /\ waiters \in [Locks -> SUBSET Tasks]
    /\ blocked \in [Tasks -> Locks \cup {0}]
    /\ pc \in [Tasks -> {"run", "blocked"}]

OwnerInherits ==
    \A l \in Locks, t \in Tasks:
        t \in waiters[l] => Eprio(owner[l]) >= Eprio(t)

=============================================================================
