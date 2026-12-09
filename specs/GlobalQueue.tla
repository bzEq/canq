--------------------------- MODULE GlobalQueue ----------------------------
\* Stage 1 x86_64 scheduler: one global FIFO ready queue.
\*
\* Each CPU has at most one current task.  A task is in exactly one logical
\* state: init (not spawned yet), ready, running, blocked, or done.  During a
\* handoff a task may still be `on_cpu` while its queue entry already exists;
\* `Schedule` must ignore such an entry until `Switch` clears `on_cpu`.
\* Pinned tasks may be taken only by their home CPU; unpinned tasks may be
\* taken by any CPU.  The queue is FIFO among tasks eligible for the
\* scheduling CPU.
\*
\* The implementation maps this model to:
\*
\*   q          -> the single `READY` array protected by SCHED_LOCK
\*   run[c]     -> CURRENT[c]
\*   on_cpu     -> Task.on_cpu / PREV_TASK; cleared by finish_switch
\*   Pinned     -> Task.affinity = Some(HomeCpu)
\*   Schedule   -> queue_pop_for(cpu), which skips on_cpu tasks
\*   Yield      -> yield_now requeues the current task
\*   Switch     -> the context switch completes; finish_switch clears on_cpu
\*   Block      -> block_current
\*   Wake       -> wake_task / block-wait wakeup
\*   Finish     -> exit_current
\*
\* The kernel runs every queue operation with IRQs disabled under
\* SCHED_LOCK, so each action is atomic with respect to the other CPUs;
\* the model uses interleaving for the same reason.  `irq_enabled` models
\* the local interrupt mask: `Preempt` is a timer/IPI interrupt and is only
\* enabled while interrupts are on, while Yield/Block/Finish enter the
\* scheduler with interrupts off and Switch re-enables them.  This is still
\* an action-boundary model; it does not model instruction-level GS/swapgs
\* or a stale current-task read inside one C/Rust expression.  Running-task
\* migration is deliberately outside this model: Stage 1 only changes
\* affinity, and a running task moves after its next yield.

EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS CPUs, Tasks, Pinned, HomeCpu, CanBlock, RespectOnCpu

ASSUME CPUs # {}
ASSUME Tasks # {}
ASSUME 0 \notin Tasks
ASSUME HomeCpu \in CPUs
ASSUME Pinned \subseteq Tasks

None == 0

VARIABLES q, run, blocked, done, init, on_cpu, irq_enabled

vars == <<q, run, blocked, done, init, on_cpu, irq_enabled>>

Eligible(t, c) == t \notin Pinned \/ c = HomeCpu

\* The production model sets RespectOnCpu = TRUE.  The intentionally failing
\* GlobalQueueRace.cfg sets it to FALSE to demonstrate that ignoring on_cpu
\* lets two CPUs run the same task, violating NoDoubleRun.
CanRun(t, c) == Eligible(t, c) /\ (RespectOnCpu => t \notin on_cpu)

Running(t) == \E c \in CPUs: run[c] = t
QCount(t) == Cardinality({i \in 1..Len(q): q[i] = t})
RunCount(t) == Cardinality({c \in CPUs: run[c] = t})

\* Logical placement.  A queued task that is also still on_cpu is counted as
\* running: the queue entry is a handoff artifact, not a second placement.
Places(t) ==
    (IF t \in init THEN 1 ELSE 0)
    + (IF t \in done THEN 1 ELSE 0)
    + (IF t \notin init /\ t \notin done THEN
           (IF Running(t) THEN 1
            ELSE IF t \in blocked \/ QCount(t) > 0 THEN 1
            ELSE 0)
       ELSE 0)

RECURSIVE RemoveAt(_, _)
RemoveAt(s, i) ==
    IF i = 1 THEN Tail(s)
    ELSE <<Head(s)>> \o RemoveAt(Tail(s), i - 1)

\* First task in the global queue that CPU c is allowed to run and that is
\* not still executing on another CPU.
FirstEligible(c) ==
    CHOOSE i \in 1..Len(q):
        /\ CanRun(q[i], c)
        /\ \A j \in 1..i - 1: ~CanRun(q[j], c)

Init ==
    /\ q = <<>>
    /\ run = [c \in CPUs |-> None]
    /\ blocked = {}
    /\ done = {}
    /\ init = Tasks
    /\ on_cpu = {}
    /\ irq_enabled = CPUs

Spawn(t) ==
    /\ t \in init
    /\ init' = init \ {t}
    /\ q' = Append(q, t)
    /\ UNCHANGED <<run, blocked, done, on_cpu, irq_enabled>>

Schedule(c) ==
    /\ run[c] = None
    /\ \E i \in 1..Len(q): CanRun(q[i], c)
    /\ LET i == FirstEligible(c) IN
        /\ run' = [run EXCEPT ![c] = q[i]]
        /\ q' = RemoveAt(q, i)
        /\ on_cpu' = on_cpu \cup {q[i]}
        /\ UNCHANGED <<blocked, done, init, irq_enabled>>

\* Requeue the current task, but leave it on_cpu until Switch completes.
Yield(c) ==
    /\ run[c] # None
    /\ QCount(run[c]) = 0
    /\ run[c] \notin blocked
    /\ run[c] \notin done
    /\ q' = Append(q, run[c])
    /\ irq_enabled' = irq_enabled \ {c}
    /\ UNCHANGED <<run, blocked, done, init, on_cpu>>

\* Mark the current task blocked; it stays on_cpu until Switch completes.
Block(c) ==
    /\ CanBlock
    /\ run[c] # None
    /\ QCount(run[c]) = 0
    /\ run[c] \notin blocked
    /\ run[c] \notin done
    /\ blocked' = blocked \cup {run[c]}
    /\ irq_enabled' = irq_enabled \ {c}
    /\ UNCHANGED <<q, run, done, init, on_cpu>>

\* A waker may queue a task while the old CPU has not switched away yet.
Wake(t) ==
    /\ t \in blocked
    /\ blocked' = blocked \ {t}
    /\ q' = Append(q, t)
    /\ UNCHANGED <<run, done, init, on_cpu, irq_enabled>>

Finish(c) ==
    /\ run[c] # None
    /\ QCount(run[c]) = 0
    /\ run[c] \notin blocked
    /\ run[c] \notin done
    /\ done' = done \cup {run[c]}
    /\ irq_enabled' = irq_enabled \ {c}
    /\ UNCHANGED <<q, blocked, init, run, on_cpu>>

\* Complete the handoff.  The outgoing task is now off-CPU, so another CPU
\* may select it from q.
Switch(c) ==
    /\ run[c] # None
    /\ LET t == run[c] IN
        /\ (QCount(t) > 0 \/ t \in blocked \/ t \in done)
        /\ run' = [run EXCEPT ![c] = None]
        /\ on_cpu' = on_cpu \ {t}
        /\ irq_enabled' = irq_enabled \cup {c}
        /\ UNCHANGED <<q, blocked, done, init>>

\* Timer/IPI interrupt: a running task is preempted and requeued.  The
\* interrupt is only delivered while the local IRQ mask is clear of that CPU;
\* the scheduler then completes the switch with interrupts off.
Preempt(c) ==
    /\ c \in irq_enabled
    /\ run[c] # None
    /\ QCount(run[c]) = 0
    /\ run[c] \notin blocked
    /\ run[c] \notin done
    /\ q' = Append(q, run[c])
    /\ irq_enabled' = irq_enabled \ {c}
    /\ UNCHANGED <<run, blocked, done, init, on_cpu>>

Next ==
    \/ \E t \in Tasks: Spawn(t) \/ Wake(t)
    \/ \E c \in CPUs:
        Schedule(c) \/ Yield(c) \/ Block(c) \/ Finish(c) \/ Preempt(c) \/ Switch(c)

Fairness ==
    /\ \A t \in Tasks: WF_vars(Spawn(t))
    /\ \A c \in CPUs: WF_vars(Schedule(c))
    /\ \A c \in CPUs: WF_vars(Yield(c) \/ Block(c) \/ Finish(c))
    /\ \A c \in CPUs: SF_vars(Finish(c))
    /\ \A c \in CPUs: WF_vars(Switch(c))

Spec == Init /\ [][Next]_vars /\ Fairness

TypeOK ==
    /\ q \in Seq(Tasks)
    /\ run \in [CPUs -> Tasks \cup {None}]
    /\ blocked \subseteq Tasks
    /\ done \subseteq Tasks
    /\ init \subseteq Tasks
    /\ on_cpu \subseteq Tasks
    /\ irq_enabled \subseteq CPUs

\* A task is never queued, running, blocked, done or init twice.
UniquePlacement == \A t \in Tasks: Places(t) <= 1
NoLost == \A t \in Tasks: Places(t) = 1
NoDuplicateInQueue == \A t \in Tasks: QCount(t) <= 1

\* No task executes on two CPUs at once, even if it is also in the queue
\* during a handoff.
NoDoubleRun == \A t \in Tasks: RunCount(t) <= 1

\* `on_cpu` is exactly the set of current tasks.  The scheduler clears it only
\* after the context switch has saved the outgoing task's state.
OnCpuMatchesRun == \A t \in Tasks: (t \in on_cpu) <=> Running(t)

\* A task pinned to HomeCpu must never be selected by another CPU.
PinnedStaysHome ==
    \A c \in CPUs:
        run[c] # None /\ run[c] \in Pinned => c = HomeCpu

\* Under fairness, a task that stays ready eventually reaches a CPU.
ReadyRuns ==
    \A t \in Tasks: (QCount(t) > 0) ~> (\E c \in CPUs: run[c] = t)

\* With blocking disabled and fairness, every task eventually finishes.
AllDone == <>(done = Tasks)
=============================================================================
