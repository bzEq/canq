---------------------------- MODULE GroupExit -----------------------------
\* exit_group / MM_LOCK protocol.
\*
\* The kernel used to implement SYS_EXIT_GROUP by walking every sibling task
\* and setting its state to Exited immediately.  A sibling that was inside a
\* syscall could still have a live `MmLockGuard` on its kernel stack.  Reaping
\* that stack dropped the guard without running Drop, leaving MM_LOCK owned by
\* a task slot that no longer existed; every later user copy spun forever.
\*
\* The fixed protocol only sets `force_exit` on Running/Ready siblings.  They
\* leave at the next return to user mode, after the syscall (or interrupt)
\* frame has released every kernel lock.  Blocked siblings have no live kernel
\* stack and can be reaped directly.  `mm::release_lock_owner` is a defensive
\* recovery for any stale lock, not part of the normal protocol.
\*
\* Rust                                  TLA+
\*   ----                                  ----
\*   task::exit_other_threads              ExitGroup
\*   task::exit_requested                  SafeExit / BlockedExit
\*   syscall_dispatch / interrupt_dispatch ReturnToUser, SafeExit
\*   mm::MM_LOCK guard                    hold[t] / owner
\*   task::reap_exited_locked             Reap
\*   mm::release_lock_owner               Recover (safe config only)
\*
\* Protocol = "forced" is the old implementation: it marks a sibling Exited
\* even while hold[t] is true.  Protocol = "safe" is the current
\* implementation.  The key safety invariant is ForcedExitWaitsForLock:
\* a forced thread may not be Exited while it still owns MM_LOCK.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, Protocol

ASSUME Tasks = {1, 2, 3, 4}
ASSUME Protocol \in {"safe", "forced"}

Caller == 1
Holder == 2
Waiter == 3
Sleeper == 4
FREE == 0

RUN == "run"
SYS == "sys"
SPIN == "spin"
BLOCKED == "blocked"
EXITED == "exited"
UNUSED == "unused"
ModeSet == {RUN, SYS, SPIN, BLOCKED, EXITED, UNUSED}

VARIABLES mode, hold, owner, force, reaped

vars == <<mode, hold, owner, force, reaped>>

Init ==
    /\ mode = [t \in Tasks |->
          CASE t = Caller  -> RUN
            [] t = Holder  -> SYS
            [] t = Waiter  -> SPIN
            [] OTHER      -> BLOCKED]
    /\ hold = [t \in Tasks |-> t = Holder]
    /\ owner = Holder
    /\ force = [t \in Tasks |-> FALSE]
    /\ reaped = [t \in Tasks |-> FALSE]

\* The caller enters SYS_EXIT_GROUP and exits.  The old implementation marks
\* every sibling Exited immediately; the fixed one only records the request.
ExitGroup ==
    /\ mode[Caller] = RUN
    /\ ~force[Caller]
    /\ force' = [t \in Tasks |-> IF t = Caller THEN FALSE ELSE TRUE]
    /\ mode' = [t \in Tasks |->
          IF t = Caller THEN EXITED
          ELSE IF Protocol = "forced"
                  /\ mode[t] \in {RUN, SYS, SPIN, BLOCKED}
               THEN EXITED
               ELSE mode[t]]
    /\ UNCHANGED <<hold, owner, reaped>>

\* A syscall critical section drops its MM_LOCK guard.
Release(t) ==
    /\ mode[t] = SYS
    /\ hold[t]
    /\ owner = t
    /\ hold' = [hold EXCEPT ![t] = FALSE]
    /\ owner' = FREE
    /\ UNCHANGED <<mode, force, reaped>>

\* A task that was spinning on MM_LOCK acquires it once the holder releases.
Acquire(t) ==
    /\ mode[t] = SPIN
    /\ owner = FREE
    /\ owner' = t
    /\ hold' = [hold EXCEPT ![t] = TRUE]
    /\ mode' = [mode EXCEPT ![t] = SYS]
    /\ UNCHANGED <<force, reaped>>

\* Normal syscall return for a thread that was not asked to exit.
ReturnToUser(t) ==
    /\ mode[t] = SYS
    /\ ~hold[t]
    /\ ~force[t]
    /\ mode' = [mode EXCEPT ![t] = RUN]
    /\ UNCHANGED <<hold, owner, force, reaped>>

\* Safe point: a forced thread returns to user mode only after dropping every
\* kernel lock.  This is the check at the end of syscall_dispatch or in
\* interrupt_dispatch for a user CS.
SafeExit(t) ==
    /\ Protocol = "safe"
    /\ force[t]
    /\ ~hold[t]
    /\ mode[t] \in {RUN, SYS}
    /\ mode' = [mode EXCEPT ![t] = EXITED]
    /\ UNCHANGED <<hold, owner, force, reaped>>

\* Blocked threads are not executing kernel code, so exit_group can reap
\* them directly.
BlockedExit(t) ==
    /\ Protocol = "safe"
    /\ force[t]
    /\ mode[t] = BLOCKED
    /\ mode' = [mode EXCEPT ![t] = EXITED]
    /\ UNCHANGED <<hold, owner, force, reaped>>

\* Defensive recovery implemented by mm::release_lock_owner.  In the safe
\* protocol it is unreachable, because a thread with hold[t] never exits.
Recover(t) ==
    /\ Protocol = "safe"
    /\ mode[t] = EXITED
    /\ hold[t]
    /\ owner = t
    /\ hold' = [hold EXCEPT ![t] = FALSE]
    /\ owner' = FREE
    /\ UNCHANGED <<mode, force, reaped>>

\* Free an Exited task's slot and kernel stack.  Reap never releases MM_LOCK
\* implicitly: the guard must have been dropped before the task exited.
Reap(t) ==
    /\ mode[t] = EXITED
    /\ ~reaped[t]
    /\ reaped' = [reaped EXCEPT ![t] = TRUE]
    /\ mode' = [mode EXCEPT ![t] = UNUSED]
    /\ UNCHANGED <<hold, owner, force>>

Stutter ==
    UNCHANGED vars

Next ==
    \/ ExitGroup
    \/ \E t \in Tasks : Release(t) \/ Acquire(t) \/ ReturnToUser(t)
    \/ \E t \in Tasks : SafeExit(t) \/ BlockedExit(t) \/ Recover(t)
    \/ \E t \in Tasks : Reap(t)
    \/ Stutter

ReleaseAny == \E t \in Tasks : Release(t)
AcquireAny == \E t \in Tasks : Acquire(t)
SafeExitAny == \E t \in Tasks : SafeExit(t)
BlockedExitAny == \E t \in Tasks : BlockedExit(t)
ReapAny == \E t \in Tasks : Reap(t)

Spec == Init /\ [][Next]_vars
        /\ WF_vars(ReleaseAny)
        /\ WF_vars(AcquireAny)
        /\ WF_vars(SafeExitAny)
        /\ WF_vars(BlockedExitAny)
        /\ WF_vars(ReapAny)

TypeOK ==
    /\ mode \in [Tasks -> ModeSet]
    /\ hold \in [Tasks -> BOOLEAN]
    /\ owner \in Tasks \cup {FREE}
    /\ force \in [Tasks -> BOOLEAN]
    /\ reaped \in [Tasks -> BOOLEAN]

\* MM_LOCK may only be owned by a live syscall context that still holds the
\* guard.  A stale owner is exactly the hard-freeze state.
LockOwnerLive ==
    owner = FREE \/
        (mode[owner] = SYS /\ hold[owner] /\ ~reaped[owner])

\* A forced thread may not be Exited while its kernel stack still owns the
\* address-space lock.  This is the direct exit_group bug.
ForcedExitWaitsForLock ==
    \A t \in Tasks :
        force[t] /\ hold[t] => mode[t] # EXITED

\* Reaping an Exited task must not discard a live MM_LOCK guard.
NoReapWithLock ==
    \A t \in Tasks :
        reaped[t] => ~hold[t]

\* A CPU spinning on MM_LOCK must not be waiting for an Exited owner.
NoSpinOnDeadOwner ==
    \A t \in Tasks :
        mode[t] = SPIN => owner = FREE \/ mode[owner] # EXITED

\* Under fairness the holder eventually releases; in the forced protocol the
\* owner is already Exited and Release is disabled forever.
LockEventuallyFree == (owner # FREE) ~> (owner = FREE)

=============================================================================
