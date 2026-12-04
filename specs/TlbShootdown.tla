--------------------------- MODULE TlbShootdown ----------------------------
\* Per-address-space TLB shootdown for Canq.
\*
\* Every page belongs to one address space (owner).  A CPU may have at most
\* one user address space active; switching out flushes that ASID (all pages
\* owned by it) and clears the active bit.  Unmap removes the PTE and takes
\* an atomic snapshot of the active-CPU mask, then asks every CPU in that
\* snapshot to flush the page.  The frame may only be freed after all acks.
\*
\*   Rust                                  TLA+
\*   ----                                  ----
\*   mm::switch_to (satp + active mask)    SwitchIn / SwitchOut
\*   AddressSpace::unmap (MM_LOCK)         Unmap
\*   paging::handle_shootdown_ipi          Flush
\*   frames::free_frame after ack          Free
\*
\* FrozenCached is the safety property: no CPU holds a translation for a
\* freed page.  CachedImpliesActive ties the TLB state to the mm_cpumask.
\* PendingDrains is the liveness property under fairness on Flush.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS CPUs, MMs, Pages, MaxOps

ASSUME CPUs /= {} /\ MMs /= {} /\ Pages /= {} /\ MaxOps \in Nat

VARIABLES owner, mapped, tlb, active, pending, req_page, req_mm, freed, ops

vars == <<owner, mapped, tlb, active, pending, req_page, req_mm, freed, ops>>

Init ==
    /\ owner \in [Pages -> MMs]
    /\ mapped = {}
    /\ tlb = [c \in CPUs |-> {}]
    /\ active = [c \in CPUs |-> {}]
    /\ pending = {}
    /\ req_page = 0
    /\ req_mm = 0
    /\ freed = {}
    /\ ops = 0

\* A CPU can map/access only pages of the address space it has loaded.
Map(c, v) ==
    /\ ops < MaxOps
    /\ pending = {}
    /\ owner[v] \in active[c]
    /\ v \notin mapped
    /\ v \notin freed
    /\ mapped' = mapped \cup {v}
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, tlb, active, pending, req_page, req_mm, freed>>

Access(c, v) ==
    /\ ops < MaxOps
    /\ pending = {}
    /\ owner[v] \in active[c]
    /\ v \in mapped
    /\ tlb' = [tlb EXCEPT ![c] = @ \cup {v}]
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, mapped, active, pending, req_page, req_mm, freed>>

\* satp is loaded and the hart joins the mm's active mask.  Inactive harts
\* have no cached translations for this mm (SwitchOut flushed them), so no
\* flush is needed here.
SwitchIn(c, m) ==
    /\ ops < MaxOps
    /\ active[c] = {}
    /\ active' = [active EXCEPT ![c] = {m}]
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, mapped, tlb, pending, req_page, req_mm, freed>>

\* Switching away flushes the ASID and removes the hart from the mask.
SwitchOut(c, m) ==
    /\ ops < MaxOps
    /\ m \in active[c]
    /\ active' = [active EXCEPT ![c] = {}]
    /\ tlb' = [tlb EXCEPT ![c] = {v \in tlb[c] : owner[v] /= m}]
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, mapped, pending, req_page, req_mm, freed>>

\* Remove the PTE and snapshot the active-CPU mask atomically (MM_LOCK).
Unmap(c, v) ==
    /\ ops < MaxOps
    /\ pending = {}
    /\ owner[v] \in active[c]
    /\ v \in mapped
    /\ mapped' = mapped \ {v}
    /\ tlb' = [tlb EXCEPT ![c] = @ \ {v}]
    /\ pending' = {x \in CPUs : owner[v] \in active[x]}
    /\ req_page' = v
    /\ req_mm' = owner[v]
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, active, freed>>

\* A target flushes and acknowledges.  It need not still have the mm active:
\* an IPI may arrive after it switched away, and flushing by ASID is harmless.
Flush(c) ==
    /\ c \in pending
    /\ req_page /= 0
    /\ tlb' = [tlb EXCEPT ![c] = @ \ {req_page}]
    /\ pending' = pending \ {c}
    /\ UNCHANGED <<owner, mapped, active, req_page, req_mm, freed, ops>>

\* The frame may be freed only after every target acknowledged.
Free(v) ==
    /\ ops < MaxOps
    /\ pending = {}
    /\ v \in Pages
    /\ v \notin mapped
    /\ v \notin freed
    /\ freed' = freed \cup {v}
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, mapped, tlb, active, pending, req_page, req_mm>>

Next ==
    \/ \E c \in CPUs : \E v \in Pages : Map(c, v)
    \/ \E c \in CPUs : \E v \in Pages : Access(c, v)
    \/ \E c \in CPUs : \E m \in MMs : SwitchIn(c, m)
    \/ \E c \in CPUs : \E m \in MMs : SwitchOut(c, m)
    \/ \E c \in CPUs : \E v \in Pages : Unmap(c, v)
    \/ \E c \in CPUs : Flush(c)
    \/ \E v \in Pages : Free(v)

Spec == Init /\ [][Next]_vars

Fairness == \A c \in CPUs : WF_vars(Flush(c))

TypeOK ==
    /\ owner \in [Pages -> MMs]
    /\ mapped \subseteq Pages
    /\ freed \subseteq Pages
    /\ tlb \in [CPUs -> SUBSET Pages]
    /\ active \in [CPUs -> SUBSET MMs]
    /\ \A c \in CPUs : Cardinality(active[c]) <= 1
    /\ pending \subseteq CPUs
    /\ req_page \in Pages \cup {0}
    /\ req_mm \in MMs \cup {0}
    /\ ops \in 0 .. MaxOps

MappedNotFreed ==
    mapped \cap freed = {}

\* A cached translation always belongs to the mm currently loaded on that
\* CPU.  This is what makes switch-out (flush + clear) safe.
CachedImpliesActive ==
    \A c \in CPUs : \A v \in tlb[c] : owner[v] \in active[c]

\* The safety property: after a page is freed, no CPU may still cache it.
FreedNotCached ==
    \A v \in freed : \A c \in CPUs : v \notin tlb[c]

PendingTargets ==
    pending = {} \/ req_page \in Pages

PendingDrains ==
    (pending /= {}) ~> (pending = {})

LiveSpec == Spec /\ Fairness

=============================================================================
