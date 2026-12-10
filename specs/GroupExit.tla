---------------------------- MODULE GroupExit -----------------------------
\* exit_group / MM_LOCK / futex-cleanup protocol.
\*
\* The kernel used to implement SYS_EXIT_GROUP by walking every sibling task
\* and setting its state to Exited immediately.  A sibling that was inside a
\* syscall could still have a live `MmLockGuard` on its kernel stack.  Reaping
\* that stack dropped the guard without running Drop, leaving MM_LOCK owned by
\* a task slot that no longer existed; every later user copy spun forever.
\*
\* A blocked sibling is just as dangerous: it can own a PI futex and/or be
\* registered in the PI and normal futex waiter tables.  Marking it Exited
\* directly skips `pi_task_exit` and `futex_task_exit`, leaving dead owners
\* and waiter entries behind.
\*
\* The fixed protocol only sets `force_exit` on siblings.  Running/Ready
\* siblings leave at the next return to user mode, after the syscall (or
\* interrupt) frame has released every kernel lock.  Blocked siblings are
\* woken and leave through the same safe-point check, so their cleanup runs
\* in their own address space.  `mm::release_lock_owner` is a defensive
\* recovery for any stale lock, not part of the normal protocol.
\*
\* Rust                                  TLA+
\*   ----                                  ----
\*   task::exit_other_threads              ExitGroup
\*   task::exit_requested                  SafeExit
\*   syscall_dispatch / interrupt_dispatch ReturnToUser, SafeExit
\*   task::wake_task on a blocked sibling  WakeBlocked
\*   user::pi_task_exit                    SafeExit clears pi_owner
\*   user::futex_task_exit                 SafeExit clears pi_waiter
\*   mm::MM_LOCK guard                    hold[t] / owner
\*   task::reap_exited_locked             Reap
\*   mm::release_lock_owner               Recover (safe config only)
\*
\* Protocol = "forced" is the old implementation: it marks a sibling Exited
\* even while hold[t] / pi_owner[t] / pi_waiter[t] is still set.  Protocol =
\* "safe" is the current implementation.  The key safety invariant is
\* NoReapWithKernelState: a reaped slot has no live MM_LOCK guard and no PI
\* owner/waiter registration.  The complete per-task reaping inventory,
\* including normal futex waiters, poll waits, clear_child_tid, ready-queue
\* membership, on_cpu, the kernel stack and the robust list, is modelled in
\* TaskReap.tla.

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
READY == "ready"
BLOCKED == "blocked"
EXITED == "exited"
UNUSED == "unused"
ModeSet == {RUN, SYS, SPIN, READY, BLOCKED, EXITED, UNUSED}

VARIABLES mode, hold, owner, force, reaped, pi_owner, pi_waiter

vars == <<mode, hold, owner, force, reaped, pi_owner, pi_waiter>>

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
    /\ pi_owner = [t \in Tasks |-> t = Sleeper]
    /\ pi_waiter = [t \in Tasks |-> t = Sleeper]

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
    /\ UNCHANGED <<hold, owner, reaped, pi_owner, pi_waiter>>

\* A syscall critical section drops its MM_LOCK guard.
Release(t) ==
    /\ mode[t] = SYS
    /\ hold[t]
    /\ owner = t
    /\ hold' = [hold EXCEPT ![t] = FALSE]
    /\ owner' = FREE
    /\ UNCHANGED <<mode, force, reaped, pi_owner, pi_waiter>>

\* A task that was spinning on MM_LOCK acquires it once the holder releases.
Acquire(t) ==
    /\ mode[t] = SPIN
    /\ owner = FREE
    /\ owner' = t
    /\ hold' = [hold EXCEPT ![t] = TRUE]
    /\ mode' = [mode EXCEPT ![t] = SYS]
    /\ UNCHANGED <<force, reaped, pi_owner, pi_waiter>>

\* Normal syscall return for a thread that was not asked to exit.
ReturnToUser(t) ==
    /\ mode[t] = SYS
    /\ ~hold[t]
    /\ ~force[t]
    /\ mode' = [mode EXCEPT ![t] = RUN]
    /\ UNCHANGED <<hold, owner, force, reaped, pi_owner, pi_waiter>>

\* Safe point: a forced thread returns to user mode only after dropping every
\* kernel lock.  exit_current runs the PI and normal-futex cleanup here.
SafeExit(t) ==
    /\ Protocol = "safe"
    /\ force[t]
    /\ ~hold[t]
    /\ mode[t] \in {RUN, SYS, READY}
    /\ mode' = [mode EXCEPT ![t] = EXITED]
    /\ pi_owner' = [pi_owner EXCEPT ![t] = FALSE]
    /\ pi_waiter' = [pi_waiter EXCEPT ![t] = FALSE]
    /\ UNCHANGED <<hold, owner, force, reaped>>

\* A blocked thread is woken first.  It must run its own exit path so that
\* PI ownership/waiters and normal futex waiters are cleaned up.
WakeBlocked(t) ==
    /\ Protocol = "safe"
    /\ force[t]
    /\ mode[t] = BLOCKED
    /\ mode' = [mode EXCEPT ![t] = READY]
    /\ UNCHANGED <<hold, owner, force, reaped, pi_owner, pi_waiter>>

\* Defensive recovery implemented by mm::release_lock_owner.  In the safe
\* protocol it is unreachable, because a thread with hold[t] never exits.
Recover(t) ==
    /\ Protocol = "safe"
    /\ mode[t] = EXITED
    /\ hold[t]
    /\ owner = t
    /\ hold' = [hold EXCEPT ![t] = FALSE]
    /\ owner' = FREE
    /\ UNCHANGED <<mode, force, reaped, pi_owner, pi_waiter>>

\* Free an Exited task's slot and kernel stack.  Reap never releases MM_LOCK
\* or futex registrations implicitly: they must have been cleaned up first.
Reap(t) ==
    /\ mode[t] = EXITED
    /\ ~reaped[t]
    /\ reaped' = [reaped EXCEPT ![t] = TRUE]
    /\ mode' = [mode EXCEPT ![t] = UNUSED]
    /\ UNCHANGED <<hold, owner, force, pi_owner, pi_waiter>>

Stutter ==
    UNCHANGED vars

Next ==
    \/ ExitGroup
    \/ \E t \in Tasks : Release(t) \/ Acquire(t) \/ ReturnToUser(t)
    \/ \E t \in Tasks : SafeExit(t) \/ WakeBlocked(t) \/ Recover(t)
    \/ \E t \in Tasks : Reap(t)
    \/ Stutter

ReleaseAny == \E t \in Tasks : Release(t)
AcquireAny == \E t \in Tasks : Acquire(t)
SafeExitAny == \E t \in Tasks : SafeExit(t)
WakeBlockedAny == \E t \in Tasks : WakeBlocked(t)
ReapAny == \E t \in Tasks : Reap(t)

Spec == Init /\ [][Next]_vars
        /\ WF_vars(ReleaseAny)
        /\ WF_vars(AcquireAny)
        /\ WF_vars(SafeExitAny)
        /\ WF_vars(WakeBlockedAny)
        /\ WF_vars(ReapAny)

TypeOK ==
    /\ mode \in [Tasks -> ModeSet]
    /\ hold \in [Tasks -> BOOLEAN]
    /\ owner \in Tasks \cup {FREE}
    /\ force \in [Tasks -> BOOLEAN]
    /\ reaped \in [Tasks -> BOOLEAN]
    /\ pi_owner \in [Tasks -> BOOLEAN]
    /\ pi_waiter \in [Tasks -> BOOLEAN]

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

\* A forced thread may not be Exited while PI/normal-futex registrations are
\* still live; that would skip pi_task_exit/futex_task_exit.
ForcedExitWaitsForCleanup ==
    \A t \in Tasks :
        force[t] /\ (pi_owner[t] \/ pi_waiter[t]) => mode[t] # EXITED

\* Reaping an Exited task must not discard a live MM_LOCK guard.
NoReapWithLock ==
    \A t \in Tasks :
        reaped[t] => ~hold[t]

\* Reaping an Exited task must not discard live PI/futex registrations.
NoReapWithPiState ==
    \A t \in Tasks :
        reaped[t] => ~pi_owner[t] /\ ~pi_waiter[t]

\* Combined kernel-state check used by the fixed config.
NoReapWithKernelState ==
    \A t \in Tasks :
        reaped[t] => ~hold[t] /\ ~pi_owner[t] /\ ~pi_waiter[t]

\* A CPU spinning on MM_LOCK must not be waiting for an Exited owner.
NoSpinOnDeadOwner ==
    \A t \in Tasks :
        mode[t] = SPIN => owner = FREE \/ mode[owner] # EXITED

\* Under fairness the holder eventually releases; in the forced protocol the
\* owner is already Exited and Release is disabled forever.
LockEventuallyFree == (owner # FREE) ~> (owner = FREE)

\* Every sibling asked to exit eventually reaches exit_current.  The caller
\* exits directly, so only force[t] threads are constrained here.
AllForcedExit ==
    \A t \in Tasks :
        force[t] => <>(mode[t] = UNUSED)

=============================================================================
