---------------------------- MODULE PiRequeue ------------------------------
\* FUTEX_WAIT_REQUEUE_PI / FUTEX_CMP_REQUEUE_PI.
\*
\* A waiter sleeps on a normal futex (the condition variable).  A signaler
\* must atomically move one waiter from the condition queue to the PI mutex
\* queue.  The old implementation only wakes the cond waiter; the waiter
\* can then re-check the condition, miss the signal and sleep again, while
\* the signaler believes it has been requeued.
\*
\*   SignalFixed  move w from CondWaiters to MutexWaiters and wake it
\*   SignalBug    wake w but keep it out of MutexWaiters
\*   UnlockMutex  hand the mutex to a queued waiter
\*   WakeCond     ordinary FUTEX_WAKE, waiter retries the condition
\*
\* Signaled[t] records that t was the waiter selected by a signal.  The
\* fixed path guarantees it ends up owning the mutex or queued behind it.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, Protocol

ASSUME Tasks # {}
ASSUME Protocol \in {"fixed", "bug"}

NO_OWNER == 0
RUN == "run"
WAIT_COND == "wait_cond"
WAIT_MUTEX == "wait_mutex"
StateSet == {RUN, WAIT_COND, WAIT_MUTEX}

VARIABLES mutex_owner, mutex_waiters, cond_waiters, state, signaled

vars == <<mutex_owner, mutex_waiters, cond_waiters, state, signaled>>

Best(S) == CHOOSE w \in S : \A x \in S : w <= x

Init ==
    /\ mutex_owner = NO_OWNER
    /\ mutex_waiters = {}
    /\ cond_waiters = {}
    /\ state = [t \in Tasks |-> RUN]
    /\ signaled = [t \in Tasks |-> FALSE]

WaitCond(t) ==
    /\ state[t] = RUN
    /\ mutex_owner /= t
    /\ ~signaled[t]
    /\ t \notin cond_waiters
    /\ t \notin mutex_waiters
    /\ cond_waiters' = cond_waiters \cup {t}
    /\ state' = [state EXCEPT ![t] = WAIT_COND]
    /\ UNCHANGED <<mutex_owner, mutex_waiters, signaled>>

\* CMP_REQUEUE_PI.  The fixed protocol moves the waiter to the PI queue in
\* the same step.  The bug only wakes it, so the signal can be lost.
Signal ==
    /\ cond_waiters /= {}
    /\ LET w == Best(cond_waiters)
       IN /\ cond_waiters' = cond_waiters \ {w}
          /\ signaled' = [signaled EXCEPT ![w] = TRUE]
          /\ IF Protocol = "fixed"
             THEN /\ mutex_waiters' = mutex_waiters \cup {w}
                  /\ state' = [state EXCEPT ![w] = WAIT_MUTEX]
             ELSE /\ UNCHANGED <<mutex_waiters>>
                  /\ state' = [state EXCEPT ![w] = RUN]
          /\ UNCHANGED <<mutex_owner>>

\* Ordinary FUTEX_WAKE of the condition variable: the waiter retries the
\* condition but is not requeued.
WakeCond ==
    /\ cond_waiters /= {}
    /\ LET w == Best(cond_waiters)
       IN /\ cond_waiters' = cond_waiters \ {w}
          /\ state' = [state EXCEPT ![w] = RUN]
          /\ signaled' = [signaled EXCEPT ![w] = FALSE]
          /\ UNCHANGED <<mutex_owner, mutex_waiters>>

\* The signaler releases the mutex and hands it to the best PI waiter.
UnlockMutex ==
    /\ mutex_owner /= NO_OWNER
    /\ LET owner == mutex_owner
           empty == mutex_waiters = {}
           w == IF empty THEN NO_OWNER ELSE Best(mutex_waiters)
           rest == IF empty THEN mutex_waiters ELSE mutex_waiters \ {w}
       IN /\ mutex_owner' = w
          /\ mutex_waiters' = rest
          /\ state' = [x \in Tasks |->
                          IF ~empty /\ x = w THEN RUN ELSE state[x]]
          /\ signaled' = [x \in Tasks |->
                              IF ~empty /\ x = w THEN FALSE ELSE signaled[x]]
          /\ UNCHANGED <<cond_waiters>>

\* A free mutex can be acquired directly by a running or requeued waiter.
AcquireMutex(t) ==
    /\ mutex_owner = NO_OWNER
    /\ state[t] \in {RUN, WAIT_MUTEX}
    /\ t \notin mutex_waiters
    /\ mutex_owner' = t
    /\ mutex_waiters' = mutex_waiters \ {t}
    /\ state' = [state EXCEPT ![t] = RUN]
    /\ signaled' = [signaled EXCEPT ![t] = FALSE]
    /\ UNCHANGED <<cond_waiters>>

Stutter == UNCHANGED vars

Next ==
    \/ \E t \in Tasks : WaitCond(t) \/ AcquireMutex(t)
    \/ Signal
    \/ WakeCond
    \/ UnlockMutex
    \/ Stutter

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ mutex_owner \in Tasks \cup {NO_OWNER}
    /\ mutex_waiters \subseteq Tasks
    /\ cond_waiters \subseteq Tasks
    /\ state \in [Tasks -> StateSet]
    /\ signaled \in [Tasks -> BOOLEAN]

OneOwner == mutex_waiters = {} \/ mutex_owner /= NO_OWNER
QueuesDisjoint == mutex_waiters \cap cond_waiters = {}
OwnerNotWaiter == mutex_owner = NO_OWNER \/ mutex_owner \notin mutex_waiters

StateMatchesQueue ==
    \A t \in Tasks :
        /\ (state[t] = WAIT_COND) <=> (t \in cond_waiters)
        /\ (state[t] = WAIT_MUTEX) <=> (t \in mutex_waiters)

\* A selected signal waiter must not be left running with no PI queue entry
\* and no mutex ownership.
SignaledGetsMutex ==
    \A t \in Tasks :
        signaled[t] => mutex_owner = t \/ t \in mutex_waiters

NoLostSignaled ==
    signaled /= [t \in Tasks |-> FALSE] => mutex_owner /= NO_OWNER \/ mutex_waiters /= {}

=============================================================================
