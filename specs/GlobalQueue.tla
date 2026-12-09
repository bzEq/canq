--------------------------- MODULE GlobalQueue ----------------------------
\* Stage 1 x86_64 scheduler: one global FIFO ready queue.
\*
\* Each CPU has at most one current task.  A task is in exactly one of:
\* init (not spawned yet), the global ready queue, running on one CPU,
\* blocked, or done.  Pinned tasks may be taken only by their home CPU;
\* unpinned tasks may be taken by any CPU.  The queue is FIFO among tasks
\* eligible for the scheduling CPU.
\*
\* The implementation maps this model to:
\*
\*   q          -> the single `ready` array protected by SCHED_LOCK
\*   run[c]     -> CURRENT[c]
\*   Pinned     -> Task.affinity = Some(HomeCpu)
\*   Schedule   -> queue_pop_for(cpu)
\*   Yield      -> yield_now requeues the current task
\*   Wake       -> wake_task / block-wait wakeup
\*   Finish     -> exit_current
\*
\* The kernel runs every queue operation with IRQs disabled under
\* SCHED_LOCK, so each action is atomic with respect to the other CPUs;
\* the model uses interleaving for the same reason.  Running-task
\* migration is deliberately outside this model: Stage 1 only changes
\* affinity, and a running task moves after its next yield.

EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS CPUs, Tasks, Pinned, HomeCpu, CanBlock

ASSUME CPUs # {}
ASSUME Tasks # {}
ASSUME 0 \notin Tasks
ASSUME HomeCpu \in CPUs
ASSUME Pinned \subseteq Tasks

None == 0

VARIABLES q, run, blocked, done, init

vars == <<q, run, blocked, done, init>>

Eligible(t, c) == t \notin Pinned \/ c = HomeCpu

QCount(t) == Cardinality({i \in 1..Len(q): q[i] = t})
RunCount(t) == Cardinality({c \in CPUs: run[c] = t})
Places(t) == QCount(t) + RunCount(t)
             + (IF t \in blocked THEN 1 ELSE 0)
             + (IF t \in done THEN 1 ELSE 0)
             + (IF t \in init THEN 1 ELSE 0)

RECURSIVE RemoveAt(_, _)
RemoveAt(s, i) ==
    IF i = 1 THEN Tail(s)
    ELSE <<Head(s)>> \o RemoveAt(Tail(s), i - 1)

\* First task in the global queue that CPU c is allowed to run.
FirstEligible(c) ==
    CHOOSE i \in 1..Len(q):
        /\ Eligible(q[i], c)
        /\ \A j \in 1..i - 1: ~Eligible(q[j], c)

Init ==
    /\ q = <<>>
    /\ run = [c \in CPUs |-> None]
    /\ blocked = {}
    /\ done = {}
    /\ init = Tasks

Spawn(t) ==
    /\ t \in init
    /\ init' = init \ {t}
    /\ q' = Append(q, t)
    /\ UNCHANGED <<run, blocked, done>>

Schedule(c) ==
    /\ run[c] = None
    /\ \E i \in 1..Len(q): Eligible(q[i], c)
    /\ LET i == FirstEligible(c) IN
        /\ run' = [run EXCEPT ![c] = q[i]]
        /\ q' = RemoveAt(q, i)
        /\ UNCHANGED <<blocked, done, init>>

Yield(c) ==
    /\ run[c] # None
    /\ q' = Append(q, run[c])
    /\ run' = [run EXCEPT ![c] = None]
    /\ UNCHANGED <<blocked, done, init>>

Block(c) ==
    /\ CanBlock
    /\ run[c] # None
    /\ blocked' = blocked \cup {run[c]}
    /\ run' = [run EXCEPT ![c] = None]
    /\ UNCHANGED <<q, done, init>>

Wake(t) ==
    /\ t \in blocked
    /\ blocked' = blocked \ {t}
    /\ q' = Append(q, t)
    /\ UNCHANGED <<run, done, init>>

Finish(c) ==
    /\ run[c] # None
    /\ done' = done \cup {run[c]}
    /\ run' = [run EXCEPT ![c] = None]
    /\ UNCHANGED <<q, blocked, init>>

Next ==
    \/ \E t \in Tasks: Spawn(t) \/ Wake(t)
    \/ \E c \in CPUs:
        Schedule(c) \/ Yield(c) \/ Block(c) \/ Finish(c)

Fairness ==
    /\ \A t \in Tasks: WF_vars(Spawn(t))
    /\ \A c \in CPUs: WF_vars(Schedule(c))
    /\ \A c \in CPUs: WF_vars(Yield(c) \/ Block(c) \/ Finish(c))
    /\ \A c \in CPUs: SF_vars(Finish(c))

Spec == Init /\ [][Next]_vars /\ Fairness

TypeOK ==
    /\ q \in Seq(Tasks)
    /\ run \in [CPUs -> Tasks \cup {None}]
    /\ blocked \subseteq Tasks
    /\ done \subseteq Tasks
    /\ init \subseteq Tasks

\* A task is never queued, running, blocked, done or init twice.
UniquePlacement == \A t \in Tasks: Places(t) <= 1
NoLost == \A t \in Tasks: Places(t) = 1
NoDuplicateInQueue == \A t \in Tasks: QCount(t) <= 1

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
