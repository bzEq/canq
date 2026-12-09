--------------------------- MODULE GlobalQueueIrq ----------------------------
\* Intra-core interrupt / current-task handoff model.
\*
\* This is intentionally smaller than GlobalQueue.tla.  It models the part that
\* an action-boundary scheduler model cannot see:
\*
\*   - syscall entry does swapgs and clears IF;
\*   - syscalls enable interrupts after saving the current task;
\*   - a timer interrupt may preempt a task while it is in the kernel;
\*   - the task can resume on another CPU;
\*   - a stale snapshot of "the CPU I was on" is observable afterwards.
\*
\* `ReadCurrent(c)` corresponds to reading the current task/CPU before a
\* scheduler operation.  `UseCurrent(c)` uses the task's saved snapshot for a
\* per-CPU accounting operation.  The implementation must use a fresh
\* `this_cpu()`/per-CPU current value; using the snapshot is the bug.
\*
\* `BuggyUse` and `BuggyGs` are analysis knobs.  The production config leaves
\* both FALSE.  The race configs enable one at a time and require TLC to find
\* the corresponding invariant violation:
\*
\*   BuggyUse -> NoStaleUse
\*   BuggyGs  -> GsMatchesMode
\*
\* The model does not cover nested interrupts or the full syscall ABI; it
\* isolates the current-CPU snapshot and GS/mode handoff.

EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS CPUs, Tasks, BuggyUse, BuggyGs

ASSUME CPUs # {}
ASSUME Tasks # {}
ASSUME 0 \notin Tasks
ASSUME \A c \in CPUs: c = 0 \/ c \in CPUs

USER == "user"
KERNEL == "kernel"
IDLE == "idle"
None == 0

VARIABLES run, on_cpu, mode, gs, irq, q, read_cpu, bad_use

vars == <<run, on_cpu, mode, gs, irq, q, read_cpu, bad_use>>

FirstTask == CHOOSE t \in Tasks: TRUE

Running(t) == \E c \in CPUs: run[c] = t
RunCount(t) == Cardinality({c \in CPUs: run[c] = t})

Init ==
    /\ run = [c \in CPUs |-> IF c = 0 THEN FirstTask ELSE None]
    /\ on_cpu = {FirstTask}
    /\ mode = [c \in CPUs |-> IF c = 0 THEN USER ELSE IDLE]
    /\ gs = [c \in CPUs |-> IF c = 0 THEN USER ELSE KERNEL]
    /\ irq = [c \in CPUs |-> TRUE]
    /\ q = <<>>
    /\ read_cpu = [t \in Tasks |-> None]
    /\ bad_use = FALSE

\* SYSCALL: swapgs (user -> kernel GS) and FMASK clears IF.
SyscallEnter(c) ==
    /\ run[c] # None
    /\ mode[c] = USER
    /\ gs[c] = USER
    /\ irq[c]
    /\ mode' = [mode EXCEPT ![c] = KERNEL]
    /\ gs' = [gs EXCEPT ![c] = KERNEL]
    /\ irq' = [irq EXCEPT ![c] = FALSE]
    /\ UNCHANGED <<run, on_cpu, q, read_cpu, bad_use>>

\* After saving the task context the syscall path executes `sti`.
SyscallSti(c) ==
    /\ mode[c] = KERNEL
    /\ gs[c] = KERNEL
    /\ irq[c] = FALSE
    /\ irq' = [irq EXCEPT ![c] = TRUE]
    /\ UNCHANGED <<run, on_cpu, mode, gs, q, read_cpu, bad_use>>

\* Snapshot of the current task/CPU, as a non-atomic current-task lookup.
ReadCurrent(c) ==
    /\ run[c] # None
    /\ mode[c] = KERNEL
    /\ gs[c] = KERNEL
    /\ read_cpu' = [read_cpu EXCEPT ![run[c]] = c]
    /\ UNCHANGED <<run, on_cpu, mode, gs, irq, q, bad_use>>

\* Use the saved snapshot for a per-CPU operation.  The correct implementation
\* would use the current CPU (`c`); the buggy one uses `read_cpu[t]`.
UseCurrent(c) ==
    /\ run[c] # None
    /\ mode[c] = KERNEL
    /\ gs[c] = KERNEL
    /\ read_cpu[run[c]] # None
    /\ bad_use' = (bad_use \/ (BuggyUse /\ read_cpu[run[c]] # c))
    /\ UNCHANGED <<run, on_cpu, mode, gs, irq, q, read_cpu>>

\* Timer interrupt.  From user mode it must swapgs to the kernel GS base; from
\* kernel mode GS is already kernel.  The interrupted task is requeued and the
\* CPU enters the scheduler with IF=0.
Preempt(c) ==
    /\ run[c] # None
    /\ irq[c]
    /\ LET t == run[c] IN
        /\ run' = [run EXCEPT ![c] = None]
        /\ on_cpu' = on_cpu \ {t}
        /\ q' = Append(q, t)
        /\ mode' = [mode EXCEPT ![c] = IDLE]
        /\ gs' = [gs EXCEPT ![c] =
             IF BuggyGs /\ mode[c] = USER THEN gs[c] ELSE KERNEL]
        /\ irq' = [irq EXCEPT ![c] = FALSE]
        /\ UNCHANGED <<read_cpu, bad_use>>

\* Select the preempted task on another CPU.  It resumes in the kernel at the
\* syscall/interrupt return path, with IF still off.
Schedule(c) ==
    /\ run[c] = None
    /\ Len(q) > 0
    /\ LET t == Head(q) IN
        /\ run' = [run EXCEPT ![c] = t]
        /\ on_cpu' = on_cpu \cup {t}
        /\ q' = Tail(q)
        /\ mode' = [mode EXCEPT ![c] = KERNEL]
        /\ gs' = [gs EXCEPT ![c] = KERNEL]
        /\ irq' = [irq EXCEPT ![c] = FALSE]
        /\ UNCHANGED <<read_cpu, bad_use>>

\* Return to user mode.  This is the iret/sysret tail after the kernel path.
LeaveKernel(c) ==
    /\ run[c] # None
    /\ mode[c] = KERNEL
    /\ gs[c] = KERNEL
    /\ irq[c] = FALSE
    /\ mode' = [mode EXCEPT ![c] = USER]
    /\ gs' = [gs EXCEPT ![c] = USER]
    /\ irq' = [irq EXCEPT ![c] = TRUE]
    /\ UNCHANGED <<run, on_cpu, q, read_cpu, bad_use>>

\* Keep TLC from treating an idle system as a deadlock.
Stutter == UNCHANGED vars

Next ==
    \/ \E c \in CPUs:
        SyscallEnter(c) \/ SyscallSti(c) \/ ReadCurrent(c) \/ UseCurrent(c)
        \/ Preempt(c) \/ Schedule(c) \/ LeaveKernel(c)
    \/ Stutter

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ run \in [CPUs -> Tasks \cup {None}]
    /\ on_cpu \subseteq Tasks
    /\ mode \in [CPUs -> {USER, KERNEL, IDLE}]
    /\ gs \in [CPUs -> {USER, KERNEL}]
    /\ irq \in [CPUs -> BOOLEAN]
    /\ q \in Seq(Tasks)
    /\ read_cpu \in [Tasks -> CPUs \cup {None}]
    /\ bad_use \in BOOLEAN

NoDoubleRun == \A t \in Tasks: RunCount(t) <= 1
OnCpuMatchesRun == \A t \in Tasks: (t \in on_cpu) <=> Running(t)

\* User mode always has user GS; kernel and idle modes use the kernel GS base.
GsMatchesMode ==
    \A c \in CPUs:
        /\ (mode[c] = USER => gs[c] = USER)
        /\ (mode[c] = KERNEL => gs[c] = KERNEL)
        /\ (mode[c] = IDLE => gs[c] = KERNEL)

\* A per-CPU operation must not use a snapshot taken on another CPU.
NoStaleUse == bad_use = FALSE
=============================================================================
