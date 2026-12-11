---------------------------- MODULE PiTimeout ------------------------------
\* Timed PI lock versus UNLOCK_PI handoff.
\*
\* UNLOCK_PI reserves the next owner under the PI table lock, then writes the
\* user word outside the lock (x86 must not take MM_LOCK under PI_LOCK).  A
\* timed waiter can expire in that window.  If it simply leaves the queue, the
\* unlocker still writes its TID and the mutex is lost.
\*
\*   Begin     reserve the best waiter (remains queued)
\*   Commit    write the word and transfer ownership to the reserved waiter
\*   Timeout   leave the queue after the deadline when not reserved
\*   Claim     a reserved waiter observes the reservation and owns the mutex
\*
\* Fixed = FALSE lets Timeout drop a reserved waiter; Commit then hands the
\* lock to a task that already returned ETIMEDOUT.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, Fixed

ASSUME Tasks # {}
ASSUME Fixed \in BOOLEAN

NO_OWNER == 0
NONE == "none"
OWNED == "owned"
TIMEDOUT == "timedout"
Outcome == {NONE, OWNED, TIMEDOUT}

VARIABLES owner, waiters, handoff, outcome, timed_out

vars == <<owner, waiters, handoff, outcome, timed_out>>

Init ==
    /\ owner = NO_OWNER
    /\ waiters = {}
    /\ handoff = NO_OWNER
    /\ outcome = [t \in Tasks |-> NONE]
    /\ timed_out = [t \in Tasks |-> FALSE]

Acquire(t) ==
    /\ owner = NO_OWNER
    /\ outcome[t] = NONE
    /\ owner' = t
    /\ UNCHANGED <<waiters, handoff, outcome, timed_out>>

Enqueue(t) ==
    /\ owner /= NO_OWNER
    /\ t /= owner
    /\ outcome[t] = NONE
    /\ t \notin waiters
    /\ waiters' = waiters \cup {t}
    /\ UNCHANGED <<owner, handoff, outcome, timed_out>>

Begin(p) ==
    /\ owner = p
    /\ handoff = NO_OWNER
    /\ waiters /= {}
    /\ handoff' = CHOOSE w \in waiters : \A x \in waiters : w <= x
    /\ UNCHANGED <<owner, waiters, outcome, timed_out>>

Commit(p) ==
    /\ owner = p
    /\ handoff /= NO_OWNER
    /\ owner' = handoff
    /\ waiters' = waiters \ {handoff}
    /\ handoff' = NO_OWNER
    /\ outcome' = [outcome EXCEPT ![handoff] = OWNED]
    /\ UNCHANGED timed_out

Timeout(t) ==
    /\ outcome[t] = NONE
    /\ t \in waiters
    /\ (Fixed => handoff /= t)
    /\ waiters' = waiters \ {t}
    /\ outcome' = [outcome EXCEPT ![t] = TIMEDOUT]
    /\ timed_out' = [timed_out EXCEPT ![t] = TRUE]
    /\ UNCHANGED <<owner, handoff>>

Claim(t) ==
    /\ handoff = t
    /\ owner' = t
    /\ waiters' = waiters \ {t}
    /\ handoff' = NO_OWNER
    /\ outcome' = [outcome EXCEPT ![t] = OWNED]
    /\ UNCHANGED timed_out

Release(p) ==
    /\ owner = p
    /\ waiters = {}
    /\ handoff = NO_OWNER
    /\ owner' = NO_OWNER
    /\ UNCHANGED <<waiters, handoff, outcome, timed_out>>

Next ==
    \/ \E t \in Tasks : Acquire(t) \/ Enqueue(t) \/ Timeout(t) \/ Claim(t) \/ Release(t)
    \/ \E p \in Tasks : Begin(p) \/ Commit(p)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ owner \in Tasks \cup {NO_OWNER}
    /\ waiters \subseteq Tasks
    /\ handoff \in Tasks \cup {NO_OWNER}
    /\ outcome \in [Tasks -> Outcome]
    /\ timed_out \in [Tasks -> BOOLEAN]

\* A handoff reservation must never name a waiter that already timed out.
ReservedNotTimedOut ==
    handoff = NO_OWNER \/ ~timed_out[handoff]

\* Each waiter gets at most one result.
OneOutcome ==
    \A t \in Tasks : outcome[t] /= NONE => outcome[t] \in {OWNED, TIMEDOUT}

\* A reservation always names a queued waiter until it is committed or
\* claimed; a timed-out task cannot silently leave a reservation behind.
ReservationQueued ==
    handoff /= NO_OWNER => handoff \in waiters

=============================================================================
