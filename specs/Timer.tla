------------------------------ MODULE Timer ------------------------------
\* Blocking sleep over a global deadline queue.
\*
\* The kernel inserts a timer and marks the task BLOCKED while holding the
\* timer lock; the timer interrupt pops expired nodes and wakes their tasks.
\* This model checks that the handshake cannot lose a wakeup or wake early.
\*
\*   Rust                                  TLA+
\*   ----                                  ----
\*   timer::sleep_ticks (insert + block)   Sleep
\*   supervisor timer interrupt            Tick
\*   timer::handle_expired                 Expire
\*   sleeping task resumes                 Finish

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Tasks, MaxTime, MaxSleeps

ASSUME Tasks /= {} /\ MaxTime \in Nat /\ MaxTime > 0 /\ MaxSleeps \in Nat

VARIABLES now, status, timers, woke_at, woke_deadline, woke, ops

vars == <<now, status, timers, woke_at, woke_deadline, woke, ops>>

Statuses == {"running", "blocked", "ready"}
Timer == [task: Tasks, deadline: 0..MaxTime]

Init ==
    /\ now = 0
    /\ status = [t \in Tasks |-> "running"]
    /\ timers = {}
    /\ woke_at = [t \in Tasks |-> 0]
    /\ woke_deadline = [t \in Tasks |-> 0]
    /\ woke = {}
    /\ ops = 0

\* Insert a deadline and block atomically, matching the timer-lock section.
Sleep(t, d) ==
    /\ ops < MaxSleeps
    /\ status[t] = "running"
    /\ d \in 1..MaxTime
    /\ d > now
    /\ \A r \in timers : r.task /= t
    /\ status' = [status EXCEPT ![t] = "blocked"]
    /\ timers' = timers \cup {[task |-> t, deadline |-> d]}
    /\ ops' = ops + 1
    /\ UNCHANGED <<now, woke_at, woke_deadline, woke>>

\* The periodic timer interrupt advances the clock.
Tick ==
    /\ now < MaxTime
    /\ now' = now + 1
    /\ UNCHANGED <<status, timers, woke_at, woke_deadline, woke, ops>>

ExpireTask(t, d) ==
    /\ [task |-> t, deadline |-> d] \in timers
    /\ status[t] = "blocked"
    /\ d <= now
    /\ timers' = timers \ {[task |-> t, deadline |-> d]}
    /\ status' = [status EXCEPT ![t] = "ready"]
    /\ woke_at' = [woke_at EXCEPT ![t] = now]
    /\ woke_deadline' = [woke_deadline EXCEPT ![t] = d]
    /\ woke' = woke \cup {t}
    /\ UNCHANGED <<now, ops>>

Expire(t) == \E d \in 1..MaxTime : ExpireTask(t, d)

\* The woken task resumes from sleep.
Finish(t) ==
    /\ status[t] = "ready"
    /\ status' = [status EXCEPT ![t] = "running"]
    /\ UNCHANGED <<now, timers, woke_at, woke_deadline, woke, ops>>

Next ==
    \/ \E t \in Tasks : \E d \in 1..MaxTime : Sleep(t, d)
    \/ Tick
    \/ \E t \in Tasks : Expire(t)
    \/ \E t \in Tasks : Finish(t)

Spec == Init /\ [][Next]_vars

Fairness == WF_vars(Tick) /\ \A t \in Tasks : WF_vars(Expire(t))
LiveSpec == Spec /\ Fairness

TypeOK ==
    /\ now \in 0..MaxTime
    /\ status \in [Tasks -> Statuses]
    /\ timers \subseteq Timer
    /\ woke_at \in [Tasks -> 0..MaxTime]
    /\ woke_deadline \in [Tasks -> 0..MaxTime]
    /\ woke \subseteq Tasks
    /\ ops \in 0..MaxSleeps

\* A blocked task always has exactly one queued timer (no lost wakeup).
BlockedHasTimer ==
    \A t \in Tasks :
        (status[t] = "blocked") <=>
            (\E r \in timers : r.task = t)

ReadyHasNoTimer ==
    \A t \in Tasks :
        status[t] = "ready" =>
            (\A r \in timers : r.task /= t)

TimerUnique ==
    \A r1, r2 \in timers : r1 /= r2 => r1.task /= r2.task

\* Wakeups only happen at or after the requested deadline.
WakeNotEarly ==
    \A t \in woke : woke_at[t] >= woke_deadline[t]

\* Under fairness the queue eventually drains and every sleeper wakes.
PendingDrains ==
    (timers /= {}) ~> (timers = {})

SleepWakes ==
    \A t \in Tasks :
        (status[t] = "blocked") ~> (status[t] = "ready")

=============================================================================
