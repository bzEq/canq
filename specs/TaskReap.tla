---------------------------- MODULE TaskReap -----------------------------
\* Complete per-task cleanup inventory for task-slot reaping.
\*
\* A task slot may only be returned to `Task::EMPTY` after every kernel
\* object that refers to it has been detached.  The kernel currently has:
\*
\*   per-task resource       cleanup site
\*   ----------------------  --------------------------------------------
\*   mm_lock owner           mm::release_lock_owner / normal Drop
\*   PI futex owner          user::pi_task_exit (handoff or OWNER_DIED)
\*   PI futex waiter         user::pi_task_exit
\*   normal futex waiter     user::futex_task_exit
\*   poll wait registration  task::exit_current (wait_epoch/WAITERS_CPU)
\*   clear_child_tid word    user::clear_child_tid
\*   ready-queue membership  task::exit_current (queue_remove)
\*   on_cpu / current CPU    task::finish_switch (SwitchHandoff.tla)
\*   kernel stack            task::reap_exited_locked
\*   robust list             NOT IMPLEMENTED (SYS_SET_ROBUST_LIST returns 0)
\*
\* Slot-local fields (`fs_base`, signal mask, affinity, FPU slot, wake_seq,
\* wake_at, last_syscall, exit_status, base/eprio) hold no external object;
\* they are overwritten when the slot is reused.  The process-level objects
\* below are released when the last task is reaped or when the zombie is
\* waited for:
\*
\*   fd table (sockets/epoll/eventfd/timerfd/inotify/VFS/PTY)
\*   address space / page tables
\*   process metadata (cwd, sigactions, comm, ctty, pending signals)
\*
\* The model treats each per-task resource as a member of `held[t]`.
\* `ExitCurrent` models the cleanup that `exit_current` must run before the
\* task switches away; `Reap` asserts that only the stack remains.  The
\* "forced" protocol skips ExitCurrent for siblings, and the "stub" robust
\* protocol leaves robust_list behind, so both reproduce a leak.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, Protocol, Robust, Orphan

ASSUME Tasks = {1, 2, 3, 4}
ASSUME Protocol \in {"safe", "forced"}
ASSUME Robust \in {"clean", "stub"}
ASSUME Orphan \in BOOLEAN

Caller == 1
Holder == 2
PiSleeper == 3
Waiter == 4

LIVE == "live"
EXITED == "exited"
UNUSED == "unused"
StateSet == {LIVE, EXITED, UNUSED}

LockResources == {"mm_lock", "kernel_lock"}
ExitResources ==
    {"pi_owner", "pi_waiter", "futex_waiter",
     "poll_wait", "clear_tid", "queued"}
RobustResource == {"robust_list"}
SwitchResource == {"on_cpu"}
StackResource == {"stack"}
AllResources ==
    LockResources \cup ExitResources \cup RobustResource
    \cup SwitchResource \cup StackResource

VARIABLES state, blocked, force, held, proc_tasks, proc_state,
          fds_live, aspace_live, meta_live

vars == <<state, blocked, force, held, proc_tasks, proc_state,
          fds_live, aspace_live, meta_live>>

Init ==
    /\ state = [t \in Tasks |-> LIVE]
    /\ blocked = [t \in Tasks |-> t \in {PiSleeper, Waiter}]
    /\ force = [t \in Tasks |-> FALSE]
    /\ held = [t \in Tasks |->
          (CASE t = Caller    -> {"on_cpu", "robust_list"}
             [] t = Holder    -> {"on_cpu"} \cup LockResources
             [] t = PiSleeper -> {"pi_owner", "pi_waiter", "clear_tid"}
             [] OTHER        -> {"futex_waiter", "poll_wait", "queued"})
          \cup StackResource]
    /\ proc_tasks = Cardinality(Tasks)
    /\ proc_state = "live"
    /\ fds_live = TRUE
    /\ aspace_live = TRUE
    /\ meta_live = TRUE

\* SYS_EXIT_GROUP.  The caller always runs exit_current.  The old forced
\* protocol marks live siblings Exited immediately and skips their cleanup;
\* the safe protocol only records the request.
ExitGroup ==
    /\ state[Caller] = LIVE
    /\ ~force[Caller]
    /\ "mm_lock" \notin held[Caller]
    /\ "kernel_lock" \notin held[Caller]
    /\ force' = [t \in Tasks |-> IF t = Caller THEN FALSE ELSE TRUE]
    /\ state' = [t \in Tasks |->
          IF t = Caller THEN EXITED
          ELSE IF Protocol = "forced" /\ state[t] = LIVE
               THEN EXITED
               ELSE state[t]]
    /\ held' = [t \in Tasks |->
          IF t = Caller
          THEN (held[t] \ ExitResources) \ (IF Robust = "clean" THEN RobustResource ELSE {})
          ELSE held[t]]
    /\ blocked' = [t \in Tasks |->
          IF Protocol = "forced" /\ t # Caller THEN FALSE ELSE blocked[t]]
    /\ UNCHANGED <<proc_tasks, proc_state, fds_live, aspace_live, meta_live>>

\* A syscall drops one of its kernel lock guards at a safe point.
ReleaseLock ==
    \E t \in Tasks, l \in LockResources :
        /\ state[t] = LIVE
        /\ l \in held[t]
        /\ held' = [held EXCEPT ![t] = held[t] \ {l}]
        /\ UNCHANGED <<state, blocked, force, proc_tasks, proc_state,
                       fds_live, aspace_live, meta_live>>

\* A blocked sibling must be woken so it runs its own exit path.
WakeBlocked ==
    \E t \in Tasks :
        /\ Protocol = "safe"
        /\ force[t]
        /\ blocked[t]
        /\ blocked' = [blocked EXCEPT ![t] = FALSE]
        /\ UNCHANGED <<state, force, held, proc_tasks, proc_state,
                       fds_live, aspace_live, meta_live>>

\* exit_current: detach every per-task registration.  The stack and on_cpu
\* remain until the scheduler switch/reap phase.
ExitCurrent ==
    \E t \in Tasks :
        /\ Protocol = "safe"
        /\ state[t] = LIVE
        /\ ~blocked[t]
        /\ "mm_lock" \notin held[t]
        /\ "kernel_lock" \notin held[t]
        /\ held' = [held EXCEPT ![t] =
              (held[t] \ ExitResources) \ (IF Robust = "clean" THEN RobustResource ELSE {})]
        /\ state' = [state EXCEPT ![t] = EXITED]
        /\ UNCHANGED <<blocked, force, proc_tasks, proc_state,
                       fds_live, aspace_live, meta_live>>

\* The context switch clears on_cpu; a stack must not be reaped before this.
SwitchAway ==
    \E t \in Tasks :
        /\ state[t] \in {LIVE, EXITED}
        /\ "on_cpu" \in held[t]
        /\ held' = [held EXCEPT ![t] = held[t] \ SwitchResource]
        /\ UNCHANGED <<state, blocked, force, proc_tasks, proc_state,
                       fds_live, aspace_live, meta_live>>

\* Free the kernel stack and, on the last task, release process resources.
Reap ==
    \E t \in Tasks :
        /\ state[t] = EXITED
        /\ "on_cpu" \notin held[t]
        /\ "stack" \in held[t]
        /\ held' = [held EXCEPT ![t] = held[t] \ StackResource]
        /\ state' = [state EXCEPT ![t] = UNUSED]
        /\ proc_tasks' = proc_tasks - 1
        /\ fds_live' = IF proc_tasks = 1 THEN FALSE ELSE fds_live
        /\ proc_state' = IF proc_tasks = 1 THEN "zombie" ELSE proc_state
        /\ aspace_live' = IF proc_tasks = 1 /\ Orphan THEN FALSE ELSE aspace_live
        /\ UNCHANGED <<blocked, force, meta_live>>

\* wait4 releases the zombie's address space and process metadata.
FreeProc ==
    /\ proc_state = "zombie"
    /\ proc_tasks = 0
    /\ ~fds_live
    /\ proc_state' = "free"
    /\ aspace_live' = FALSE
    /\ meta_live' = FALSE
    /\ UNCHANGED <<state, blocked, force, held, proc_tasks, fds_live>>

Stutter ==
    UNCHANGED vars

Next ==
    \/ ExitGroup
    \/ ReleaseLock
    \/ WakeBlocked
    \/ ExitCurrent
    \/ SwitchAway
    \/ Reap
    \/ FreeProc
    \/ Stutter

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ state \in [Tasks -> StateSet]
    /\ blocked \in [Tasks -> BOOLEAN]
    /\ force \in [Tasks -> BOOLEAN]
    /\ held \in [Tasks -> SUBSET AllResources]
    /\ proc_tasks \in 0..Cardinality(Tasks)
    /\ proc_state \in {"live", "zombie", "free"}
    /\ fds_live \in BOOLEAN
    /\ aspace_live \in BOOLEAN
    /\ meta_live \in BOOLEAN

\* A reaped slot must have no kernel object pointing at it.
ReapRequiresTaskClean ==
    \A t \in Tasks :
        state[t] = UNUSED => held[t] = {}

\* Named checks so a violation identifies the exact missed cleanup.
NoReapMmLock ==
    \A t \in Tasks : state[t] = UNUSED => "mm_lock" \notin held[t]
NoReapKernelLock ==
    \A t \in Tasks : state[t] = UNUSED => "kernel_lock" \notin held[t]
NoReapPiOwner ==
    \A t \in Tasks : state[t] = UNUSED => "pi_owner" \notin held[t]
NoReapPiWaiter ==
    \A t \in Tasks : state[t] = UNUSED => "pi_waiter" \notin held[t]
NoReapFutexWaiter ==
    \A t \in Tasks : state[t] = UNUSED => "futex_waiter" \notin held[t]
NoReapPollWait ==
    \A t \in Tasks : state[t] = UNUSED => "poll_wait" \notin held[t]
NoReapClearTid ==
    \A t \in Tasks : state[t] = UNUSED => "clear_tid" \notin held[t]
NoReapQueued ==
    \A t \in Tasks : state[t] = UNUSED => "queued" \notin held[t]
NoReapOnCpu ==
    \A t \in Tasks : state[t] = UNUSED => "on_cpu" \notin held[t]
NoReapRobustList ==
    \A t \in Tasks : state[t] = UNUSED => "robust_list" \notin held[t]

\* Process-level obligations.
AspaceLiveWhileTasks == proc_tasks > 0 => aspace_live
FdsLiveWhileTasks == proc_tasks > 0 => fds_live
ProcZombieNoTasks ==
    proc_state = "zombie" => proc_tasks = 0 /\ ~fds_live
ProcFreedClean ==
    proc_state = "free" => proc_tasks = 0 /\ ~fds_live
                          /\ ~aspace_live /\ ~meta_live

=============================================================================
