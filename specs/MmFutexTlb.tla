---------------------------- MODULE MmFutexTlb -----------------------------
\* Lock-order model for the TLB shootdown / MM lock / futex spinlock cycle.
\*
\* Roles:
\*   Shooter  takes MM_LOCK, mutates a page table, starts a TLB shootdown and
\*            waits for every other CPU to acknowledge.
\*   Holder   runs sys_futex.  In the buggy code it takes FUTEX_LOCK first and
\*            then calls read_user_bytes, which takes MM_LOCK.
\*   Waiter   runs sys_futex and spins on FUTEX_LOCK with interrupts disabled.
\*
\* The bad interleaving:
\*   1. Shooter holds MM_LOCK and waits for a TLB acknowledgement.
\*   2. Holder holds FUTEX_LOCK and waits for MM_LOCK.
\*   3. Waiter waits for FUTEX_LOCK with IF=0, so it cannot take the IPI.
\*   Shooter waits for Waiter, Waiter waits for Holder, Holder waits for
\*   Shooter: a cycle.
\*
\* The fix modelled here is the pre/post-read protocol: sys_futex reads the
\* user word before taking FUTEX_LOCK and re-reads it after releasing the
\* lock.  The futex critical section never acquires MM_LOCK.  A futex waiter
\* may still spin with IF=0, but the current holder only touches the futex
\* table and always releases the lock without waiting for MM_LOCK or a TLB
\* acknowledgement.  The essential invariant is NoFutexWaitMm: no CPU both
\* owns FUTEX_LOCK and waits for MM_LOCK.
\*
\*   Rust                                  TLA+
\*   ----                                  ----
\*   mm::MM_LOCK                           ShooterTakeMm / HolderTakeMm
\*   tlb::invalidate + ACK wait            Shoot / Ack / ShooterDone
\*   IrqSpinLock FUTEX_LOCK                HolderTakeFutex* / WaiterWaitFutex
\*   read_user_bytes under FUTEX_LOCK      HolderWaitMmBug (bug)
\*   read before/after FUTEX_LOCK          HolderReleaseFutex + HolderTakeMm
\*
\* The model is a three-role witness, not a full scheduler model.  The
\* scheduler/interrupt/current-task state is covered by GlobalQueueIrq.tla.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS CPUs, Shooter, Holder, Waiter, Protocol

ASSUME CPUs = {Shooter, Holder, Waiter}
ASSUME Protocol \in {"bug", "outside"}

\* Keep lock owners in the same (integer) domain as the CPU constants; TLC
\* does not compare strings with integers.
FREE == 0
IDLE == "idle"
HOLD_MM == "hold_mm"
HOLD_FUTEX == "hold_futex"
HOLD_BOTH == "hold_both"
WAIT_MM == "wait_mm"
WAIT_FUTEX == "wait_futex"
SHOOT == "shoot"
DONE == "done"
Phase == {IDLE, HOLD_MM, HOLD_FUTEX, HOLD_BOTH, WAIT_MM, WAIT_FUTEX, SHOOT, DONE}

VARIABLES mm, futex, phase, irq, pending

vars == <<mm, futex, phase, irq, pending>>

Init ==
    /\ mm = FREE
    /\ futex = FREE
    /\ phase = [c \in CPUs |-> IDLE]
    /\ irq = [c \in CPUs |-> TRUE]
    /\ pending = {}

\* Shooter: MM mutation and TLB shootdown.
ShooterTakeMm ==
    /\ phase[Shooter] = IDLE
    /\ mm = FREE
    /\ mm' = Shooter
    /\ phase' = [phase EXCEPT ![Shooter] = HOLD_MM]
    /\ irq' = [irq EXCEPT ![Shooter] = FALSE]
    /\ UNCHANGED <<futex, pending>>

Shoot ==
    /\ phase[Shooter] = HOLD_MM
    /\ pending = {}
    /\ pending' = CPUs \ {Shooter}
    /\ phase' = [phase EXCEPT ![Shooter] = SHOOT]
    /\ UNCHANGED <<mm, futex, irq>>

Ack(c) ==
    /\ c \in pending
    /\ irq[c]
    /\ pending' = pending \ {c}
    /\ UNCHANGED <<mm, futex, phase, irq>>

ShooterDone ==
    /\ phase[Shooter] = SHOOT
    /\ pending = {}
    /\ mm' = FREE
    /\ phase' = [phase EXCEPT ![Shooter] = DONE]
    /\ irq' = [irq EXCEPT ![Shooter] = TRUE]
    /\ UNCHANGED <<futex, pending>>

ShooterAbort ==
    /\ phase[Shooter] = HOLD_MM
    /\ mm = Shooter
    /\ mm' = FREE
    /\ phase' = [phase EXCEPT ![Shooter] = DONE]
    /\ irq' = [irq EXCEPT ![Shooter] = TRUE]
    /\ UNCHANGED <<futex, pending>>

\* Holder: sys_futex.
HolderTakeFutexBug ==
    /\ Protocol = "bug"
    /\ phase[Holder] = IDLE
    /\ futex = FREE
    /\ futex' = Holder
    /\ phase' = [phase EXCEPT ![Holder] = HOLD_FUTEX]
    /\ irq' = [irq EXCEPT ![Holder] = FALSE]
    /\ UNCHANGED <<mm, pending>>

HolderTakeFutexOutside ==
    /\ Protocol = "outside"
    /\ phase[Holder] = IDLE
    /\ futex = FREE
    /\ futex' = Holder
    /\ phase' = [phase EXCEPT ![Holder] = HOLD_FUTEX]
    /\ irq' = [irq EXCEPT ![Holder] = FALSE]
    /\ UNCHANGED <<mm, pending>>

\* Buggy: keep FUTEX_LOCK while read_user_bytes waits for MM_LOCK.
HolderWaitMmBug ==
    /\ Protocol = "bug"
    /\ phase[Holder] = HOLD_FUTEX
    /\ futex = Holder
    /\ phase' = [phase EXCEPT ![Holder] = WAIT_MM]
    /\ irq' = [irq EXCEPT ![Holder] = TRUE]
    /\ UNCHANGED <<mm, futex, pending>>

HolderAcquireMmBug ==
    /\ Protocol = "bug"
    /\ phase[Holder] = WAIT_MM
    /\ futex = Holder
    /\ mm = FREE
    /\ mm' = Holder
    /\ phase' = [phase EXCEPT ![Holder] = HOLD_BOTH]
    /\ irq' = [irq EXCEPT ![Holder] = FALSE]
    /\ UNCHANGED <<futex, pending>>

\* Fixed: the futex critical section only touches the table.  It drops
\* FUTEX_LOCK before the user read takes MM_LOCK.
HolderReleaseFutex ==
    /\ phase[Holder] = HOLD_FUTEX
    /\ futex = Holder
    /\ futex' = FREE
    /\ phase' = [phase EXCEPT ![Holder] = IDLE]
    /\ irq' = [irq EXCEPT ![Holder] = TRUE]
    /\ UNCHANGED <<mm, pending>>

HolderTakeMm ==
    /\ phase[Holder] = IDLE
    /\ mm = FREE
    /\ mm' = Holder
    /\ phase' = [phase EXCEPT ![Holder] = HOLD_MM]
    /\ irq' = [irq EXCEPT ![Holder] = FALSE]
    /\ UNCHANGED <<futex, pending>>

HolderWaitMm ==
    /\ phase[Holder] = IDLE
    /\ mm /= FREE
    /\ phase' = [phase EXCEPT ![Holder] = WAIT_MM]
    /\ irq' = [irq EXCEPT ![Holder] = TRUE]
    /\ UNCHANGED <<mm, futex, pending>>

HolderAcquireMmClean ==
    /\ phase[Holder] = WAIT_MM
    /\ futex = FREE
    /\ mm = FREE
    /\ mm' = Holder
    /\ phase' = [phase EXCEPT ![Holder] = HOLD_MM]
    /\ irq' = [irq EXCEPT ![Holder] = FALSE]
    /\ UNCHANGED <<futex, pending>>

HolderReleaseMm ==
    /\ phase[Holder] = HOLD_MM
    /\ mm = Holder
    /\ mm' = FREE
    /\ phase' = [phase EXCEPT ![Holder] = DONE]
    /\ irq' = [irq EXCEPT ![Holder] = TRUE]
    /\ UNCHANGED <<futex, pending>>

HolderReleaseBoth ==
    /\ phase[Holder] = HOLD_BOTH
    /\ mm = Holder
    /\ futex = Holder
    /\ mm' = FREE
    /\ futex' = FREE
    /\ phase' = [phase EXCEPT ![Holder] = DONE]
    /\ irq' = [irq EXCEPT ![Holder] = TRUE]
    /\ UNCHANGED <<pending>>

\* Waiter: a second sys_futex caller.  FUTEX_LOCK is IRQ-safe, so the spin
\* runs with IF=0 and the CPU cannot acknowledge a TLB IPI until it owns and
\* releases the lock.
WaiterTakeFutex ==
    /\ phase[Waiter] = IDLE
    /\ futex = FREE
    /\ futex' = Waiter
    /\ phase' = [phase EXCEPT ![Waiter] = HOLD_FUTEX]
    /\ irq' = [irq EXCEPT ![Waiter] = FALSE]
    /\ UNCHANGED <<mm, pending>>

WaiterWaitFutex ==
    /\ phase[Waiter] = IDLE
    /\ futex /= FREE
    /\ phase' = [phase EXCEPT ![Waiter] = WAIT_FUTEX]
    /\ irq' = [irq EXCEPT ![Waiter] = FALSE]
    /\ UNCHANGED <<mm, futex, pending>>

WaiterAcquireFutex ==
    /\ phase[Waiter] = WAIT_FUTEX
    /\ futex = FREE
    /\ futex' = Waiter
    /\ phase' = [phase EXCEPT ![Waiter] = HOLD_FUTEX]
    /\ UNCHANGED <<mm, irq, pending>>

WaiterReleaseFutex ==
    /\ phase[Waiter] = HOLD_FUTEX
    /\ futex = Waiter
    /\ futex' = FREE
    /\ phase' = [phase EXCEPT ![Waiter] = IDLE]
    /\ irq' = [irq EXCEPT ![Waiter] = TRUE]
    /\ UNCHANGED <<mm, pending>>

\* A fully quiescent state is a legal end state; the self-loop keeps TLC's
\* deadlock detector focused on stuck lock states.
Quiescent ==
    /\ \A c \in CPUs : phase[c] \in {IDLE, DONE}
    /\ mm = FREE
    /\ futex = FREE
    /\ pending = {}
    /\ UNCHANGED vars

Next ==
    \/ ShooterTakeMm \/ Shoot \/ ShooterAbort \/ ShooterDone
    \/ \E c \in CPUs : Ack(c)
    \/ HolderTakeFutexBug \/ HolderTakeFutexOutside
    \/ HolderWaitMmBug \/ HolderAcquireMmBug
    \/ HolderReleaseFutex
    \/ HolderTakeMm \/ HolderWaitMm \/ HolderAcquireMmClean
    \/ HolderReleaseMm \/ HolderReleaseBoth
    \/ WaiterTakeFutex \/ WaiterWaitFutex
    \/ WaiterAcquireFutex \/ WaiterReleaseFutex
    \/ Quiescent

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ mm \in CPUs \cup {FREE}
    /\ futex \in CPUs \cup {FREE}
    /\ phase \in [CPUs -> Phase]
    /\ irq \in [CPUs -> BOOLEAN]
    /\ pending \subseteq CPUs

\* The structural bug: a CPU owns FUTEX_LOCK and is waiting for MM_LOCK.
NoFutexWaitMm ==
    \A c \in CPUs : (futex = c) => phase[c] # WAIT_MM

\* The concrete circular wait, with the shooter needing the blocked waiter.
TlbDeadlock ==
    /\ phase[Shooter] = SHOOT
    /\ mm = Shooter
    /\ futex = Holder
    /\ phase[Holder] = WAIT_MM
    /\ Waiter \in pending
    /\ ~irq[Waiter]

NoTlbDeadlock == ~TlbDeadlock

=============================================================================
