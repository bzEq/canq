------------------------------ MODULE PiDeath -------------------------------
\* PI futex owner death, EOWNERDEAD, table repair and FUTEX_WAITERS.
\*
\* The word is modelled by `owner`, `owner_died` and `waiters_bit`; the PI
\* table owner is `table_owner`.  A healthy acquisition keeps the two owners
\* equal.  The old implementation returned 0 when it acquired a dead owner's
\* futex and never repaired `table_owner`, so later waiters saw a word owner
\* that did not match the table and retried forever.
\*
\* Actions:
\*   Lock       acquire an unlocked, not-owner-died word
\*   DeadLock   acquire a word with FUTEX_OWNER_DIED
\*   Block      register as a waiter and set FUTEX_WAITERS
\*   Unlock     direct handoff with no OWNER_DIED
\*   OwnerExit  handoff with OWNER_DIED / EOWNERDEAD
\*   Wake       the handed-off waiter runs and observes the death
\*
\* Bug flags:
\*   RepairTable = FALSE   DeadLock leaves table_owner stale
\*   ReportDeath = FALSE   OwnerExit does not deliver EOWNERDEAD
\*   SetWaiters  = FALSE   Block/handoff never sets FUTEX_WAITERS

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, RepairTable, ReportDeath, SetWaiters

ASSUME Tasks # {}
ASSUME RepairTable \in BOOLEAN
ASSUME ReportDeath \in BOOLEAN
ASSUME SetWaiters \in BOOLEAN

NO_OWNER == 0
RUN == "run"
BLOCKED == "blocked"
DEAD == "dead"

VARIABLES owner, table_owner, owner_died, waiters_bit,
          waiters, state, woken, death_wake, eownerdead

vars == <<owner, table_owner, owner_died, waiters_bit,
          waiters, state, woken, death_wake, eownerdead>>

Best(S) ==
    CHOOSE w \in S : \A x \in S : w <= x

Init ==
    /\ owner = NO_OWNER
    /\ table_owner = NO_OWNER
    /\ owner_died = FALSE
    /\ waiters_bit = FALSE
    /\ waiters = {}
    /\ state = [t \in Tasks |-> RUN]
    /\ woken = [t \in Tasks |-> FALSE]
    /\ death_wake = [t \in Tasks |-> FALSE]
    /\ eownerdead = [t \in Tasks |-> FALSE]

Lock(t) ==
    /\ state[t] = RUN
    /\ owner = NO_OWNER
    /\ ~owner_died
    /\ owner' = t
    /\ table_owner' = t
    /\ eownerdead' = [eownerdead EXCEPT ![t] = FALSE]
    /\ UNCHANGED <<owner_died, waiters_bit, waiters, state,
                    woken, death_wake>>

DeadLock(t) ==
    /\ state[t] = RUN
    /\ owner = NO_OWNER
    /\ owner_died
    /\ owner' = t
    /\ table_owner' = IF RepairTable THEN t ELSE NO_OWNER
    /\ owner_died' = FALSE
    /\ eownerdead' = [eownerdead EXCEPT ![t] = TRUE]
    /\ UNCHANGED <<waiters_bit, waiters, state, woken, death_wake>>

Block(t) ==
    /\ state[t] = RUN
    /\ owner /= NO_OWNER
    /\ owner /= t
    /\ t \notin waiters
    /\ waiters' = waiters \cup {t}
    /\ state' = [state EXCEPT ![t] = BLOCKED]
    /\ waiters_bit' = IF SetWaiters THEN TRUE ELSE waiters_bit
    /\ UNCHANGED <<owner, table_owner, owner_died, woken, death_wake,
                    eownerdead>>

\* Normal unlock hands the futex to one waiter without OWNER_DIED.
Unlock(t) ==
    /\ owner = t
    /\ state[t] = RUN
    /\ LET empty == waiters = {}
           w == IF empty THEN NO_OWNER ELSE Best(waiters)
           rest == IF empty THEN waiters ELSE waiters \ {w}
       IN /\ owner' = w
          /\ table_owner' = w
          /\ owner_died' = FALSE
          /\ waiters' = rest
          /\ waiters_bit' =
                IF SetWaiters /\ rest /= {} THEN TRUE ELSE FALSE
          /\ woken' = [x \in Tasks |->
                          IF ~empty /\ x = w THEN TRUE ELSE woken[x]]
          /\ death_wake' = [x \in Tasks |->
                               IF ~empty /\ x = w THEN FALSE ELSE death_wake[x]]
          /\ UNCHANGED <<state, eownerdead>>

\* Owner death: hand ownership to the best waiter with FUTEX_OWNER_DIED.
OwnerExit(t) ==
    /\ owner = t
    /\ state[t] = RUN
    /\ LET empty == waiters = {}
           w == IF empty THEN NO_OWNER ELSE Best(waiters)
           rest == IF empty THEN waiters ELSE waiters \ {w}
       IN /\ owner' = w
          /\ table_owner' = w
          /\ owner_died' = TRUE
          /\ waiters' = rest
          /\ waiters_bit' =
                IF SetWaiters /\ rest /= {} THEN TRUE ELSE FALSE
          /\ state' = [state EXCEPT ![t] = DEAD]
          /\ woken' = [x \in Tasks |->
                          IF ~empty /\ x = w THEN TRUE ELSE woken[x]]
          /\ death_wake' = [x \in Tasks |->
                               IF ~empty /\ x = w THEN TRUE ELSE death_wake[x]]
          /\ eownerdead' = [x \in Tasks |->
                               IF ReportDeath /\ ~empty /\ x = w
                               THEN TRUE ELSE eownerdead[x]]

\* The handed-off waiter runs.  Its pending OWNER_DIED bit is consumed when
\* it next acquires; eownerdead remains set for the caller to observe.
Wake(t) ==
    /\ woken[t]
    /\ state[t] = BLOCKED
    /\ woken' = [woken EXCEPT ![t] = FALSE]
    /\ state' = [state EXCEPT ![t] = RUN]
    /\ death_wake' = [death_wake EXCEPT ![t] = FALSE]
    /\ owner_died' = FALSE
    /\ UNCHANGED <<owner, table_owner, waiters_bit, waiters, eownerdead>>

Stutter == UNCHANGED vars

Next ==
    \/ \E t \in Tasks :
        Lock(t) \/ DeadLock(t) \/ Block(t) \/ Unlock(t) \/
        OwnerExit(t) \/ Wake(t)
    \/ Stutter

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ owner \in Tasks \cup {NO_OWNER}
    /\ table_owner \in Tasks \cup {NO_OWNER}
    /\ owner_died \in BOOLEAN
    /\ waiters_bit \in BOOLEAN
    /\ waiters \subseteq Tasks
    /\ state \in [Tasks -> {RUN, BLOCKED, DEAD}]
    /\ woken \in [Tasks -> BOOLEAN]
    /\ death_wake \in [Tasks -> BOOLEAN]
    /\ eownerdead \in [Tasks -> BOOLEAN]

OneOwner == waiters = {} \/ owner /= NO_OWNER
WaiterNotOwner == owner = NO_OWNER \/ owner \notin waiters

\* The word owner and the PI table owner must never diverge.
TableMatchesWord == table_owner = owner

\* A registered waiter must be visible through the word's WAITERS bit.
WaitersBit == waiters /= {} => waiters_bit

\* A waiter woken by owner death must receive EOWNERDEAD.
DeathDelivered ==
    \A t \in Tasks : death_wake[t] => eownerdead[t]

\* A live owner must not be a waiter on its own futex.
OwnerNotWaiter == owner = NO_OWNER \/ owner \notin waiters

=============================================================================
