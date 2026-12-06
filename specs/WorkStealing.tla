--------------------------- MODULE WorkStealing ----------------------------
\* Idle CPUs steal runnable tasks from the busiest peer.
\*
\* Each task is either queued on exactly one CPU, running on exactly one CPU,
\* or done.  Only tasks in `Stealable` may move; pinned tasks stay at home.
\* A thief may steal only while its own runqueue is empty.
\*
\* The implementation removes the task from the victim runqueue and makes it
\* current with IRQs disabled, so the off-runqueue handoff is not observable
\* by another CPU.  Steal is therefore modelled as an atomic take-and-run.
\* A queued task must also be off-CPU; the implementation enforces this with
\* Task.on_cpu and never selects a task that is still executing.

EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS CPUs, Tasks, Stealable

NoTask == 0
Home == [t \in Tasks |-> 0]

VARIABLES rq, run, done

vars == <<rq, run, done>>

InQueue(t, c) == \E i \in 1..Len(rq[c]): rq[c][i] = t
Places(t) ==
    (IF t \in done THEN 1 ELSE 0)
    + (IF \E c \in CPUs: run[c] = t THEN 1 ELSE 0)
    + (IF \E c \in CPUs: InQueue(t, c) THEN 1 ELSE 0)

RECURSIVE RemoveOne(_, _)
RemoveOne(s, t) ==
    IF s = <<>> THEN <<>>
    ELSE IF Head(s) = t THEN Tail(s)
    ELSE <<Head(s)>> \o RemoveOne(Tail(s), t)

Init ==
    /\ rq = [c \in CPUs |-> IF c = 0 THEN <<1, 2, 3>> ELSE <<>>]
    /\ run = [c \in CPUs |-> NoTask]
    /\ done = {}

Schedule(c) ==
    /\ run[c] = NoTask
    /\ Len(rq[c]) > 0
    /\ run' = [run EXCEPT ![c] = Head(rq[c])]
    /\ rq' = [rq EXCEPT ![c] = Tail(rq[c])]
    /\ UNCHANGED done

Yield(c) ==
    /\ run[c] # NoTask
    /\ rq' = [rq EXCEPT ![c] = Append(rq[c], run[c])]
    /\ run' = [run EXCEPT ![c] = NoTask]
    /\ UNCHANGED done

Finish(c) ==
    /\ run[c] # NoTask
    /\ done' = done \cup {run[c]}
    /\ run' = [run EXCEPT ![c] = NoTask]
    /\ UNCHANGED rq

Steal(c, d) ==
    /\ c # d
    /\ run[c] = NoTask
    /\ rq[c] = <<>>
    /\ \E t \in Stealable:
         /\ InQueue(t, d)
         /\ run' = [run EXCEPT ![c] = t]
         /\ rq' = [rq EXCEPT ![d] = RemoveOne(rq[d], t)]
         /\ UNCHANGED done

Next ==
    \E c \in CPUs:
        Schedule(c) \/ Yield(c) \/ Finish(c) \/ \E d \in CPUs: Steal(c, d)

ScheduleFair == \A c \in CPUs: WF_vars(Schedule(c))
FinishFair == \A c \in CPUs: SF_vars(Finish(c))
StealFair == \A c \in CPUs: WF_vars(\E d \in CPUs: Steal(c, d))

Spec == Init /\ [][Next]_vars /\ ScheduleFair /\ FinishFair /\ StealFair

TypeOK ==
    /\ \A c \in CPUs: rq[c] \in Seq(Tasks)
    /\ \A c \in CPUs: run[c] \in Tasks \cup {NoTask}
    /\ done \subseteq Tasks

UniquePlacement == \A t \in Tasks: Places(t) <= 1
NoLost == \A t \in Tasks: Places(t) = 1
PinnedStaysHome ==
    \A t \in Tasks \ Stealable:
        \A c \in CPUs:
            (InQueue(t, c) \/ run[c] = t) => c = Home[t]

AllDone == <>(done = Tasks)

=============================================================================
