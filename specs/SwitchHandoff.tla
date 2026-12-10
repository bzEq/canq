---------------------------- MODULE SwitchHandoff -----------------------------
\* Task.on_cpu / PREV_TASK / finish_switch / reap handoff.
\*
\* A CPU switches from `out` to `in`:
\*   - if `out` was Running it goes back to the ready queue, but stays
\*     on_cpu=true until the incoming context finishes the switch;
\*   - `in` becomes Running, on_cpu=true, CURRENT[c]=in;
\*   - PREV_TASK[c]=out;
\*   - the incoming task calls finish_switch(c), which clears out.on_cpu
\*     and then reaps exited tasks.
\*
\* Fixed = TRUE models the required protocol: finish uses PREV_TASK[c] on
\* the CPU that performed the switch, and reap requires !on_cpu.  Fixed =
\* FALSE models two failure modes:
\*   - finish clears a global "last outgoing" task instead of PREV_TASK[c];
\*   - reap ignores on_cpu and frees a stack that is still current/on-CPU.
\*
\* Checked invariants:
\*   NoDoubleRun, OnCpuIsCurrentOrOutgoing, NoReapLive, NoDoubleReap,
\*   HandoffMatchesPrev.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS CPUs, Tasks, Fixed

ASSUME CPUs = {0, 1}
ASSUME Tasks = {1, 2, 3, 4}
ASSUME Fixed \in BOOLEAN

UNUSED == "unused"
READY == "ready"
RUNNING == "running"
EXITED == "exited"
StateSet == {UNUSED, READY, RUNNING, EXITED}

VARIABLES state, cpu, on_cpu, current, prev, ready, reaped, last_out, handoff

vars == <<state, cpu, on_cpu, current, prev, ready, reaped, last_out, handoff>>

Init ==
    /\ state = [t \in Tasks |-> IF t \in {1, 2} THEN RUNNING ELSE READY]
    /\ cpu = [t \in Tasks |-> IF t = 1 THEN 0 ELSE IF t = 2 THEN 1 ELSE 0]
    /\ on_cpu = [t \in Tasks |-> t \in {1, 2}]
    /\ current = [c \in CPUs |-> IF c = 0 THEN 1 ELSE 2]
    /\ prev = [c \in CPUs |-> 0]
    /\ ready = Tasks \ {1, 2}
    /\ reaped = [t \in Tasks |-> FALSE]
    /\ last_out = 0
    /\ handoff = [c \in CPUs |-> [out |-> 0, inv |-> 0, done |-> TRUE]]

\* The outgoing task is queued (if Running) but remains on_cpu until the
\* incoming task calls finish_switch on this CPU.
Switch(c, next) ==
    /\ handoff[c].done          \* finish the previous switch first
    /\ next \in ready
    /\ ~on_cpu[next]
    /\ state[next] = READY
    /\ LET out == current[c]
           was_running == state[out] = RUNNING
       IN /\ handoff' = [handoff EXCEPT ![c] =
              [out |-> out, inv |-> next, done |-> FALSE]]
          /\ last_out' = out
          /\ state' = [state EXCEPT
              ![out] = IF was_running THEN READY ELSE state[out],
              ![next] = RUNNING]
          /\ ready' = (ready \ {next}) \cup (IF was_running THEN {out} ELSE {})
          /\ cpu' = [cpu EXCEPT ![next] = c]
          /\ on_cpu' = [on_cpu EXCEPT ![next] = TRUE]
          /\ current' = [current EXCEPT ![c] = next]
          /\ prev' = [prev EXCEPT ![c] = out]
          /\ UNCHANGED <<reaped>>

\* Correct finish: the incoming task is current on this CPU, and the
\* outgoing task is exactly PREV_TASK[c].
Finish(c) ==
    /\ Fixed
    /\ handoff[c].done = FALSE
    /\ current[c] = handoff[c].inv
    /\ prev[c] \in Tasks
    /\ on_cpu' = [on_cpu EXCEPT ![prev[c]] = FALSE]
    /\ handoff' = [handoff EXCEPT ![c].done = TRUE]
    /\ UNCHANGED <<state, cpu, current, prev, ready, reaped, last_out>>

\* Buggy finish: uses a global last-outgoing task instead of PREV_TASK[c].
FinishWrong(c) ==
    /\ ~Fixed
    /\ handoff[c].done = FALSE
    /\ current[c] = handoff[c].inv
    /\ last_out \in Tasks
    /\ on_cpu' = [on_cpu EXCEPT ![last_out] = FALSE]
    /\ handoff' = [handoff EXCEPT ![c].done = TRUE]
    /\ UNCHANGED <<state, cpu, current, prev, ready, reaped, last_out>>

\* Mark the current task Exited.  It stays current and on_cpu until the
\* switch/finish sequence completes.
Exit(c) ==
    /\ handoff[c].done          \* the incoming context has finished
    /\ state[current[c]] = RUNNING
    /\ state' = [state EXCEPT ![current[c]] = EXITED]
    /\ ready' = ready \ {current[c]}
    /\ UNCHANGED <<cpu, on_cpu, current, prev, reaped, last_out, handoff>>

\* Reap one Exited task.  The fixed protocol requires that it is not
\* on_cpu and not current on any CPU.  The buggy protocol ignores on_cpu.
Reap(c, t) ==
    /\ handoff[c].done
    /\ state[t] = EXITED
    /\ cpu[t] = c
    /\ ~reaped[t]
    /\ (Fixed => ~on_cpu[t] /\ ~(\E d \in CPUs : current[d] = t))
    /\ reaped' = [reaped EXCEPT ![t] = TRUE]
    /\ state' = [state EXCEPT ![t] = UNUSED]
    /\ ready' = ready \ {t}
    /\ UNCHANGED <<cpu, on_cpu, current, prev, last_out, handoff>>

\* A fully settled state is legal; this self-loop keeps TLC's deadlock
\* detector focused on an unfinished switch/reap.
Quiescent ==
    /\ \A c \in CPUs : handoff[c].done
    /\ ready = {}
    /\ \A t \in Tasks :
        state[t] = UNUSED \/ state[t] = EXITED \/
        (\E c \in CPUs : current[c] = t)
    /\ UNCHANGED vars

Next ==
    \/ \E c \in CPUs, t \in ready : Switch(c, t)
    \/ \E c \in CPUs : Finish(c) \/ FinishWrong(c) \/ Exit(c)
    \/ \E c \in CPUs, t \in Tasks : Reap(c, t)
    \/ Quiescent

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ state \in [Tasks -> StateSet]
    /\ cpu \in [Tasks -> CPUs]
    /\ on_cpu \in [Tasks -> BOOLEAN]
    /\ current \in [CPUs -> Tasks]
    /\ prev \in [CPUs -> Tasks \cup {0}]
    /\ ready \subseteq Tasks
    /\ reaped \in [Tasks -> BOOLEAN]
    /\ last_out \in Tasks \cup {0}
    /\ \A c \in CPUs :
        /\ handoff[c].out \in Tasks \cup {0}
        /\ handoff[c].inv \in Tasks \cup {0}
        /\ handoff[c].done \in BOOLEAN

NoDoubleRun ==
    \A t \in Tasks :
        \A c1, c2 \in CPUs : c1 # c2 => ~(current[c1] = t /\ current[c2] = t)

\* A task still marked on_cpu is either the current task of some CPU or the
\* outgoing task of an unfinished switch.  It must never be selectable.
OnCpuIsCurrentOrOutgoing ==
    \A t \in Tasks :
        on_cpu[t] =>
            \/ \E c \in CPUs : current[c] = t
            \/ \E c \in CPUs : handoff[c].done = FALSE /\ handoff[c].out = t

NoReapLive ==
    \A t \in Tasks :
        reaped[t] => ~on_cpu[t] /\ ~(\E c \in CPUs : current[c] = t)

NoDoubleReap ==
    \A t \in Tasks : reaped[t] => state[t] = UNUSED

HandoffMatchesPrev ==
    \A c \in CPUs :
        handoff[c].done = FALSE => prev[c] = handoff[c].out

=============================================================================
