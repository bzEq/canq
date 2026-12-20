--------------------------- MODULE SyscallIrq ---------------------------
\* Single-hart syscall interrupt policy and timer-wake liveness.
\*
\* The RISC-V trap entry saves the trap frame and clears SIE.  The old
\* kernel left individual syscall paths responsible for enabling IRQs.
\* A wait loop that missed that step could starve timer interrupts forever
\* when all other tasks were blocked on timers (the VF2 ping-pong hang).
\*
\* The unified policy enables IRQs in one syscall-dispatch wrapper and masks
\* them again before trap exit.  `UnifiedPolicy` selects that policy:
\*   TRUE  -> SyscallDispatch leaves the syscall body with IRQs enabled;
\*   FALSE -> the legacy per-call policy leaves them disabled.
\*
\* The model focuses on the interrupt mask / scheduler interaction:
\*   TrapEnter        trap entry clears SIE
\*   SyscallDispatch  central wrapper installs the syscall IRQ policy
\*   WaitPoll         polling syscall loop yields with its saved IRQ state
\*   BlockTimer       kernel/task sleeps on a timer and switches to the queue
\*   Tick/Expire      timer interrupt advances time and wakes sleepers
\*   KernelYield      kernel task yields so another ready task can run
\*
\* There is one FIFO run queue, matching the equal-priority VF2 workload.
\* Fairness requires timer ticks, expiry, and scheduler yields to progress.
\*
\* Rust mapping:
\*   trap.S / trap.rs       TrapEnter + trap exit mask restore
\*   user::handle_ecall     SyscallDispatch (central enable/disable wrapper)
\*   sys_wait / wait_child  WaitPoll
\*   timer::sleep_ticks     BlockTimer + Tick/Expire
\*   sched::yield_now       FIFO requeue in WaitPoll/KernelYield

EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Tasks,
    Shell,
    Supervisor,
    Worker,
    TimedTasks,
    MaxTime,
    UnifiedPolicy

ASSUME Tasks /= {}
ASSUME Shell \in Tasks /\ Supervisor \in Tasks /\ Worker \in Tasks
ASSUME TimedTasks = {Supervisor, Worker}

VARIABLES now, current, q, mode, irq, deadline

vars == <<now, current, q, mode, irq, deadline>>

Init ==
    /\ now = 0
    /\ current = Shell
    /\ q = <<Supervisor, Worker>>
    /\ mode = [t \in Tasks |->
         IF t = Supervisor THEN "kernel" ELSE "user"]
    /\ irq = [t \in Tasks |-> TRUE]
    /\ deadline = [t \in Tasks |-> 0]

\* Trap entry saves the frame and clears SIE.
TrapEnter(t) ==
    /\ current = t
    /\ mode[t] = "user"
    /\ irq[t]
    /\ mode' = [mode EXCEPT ![t] = "trap"]
    /\ irq' = [irq EXCEPT ![t] = FALSE]
    /\ UNCHANGED <<now, current, q, deadline>>

\* The syscall wrapper chooses the interrupt policy once for every syscall.
\* Under UnifiedPolicy the wrapper enables IRQs after trap entry; under the
\* legacy policy the syscall body keeps the trap-entry mask (FALSE).
SyscallDispatch(t) ==
    /\ current = t
    /\ mode[t] = "trap"
    /\ mode' = [mode EXCEPT ![t] = "syscall"]
    /\ irq' = [irq EXCEPT ![t] = UnifiedPolicy]
    /\ UNCHANGED <<now, current, q, deadline>>

\* Polling wait loop: requeue the current task at the FIFO tail and run the
\* head task.  Under UnifiedPolicy the syscall body must still be
\* interruptible; the legacy configuration omits that requirement.
WaitPoll(t) ==
    /\ current = t
    /\ mode[t] = "syscall"
    /\ (UnifiedPolicy => irq[t])
    /\ LET q2 == Append(q, t) IN
        /\ current' = Head(q2)
        /\ q' = Tail(q2)
        /\ UNCHANGED <<now, mode, irq, deadline>>

\* Kernel yielding is ordinary preemption/cooperative scheduling; a kernel
\* task starts with IRQs enabled in the scheduler's first-switch path.
KernelYield(t) ==
    /\ current = t
    /\ mode[t] = "kernel"
    /\ LET q2 == Append(q, t) IN
        /\ current' = Head(q2)
        /\ q' = Tail(q2)
        /\ UNCHANGED <<now, mode, irq, deadline>>

\* Sleep on a timer and immediately schedule the FIFO head.  The saved IRQ
\* state is preserved across the sleep (sleep_ticks does irq_save/restore).
BlockTimer(t, d) ==
    /\ current = t
    /\ t \in TimedTasks
    /\ mode[t] /= "user"
    /\ deadline[t] = 0
    /\ (UnifiedPolicy => irq[t])
    /\ d \in 1..MaxTime
    /\ now + d <= MaxTime
    /\ Len(q) > 0
    /\ deadline' = [deadline EXCEPT ![t] = now + d]
    /\ current' = Head(q)
    /\ q' = Tail(q)
    /\ UNCHANGED <<now, mode, irq>>

\* Supervisor timer interrupt: it advances the clock only if the running
\* context has SIE set.
Tick ==
    /\ now < MaxTime
    /\ irq[current]
    /\ now' = now + 1
    /\ UNCHANGED <<current, q, mode, irq, deadline>>

\* Expire one timer node and make its task runnable at the FIFO tail.
Expire(t) ==
    /\ t \in TimedTasks
    /\ deadline[t] > 0
    /\ deadline[t] <= now
    /\ deadline' = [deadline EXCEPT ![t] = 0]
    /\ q' = Append(q, t)
    /\ UNCHANGED <<now, current, mode, irq>>

Next ==
    \/ \E t \in Tasks : TrapEnter(t) \/ SyscallDispatch(t)
       \/ WaitPoll(t) \/ KernelYield(t)
    \/ \E t \in TimedTasks : \E d \in 1..MaxTime : BlockTimer(t, d)
    \/ \E t \in TimedTasks : Expire(t)
    \/ Tick

Fairness ==
    /\ WF_vars(Tick)
    /\ \A t \in TimedTasks : WF_vars(Expire(t))
    /\ \A t \in Tasks : WF_vars(TrapEnter(t))
    /\ \A t \in Tasks : WF_vars(SyscallDispatch(t))
    /\ \A t \in Tasks : WF_vars(WaitPoll(t))
    /\ \A t \in Tasks : WF_vars(KernelYield(t))
    /\ \A t \in TimedTasks :
        \A d \in 1..MaxTime : WF_vars(BlockTimer(t, d))

Spec == Init /\ [][Next]_vars
LiveSpec == Spec /\ Fairness

TypeOK ==
    /\ now \in 0..MaxTime
    /\ current \in Tasks
    /\ q \in Seq(Tasks)
    /\ mode \in [Tasks -> {"user", "trap", "syscall", "kernel"}]
    /\ irq \in [Tasks -> BOOLEAN]
    /\ deadline \in [Tasks -> 0..MaxTime]

\* A task is in exactly one place: current, ready queue, or timer-blocked.
NoLostTask ==
    \A t \in Tasks :
        (IF t = current THEN 1 ELSE 0)
        + Cardinality({i \in 1..Len(q) : q[i] = t})
        + (IF deadline[t] > 0 THEN 1 ELSE 0) = 1

\* No duplicate ready-queue entries.
NoDuplicateReady ==
    \A t \in Tasks :
        Cardinality({i \in 1..Len(q) : q[i] = t}) <= 1

\* Any task executing a syscall body with the unified policy has IRQs enabled.
\* The legacy configuration violates this immediately after syscall entry.
SyscallBodyIrqEnabled ==
    \A t \in Tasks :
        (current = t /\ mode[t] = "syscall") => irq[t]

\* The essential liveness property: a timer-blocked task eventually runs.
TimerWake ==
    \A t \in TimedTasks :
        (deadline[t] > 0) ~> (current = t)
=============================================================================
