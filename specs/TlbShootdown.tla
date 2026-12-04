--------------------------- MODULE TlbShootdown ----------------------------
\* Batched, concurrent TLB shootdown for Canq.
\*
\* Every page belongs to one address space (owner).  A CPU may have at most
\* one user address space active; switching out flushes that ASID (all pages
\* owned by it) and clears the active bit.  An unmap removes one or more PTEs
\* and takes an atomic snapshot of the active-CPU mask, then asks every CPU
\* in that snapshot to flush the range.  A page may only be freed after every
\* request that contains it has received all acks.
\*
\* Several requests may be in flight at once (one per kernel shootdown slot),
\* and each request may cover several pages.  A target acknowledges a request
\* only after flushing the whole range.
\*
\*   Rust                                  TLA+
\*   ----                                  ----
\*   mm::switch_to (satp + active mask)    SwitchIn / SwitchOut
\*   AddressSpace::munmap (MM_LOCK)        Unmap
\*   paging::shootdown_range               Unmap (publish request)
\*   paging::handle_shootdown_ipi          Flush
\*   slot.busy = false                     Retire
\*   frames::free_frame after all acks     Free
\*
\* FreedNotCached is the safety property: no CPU holds a translation for a
\* freed page.  CachedImpliesActive ties the TLB state to the mm_cpumask.
\* PendingDrains is the liveness property under fairness on Flush.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS CPUs, MMs, Pages, MaxOps, MaxBatch, MaxReqs

ASSUME CPUs /= {} /\ MMs /= {} /\ Pages /= {}
       /\ MaxOps \in Nat /\ MaxBatch \in Nat /\ MaxReqs \in Nat

VARIABLES owner, mapped, tlb, active, reqs, pending, freed, ops

vars == <<owner, mapped, tlb, active, reqs, pending, freed, ops>>

\* A request remembers the pages it covers, the address space they belong
\* to, the initiating CPU, and a unique id.
Request == [id: Nat, mm: MMs, pages: SUBSET Pages, owner: CPUs]

Init ==
    /\ owner \in [Pages -> MMs]
    /\ mapped = {}
    /\ tlb = [c \in CPUs |-> {}]
    /\ active = [c \in CPUs |-> {}]
    /\ reqs = {}
    /\ pending = {}
    /\ freed = {}
    /\ ops = 0

\* A CPU can map/access only pages of the address space it has loaded, and a
\* page covered by an in-flight unmap request cannot be mapped or accessed.
Map(c, v) ==
    /\ ops < MaxOps
    /\ owner[v] \in active[c]
    /\ v \notin mapped
    /\ v \notin freed
    /\ \A r \in reqs : v \notin r.pages
    /\ mapped' = mapped \cup {v}
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, tlb, active, reqs, pending, freed>>

Access(c, v) ==
    /\ ops < MaxOps
    /\ owner[v] \in active[c]
    /\ v \in mapped
    /\ \A r \in reqs : v \notin r.pages
    /\ tlb' = [tlb EXCEPT ![c] = @ \cup {v}]
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, mapped, active, reqs, pending, freed>>

\* satp is loaded and the hart joins the mm's active mask.  Inactive harts
\* have no cached translations for this mm (SwitchOut flushed them), so no
\* flush is needed here.
SwitchIn(c, m) ==
    /\ ops < MaxOps
    /\ active[c] = {}
    /\ active' = [active EXCEPT ![c] = {m}]
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, mapped, tlb, reqs, pending, freed>>

\* Switching away flushes the ASID and removes the hart from the mask.
SwitchOut(c, m) ==
    /\ ops < MaxOps
    /\ m \in active[c]
    /\ active' = [active EXCEPT ![c] = {}]
    /\ tlb' = [tlb EXCEPT ![c] = {v \in tlb[c] : owner[v] /= m}]
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, mapped, reqs, pending, freed>>

\* Remove a non-empty batch of PTEs and snapshot the active-CPU mask
\* atomically (MM_LOCK).  Pages covered by another in-flight request cannot
\* be unmapped again; this models the fact that the VA range is only
\* returned to the mmap free-list after all of its shootdowns complete.
Unmap(c, V) ==
    /\ ops < MaxOps
    /\ V /= {}
    /\ Cardinality(V) <= MaxBatch
    /\ V \subseteq {v \in Pages : owner[v] \in active[c] /\ v \in mapped}
    /\ Cardinality(reqs) < MaxReqs
    /\ \A r \in reqs : r.pages \cap V = {}
    /\ LET r == [id |-> ops + 1,
                  mm |-> owner[CHOOSE v \in V : TRUE],
                  pages |-> V,
                  owner |-> c]
           targets == {x \in CPUs : \E v \in V : owner[v] \in active[x]}
       IN /\ reqs' = reqs \cup {r}
          /\ pending' = pending \cup ({r} \times targets)
          /\ mapped' = mapped \ V
          /\ tlb' = [tlb EXCEPT ![c] = @ \ V]
          /\ ops' = ops + 1
          /\ UNCHANGED <<owner, active, freed>>

\* A target flushes and acknowledges.  It need not still have the mm active:
\* an IPI may arrive after it switched away, and flushing by ASID is
\* harmless.  A target is only removed from `pending` after it has processed
\* the whole batch, matching flush_range() before the ack store.
FlushReq(c, r) ==
    /\ r \in reqs
    /\ <<r, c>> \in pending
    /\ tlb' = [tlb EXCEPT ![c] = @ \ r.pages]
    /\ pending' = pending \ {<<r, c>>}
    /\ UNCHANGED <<owner, mapped, active, reqs, freed, ops>>

Flush(c) == \E r \in reqs : FlushReq(c, r)

\* The initiator observes pending = {} and releases its slot.
Retire(r) ==
    /\ r \in reqs
    /\ \A c \in CPUs : <<r, c>> \notin pending
    /\ reqs' = reqs \ {r}
    /\ UNCHANGED <<owner, mapped, tlb, active, pending, freed, ops>>

\* The frame may be freed only when no in-flight request still covers it.
Free(v) ==
    /\ ops < MaxOps
    /\ v \in Pages
    /\ v \notin mapped
    /\ v \notin freed
    /\ \A r \in reqs : v \notin r.pages
    /\ freed' = freed \cup {v}
    /\ ops' = ops + 1
    /\ UNCHANGED <<owner, mapped, tlb, active, reqs, pending>>

Next ==
    \/ \E c \in CPUs : \E v \in Pages : Map(c, v)
    \/ \E c \in CPUs : \E v \in Pages : Access(c, v)
    \/ \E c \in CPUs : \E m \in MMs : SwitchIn(c, m)
    \/ \E c \in CPUs : \E m \in MMs : SwitchOut(c, m)
    \/ \E c \in CPUs : \E V \in SUBSET Pages : Unmap(c, V)
    \/ \E c \in CPUs : Flush(c)
    \/ \E r \in reqs : Retire(r)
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
    /\ reqs \subseteq Request
    /\ Cardinality(reqs) <= MaxReqs
    /\ \A r \in reqs :
         /\ r.pages /= {}
         /\ Cardinality(r.pages) <= MaxBatch
         /\ r.id \in 0 .. MaxOps
    /\ \A r1, r2 \in reqs : r1 /= r2 => r1.id /= r2.id
    /\ pending \subseteq reqs \times CPUs
    /\ ops \in 0 .. MaxOps

MappedNotFreed ==
    mapped \cap freed = {}

\* Every in-flight request covers pages that are no longer mapped and have
\* not been freed yet.
RequestSound ==
    \A r \in reqs : r.pages \subseteq Pages \ mapped /\ r.pages \cap freed = {}

\* A cached translation always belongs to the mm currently loaded on that
\* CPU.  This is what makes switch-out (flush + clear) safe.
CachedImpliesActive ==
    \A c \in CPUs : \A v \in tlb[c] : owner[v] \in active[c]

\* The safety property: after a page is freed, no CPU may still cache it.
FreedNotCached ==
    \A v \in freed : \A c \in CPUs : v \notin tlb[c]

PendingTargets ==
    \A <<r, c>> \in pending : r \in reqs

PendingDrains ==
    (pending /= {}) ~> (pending = {})

\* Reachability witnesses used by TlbShootdownWitness.tla.  They are plain
\* state predicates, so they do not change the model's state space.
ConcurrentReached == \E r1, r2 \in reqs : r1 /= r2
BatchReached == \E r \in reqs : Cardinality(r.pages) = MaxBatch

LiveSpec == Spec /\ Fairness

=============================================================================
