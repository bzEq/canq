---------------------------- MODULE RobustList -----------------------------
\* Robust futex list cleanup on thread exit.
\*
\* A thread registers a user-space list of robust futexes.  On exit the
\* kernel must walk it and, for every futex still owned by the dying thread:
\*
\*   - clear the owner tid and set FUTEX_OWNER_DIED;
\*   - preserve FUTEX_WAITERS and hand the futex to one waiter;
\*   - make the handed-off waiter observe EOWNERDEAD.
\*
\* The old kernel returns 0 from SYS_SET_ROBUST_LIST and never walks the list,
\* so the word keeps a dead tid and waiters can sleep forever.
\*
\* Robust = "stub" models the current no-op; "clean" models the fixed walk.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, Futexes, Robust

ASSUME Tasks # {}
ASSUME Futexes # {}
ASSUME Robust \in {"clean", "stub"}

NO_OWNER == 0
RUN == "run"
BLOCKED == "blocked"
DEAD == "dead"
UNUSED == "unused"

VARIABLES owner, owner_died, waiters, state, robust_list, death_wake, eownerdead, reaped

vars == <<owner, owner_died, waiters, state, robust_list,
          death_wake, eownerdead, reaped>>

Best(S) == CHOOSE w \in S : \A x \in S : w <= x

Init ==
    /\ owner = [f \in Futexes |-> IF f = 1 THEN 1 ELSE 0]
    /\ owner_died = [f \in Futexes |-> FALSE]
    /\ waiters = [f \in Futexes |->
          IF f = 1 THEN {2} ELSE {}]
    /\ state = [t \in Tasks |->
          IF t = 2 THEN BLOCKED ELSE RUN]
    /\ robust_list = [t \in Tasks |->
          IF t = 1 THEN {1} ELSE {}]
    /\ death_wake = [t \in Tasks |-> FALSE]
    /\ eownerdead = [t \in Tasks |-> FALSE]
    /\ reaped = [t \in Tasks |-> FALSE]

\* Ordinary acquisition of a free futex.
Acquire(t, f) ==
    /\ state[t] = RUN
    /\ owner[f] = NO_OWNER
    /\ ~owner_died[f]
    /\ owner' = [owner EXCEPT ![f] = t]
    /\ robust_list' = [robust_list EXCEPT ![t] = @ \cup {f}]
    /\ UNCHANGED <<owner_died, waiters, state,
                    death_wake, eownerdead, reaped>>

\* Register as a waiter.
Block(t, f) ==
    /\ state[t] = RUN
    /\ owner[f] /= NO_OWNER
    /\ owner[f] /= t
    /\ t \notin waiters[f]
    /\ waiters' = [waiters EXCEPT ![f] = @ \cup {t}]
    /\ state' = [state EXCEPT ![t] = BLOCKED]
    /\ UNCHANGED <<owner, owner_died, robust_list, death_wake,
                    eownerdead, reaped>>

\* Fixed robust-list walk: process one owned futex.
ExitOne(t, f) ==
    /\ Robust = "clean"
    /\ state[t] = RUN
    /\ f \in robust_list[t]
    /\ owner[f] = t
    /\ LET ws == waiters[f]
           empty == ws = {}
           w == IF empty THEN NO_OWNER ELSE Best(ws)
           rest == IF empty THEN ws ELSE ws \ {w}
       IN /\ owner' = [owner EXCEPT ![f] = w]
          /\ owner_died' = [owner_died EXCEPT ![f] = TRUE]
          /\ waiters' = [waiters EXCEPT ![f] = rest]
          /\ robust_list' = [x \in Tasks |->
                  IF x = t THEN robust_list[t] \ {f}
                  ELSE IF ~empty /\ x = w THEN robust_list[x] \cup {f}
                  ELSE robust_list[x]]
          /\ state' = [x \in Tasks |->
                          IF ~empty /\ x = w THEN RUN ELSE state[x]]
          /\ death_wake' = [x \in Tasks |->
                               IF ~empty /\ x = w THEN TRUE ELSE death_wake[x]]
          /\ eownerdead' = [x \in Tasks |->
                               IF ~empty /\ x = w THEN TRUE ELSE eownerdead[x]]
          /\ UNCHANGED <<reaped>>

\* The dying thread has processed every owned futex.
ExitDone(t) ==
    /\ Robust = "clean"
    /\ state[t] = RUN
    /\ robust_list[t] = {}
    /\ \A f \in Futexes : owner[f] /= t
    /\ state' = [state EXCEPT ![t] = DEAD]
    /\ UNCHANGED <<owner, owner_died, waiters, robust_list,
                    death_wake, eownerdead, reaped>>

\* Ordinary unlock of a robust futex: hand it to a waiter, or free it.
Unlock(t, f) ==
    /\ Robust = "clean"
    /\ state[t] = RUN
    /\ owner[f] = t
    /\ f \in robust_list[t]
    /\ LET ws == waiters[f]
           empty == ws = {}
           w == IF empty THEN NO_OWNER ELSE Best(ws)
           rest == IF empty THEN ws ELSE ws \ {w}
       IN /\ owner' = [owner EXCEPT ![f] = w]
          /\ owner_died' = [owner_died EXCEPT ![f] = FALSE]
          /\ waiters' = [waiters EXCEPT ![f] = rest]
          /\ robust_list' = [x \in Tasks |->
                  IF x = t THEN robust_list[t] \ {f}
                  ELSE IF ~empty /\ x = w THEN robust_list[x] \cup {f}
                  ELSE robust_list[x]]
          /\ state' = [x \in Tasks |->
                          IF ~empty /\ x = w THEN RUN ELSE state[x]]
          /\ UNCHANGED <<death_wake, eownerdead, reaped>>

\* Old stub: mark the thread dead without touching the words or list.
ExitStub(t) ==
    /\ Robust = "stub"
    /\ state[t] = RUN
    /\ state' = [state EXCEPT ![t] = DEAD]
    /\ UNCHANGED <<owner, owner_died, waiters, robust_list,
                    death_wake, eownerdead, reaped>>

\* Reap only after the robust list is empty.
Reap(t) ==
    /\ state[t] = DEAD
    /\ robust_list[t] = {}
    /\ ~reaped[t]
    /\ reaped' = [reaped EXCEPT ![t] = TRUE]
    /\ state' = [state EXCEPT ![t] = UNUSED]
    /\ UNCHANGED <<owner, owner_died, waiters, robust_list,
                    death_wake, eownerdead>>

Stutter == UNCHANGED vars

Next ==
    \/ \E t \in Tasks :
        \/ ExitDone(t)
        \/ ExitStub(t)
        \/ Reap(t)
        \/ \E f \in Futexes : Acquire(t, f) \/ Block(t, f) \/
                                ExitOne(t, f) \/ Unlock(t, f)
    \/ Stutter

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ owner \in [Futexes -> Tasks \cup {NO_OWNER}]
    /\ owner_died \in [Futexes -> BOOLEAN]
    /\ waiters \in [Futexes -> SUBSET Tasks]
    /\ state \in [Tasks -> {RUN, BLOCKED, DEAD, UNUSED}]
    /\ robust_list \in [Tasks -> SUBSET Futexes]
    /\ death_wake \in [Tasks -> BOOLEAN]
    /\ eownerdead \in [Tasks -> BOOLEAN]
    /\ reaped \in [Tasks -> BOOLEAN]

\* A live word must not name a dead thread.
NoStaleOwner ==
    \A f \in Futexes :
        owner[f] /= NO_OWNER => state[owner[f]] # DEAD

\* A dead thread's robust list must be empty before its slot is reaped.
RobustListClean ==
    \A t \in Tasks :
        state[t] = DEAD => robust_list[t] = {}

\* A waiter on a futex with a dead owner must be woken by the robust walk.
NoLostWaiter ==
    \A f \in Futexes :
        waiters[f] /= {} => owner[f] /= NO_OWNER

\* Every waiter handed the futex by the robust walk sees EOWNERDEAD.
DeathDelivered ==
    \A t \in Tasks :
        death_wake[t] => eownerdead[t]

ReapedClean ==
    \A t \in Tasks :
        reaped[t] => state[t] = UNUSED /\ robust_list[t] = {}

=============================================================================
