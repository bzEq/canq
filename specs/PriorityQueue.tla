--------------------------- MODULE PriorityQueue ---------------------------
\* Stage 1.5 x86_64 scheduler: one global FIFO queue per priority.
\*
\* A task's priority is its numeric id (higher id = higher priority).  Each
\* priority has its own FIFO sequence, and `Schedule` takes the first eligible
\* task from the highest non-empty eligible bucket.  This is the structure the
\* kernel will implement with bucket heads/tails and a non-empty bitmap.
\*
\* The model keeps the same handoff rules as GlobalQueue:
\*
\*   q[p]       -> READY[p], a FIFO sequence of task indices
\*   run[c]     -> CURRENT[c]
\*   on_cpu     -> Task.on_cpu / PREV_TASK; cleared by finish_switch
\*   Pinned     -> Task.affinity = Some(HomeCpu)
\*   Schedule   -> queue_pop_for(cpu), highest eligible priority first
\*   Yield      -> yield_now appends to the task's bucket
\*   Block      -> block_current
\*   Wake       -> wake_task appends to the task's bucket
\*   Preempt    -> timer/IPI requeue
\*   Switch     -> context switch completes; finish_switch clears on_cpu
\*
\* A task that is still on_cpu may sit in a bucket during handoff.  Schedule
\* must skip it until Switch clears on_cpu.  The intentionally broken config
\* sets RespectOnCpu = FALSE and lets TLC find NoDoubleRun.

EXTENDS Naturals, Sequences, FiniteSets, TLC

CONSTANTS CPUs, Tasks, Prios, Pinned, HomeCpu, CanBlock, RespectOnCpu

ASSUME CPUs # {}
ASSUME Tasks # {}
ASSUME Prios # {}
ASSUME Tasks \subseteq Prios
ASSUME HomeCpu \in CPUs
ASSUME Pinned \subseteq Tasks

None == 0

PrioOf(t) == t

VARIABLES q, run, blocked, done, init, on_cpu, irq_enabled

vars == <<q, run, blocked, done, init, on_cpu, irq_enabled>>

\* A queued task is eligible for c only if its hard affinity allows c and it
\* is not still executing somewhere else.
Eligible(t, c) ==
    (t \notin Pinned \/ c = HomeCpu)
    /\ (RespectOnCpu => t \notin on_cpu)

Running(t) == \E c \in CPUs: run[c] = t
InSeq(s, t) == \E i \in 1..Len(s): s[i] = t
QCount(t) == \E p \in Prios: InSeq(q[p], t)
QAt(t) == {p \in Prios: InSeq(q[p], t)}

EligibleAt(p, c) == \E i \in 1..Len(q[p]): Eligible(q[p][i], c)

\* Highest numeric priority with at least one eligible task for c.
Highest(c) ==
    CHOOSE p \in Prios:
        EligibleAt(p, c)
        /\ \A r \in Prios: EligibleAt(r, c) => r <= p

\* First eligible task in that bucket, i.e. FIFO among equal priorities.
FirstIndex(c) ==
    CHOOSE i \in 1..Len(q[Highest(c)]):
        Eligible(q[Highest(c)][i], c)
        /\ \A j \in 1..i-1: ~Eligible(q[Highest(c)][j], c)

RECURSIVE RemoveAt(_, _)
RemoveAt(s, i) ==
    IF i = 1 THEN Tail(s)
    ELSE <<Head(s)>> \o RemoveAt(Tail(s), i - 1)

Places(t) ==
    (IF t \in init THEN 1 ELSE 0)
    + (IF t \in done THEN 1 ELSE 0)
    + (IF t \notin init /\ t \notin done THEN
           (IF Running(t) THEN 1
            ELSE IF t \in blocked \/ QCount(t) THEN 1
            ELSE 0)
       ELSE 0)

Init ==
    /\ q = [p \in Prios |-> <<>>]
    /\ run = [c \in CPUs |-> None]
    /\ blocked = {}
    /\ done = {}
    /\ init = Tasks
    /\ on_cpu = {}
    /\ irq_enabled = CPUs

Spawn(t) ==
    /\ t \in init
    /\ init' = init \ {t}
    /\ q' = [q EXCEPT ![PrioOf(t)] = Append(q[PrioOf(t)], t)]
    /\ UNCHANGED <<run, blocked, done, on_cpu, irq_enabled>>

Schedule(c) ==
    /\ run[c] = None
    /\ \E p \in Prios: EligibleAt(p, c)
    /\ LET p == Highest(c)
           i == FirstIndex(c)
           t == q[p][i]
       IN /\ run' = [run EXCEPT ![c] = t]
          /\ q' = [q EXCEPT ![p] = RemoveAt(q[p], i)]
          /\ on_cpu' = on_cpu \cup {t}
          /\ UNCHANGED <<blocked, done, init, irq_enabled>>

\* Requeue the current task at its priority, but leave it on_cpu until the
\* context switch completes.
Yield(c) ==
    /\ run[c] # None
    /\ QCount(run[c]) = FALSE
    /\ run[c] \notin blocked
    /\ run[c] \notin done
    /\ LET t == run[c] IN
       /\ q' = [q EXCEPT ![PrioOf(t)] = Append(q[PrioOf(t)], t)]
       /\ irq_enabled' = irq_enabled \ {c}
       /\ UNCHANGED <<run, blocked, done, init, on_cpu>>

Block(c) ==
    /\ CanBlock
    /\ run[c] # None
    /\ QCount(run[c]) = FALSE
    /\ run[c] \notin blocked
    /\ run[c] \notin done
    /\ blocked' = blocked \cup {run[c]}
    /\ irq_enabled' = irq_enabled \ {c}
    /\ UNCHANGED <<q, run, done, init, on_cpu>>

\* A waker may enqueue a task while its old CPU has not switched away yet.
Wake(t) ==
    /\ t \in blocked
    /\ blocked' = blocked \ {t}
    /\ q' = [q EXCEPT ![PrioOf(t)] = Append(q[PrioOf(t)], t)]
    /\ UNCHANGED <<run, done, init, on_cpu, irq_enabled>>

Finish(c) ==
    /\ run[c] # None
    /\ QCount(run[c]) = FALSE
    /\ run[c] \notin blocked
    /\ run[c] \notin done
    /\ done' = done \cup {run[c]}
    /\ irq_enabled' = irq_enabled \ {c}
    /\ UNCHANGED <<q, blocked, init, run, on_cpu>>

\* Complete the handoff.  The outgoing task is now off-CPU, so another CPU
\* may select it from its bucket.
Switch(c) ==
    /\ run[c] # None
    /\ LET t == run[c] IN
        /\ (QCount(t) \/ t \in blocked \/ t \in done)
        /\ run' = [run EXCEPT ![c] = None]
        /\ on_cpu' = on_cpu \ {t}
        /\ irq_enabled' = irq_enabled \cup {c}
        /\ UNCHANGED <<q, blocked, done, init>>

\* Timer/IPI interrupt: requeue the running task at its priority.
Preempt(c) ==
    /\ c \in irq_enabled
    /\ run[c] # None
    /\ QCount(run[c]) = FALSE
    /\ run[c] \notin blocked
    /\ run[c] \notin done
    /\ LET t == run[c] IN
       /\ q' = [q EXCEPT ![PrioOf(t)] = Append(q[PrioOf(t)], t)]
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
    /\ q \in [Prios -> Seq(Tasks)]
    /\ run \in [CPUs -> Tasks \cup {None}]
    /\ blocked \subseteq Tasks
    /\ done \subseteq Tasks
    /\ init \subseteq Tasks
    /\ on_cpu \subseteq Tasks
    /\ irq_enabled \subseteq CPUs

UniquePlacement == \A t \in Tasks: Places(t) <= 1
NoLost == \A t \in Tasks: Places(t) = 1
NoDuplicateInQueue ==
    /\ \A p \in Prios: \A t \in Tasks:
        Cardinality({i \in 1..Len(q[p]): q[p][i] = t}) <= 1
    /\ \A t \in Tasks: Cardinality(QAt(t)) <= 1
NoDoubleRun == \A t \in Tasks: Cardinality({c \in CPUs: run[c] = t}) <= 1

\* A blocked task with an on_cpu handoff pending may also be queued briefly.
OnCpuMatchesRun == \A t \in Tasks: (t \in on_cpu) <=> Running(t)

PinnedStaysHome ==
    \A c \in CPUs:
        run[c] # None /\ run[c] \in Pinned => c = HomeCpu

\* With fairness, a task left in a bucket eventually reaches a CPU.
ReadyRuns ==
    \A t \in Tasks: QCount(t) ~> (\E c \in CPUs: run[c] = t)

AllDone == <>(done = Tasks)

=============================================================================
