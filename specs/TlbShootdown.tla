--------------------------- MODULE TlbShootdown ----------------------------
\* Abstract TLB shootdown protocol for a shared page table.
\*
\* One initiator unmaps a page and asks every online CPU (including
\* itself) to flush it; a page may only be freed after all CPUs acked.
\*
\*   Rust                               TLA+
\*   ----                               ----
\*   PageTable::unmap + shootdown_page  Unmap
\*   handle_shootdown_ipi               Flush
\*   frames::free_frame after ack       Free
\*   local sfence.vma                   part of Unmap (initiator TLB)
\*
\* Invariant FreedNotCached is the safety property: once a page is
\* freed, no CPU may still have a translation for it.  PendingDrains is
\* the liveness property under fairness on Flush.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS CPUs, Pages, MaxOps

ASSUME CPUs # {} /\ Pages # {} /\ MaxOps \in Nat

VARIABLES mapped, tlb, pending, req_page, freed, ops

vars == <<mapped, tlb, pending, req_page, freed, ops>>

Init ==
    /\ mapped = {}
    /\ tlb = [c \in CPUs |-> {}]
    /\ pending = {}
    /\ req_page = 0
    /\ freed = {}
    /\ ops = 0

Map(v) ==
    /\ ops < MaxOps
    /\ pending = {}
    /\ v \in Pages
    /\ v \notin mapped
    /\ v \notin freed
    /\ mapped' = mapped \cup {v}
    /\ ops' = ops + 1
    /\ UNCHANGED <<tlb, pending, req_page, freed>>

Access(c, v) ==
    /\ ops < MaxOps
    /\ pending = {}
    /\ v \in mapped
    /\ tlb' = [tlb EXCEPT ![c] = @ \cup {v}]
    /\ ops' = ops + 1
    /\ UNCHANGED <<mapped, pending, req_page, freed>>

\* Initiator removes the PTE, flushes its own TLB, and targets every CPU.
Unmap(c, v) ==
    /\ ops < MaxOps
    /\ pending = {}
    /\ v \in mapped
    /\ mapped' = mapped \ {v}
    /\ tlb' = [tlb EXCEPT ![c] = @ \ {v}]
    /\ pending' = CPUs
    /\ req_page' = v
    /\ ops' = ops + 1
    /\ UNCHANGED <<freed>>

\* A target (or the initiator itself) flushes and acks.
Flush(c) ==
    /\ c \in pending
    /\ req_page /= 0
    /\ tlb' = [tlb EXCEPT ![c] = @ \ {req_page}]
    /\ pending' = pending \ {c}
    /\ UNCHANGED <<mapped, req_page, freed, ops>>

\* The page may only be freed after every CPU acked.
Free(v) ==
    /\ ops < MaxOps
    /\ pending = {}
    /\ v \in Pages
    /\ v \notin mapped
    /\ v \notin freed
    /\ freed' = freed \cup {v}
    /\ ops' = ops + 1
    /\ UNCHANGED <<mapped, tlb, pending, req_page>>

Next ==
    \/ \E v \in Pages : Map(v)
    \/ \E c \in CPUs, v \in Pages : Access(c, v)
    \/ \E c \in CPUs, v \in Pages : Unmap(c, v)
    \/ \E c \in CPUs : Flush(c)
    \/ \E v \in Pages : Free(v)

Spec == Init /\ [][Next]_vars

Fairness == \A c \in CPUs : WF_vars(Flush(c))

TypeOK ==
    /\ mapped \subseteq Pages
    /\ freed \subseteq Pages
    /\ tlb \in [CPUs -> SUBSET Pages]
    /\ pending \subseteq CPUs
    /\ req_page \in Pages \cup {0}
    /\ ops \in 0 .. MaxOps

MappedNotFreed ==
    mapped \cap freed = {}

FreedNotCached ==
    \A v \in freed, c \in CPUs : v \notin tlb[c]

PendingTargets ==
    pending = {} \/ req_page \in Pages

PendingDrains ==
    (pending /= {}) ~> (pending = {})

LiveSpec == Spec /\ Fairness

=============================================================================
