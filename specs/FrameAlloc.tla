----------------------------- MODULE FrameAlloc ----------------------------
\* A TLA+ model of the bitmap physical frame allocator.
\*
\* The Rust allocator performs each allocation/free under an IRQ-safe
\* spinlock, so one model step corresponds to one critical section.  The
\* model checks the state invariants (partition, disjointness, reserved
\* frames, accounting) under arbitrary interleavings of such steps.
\*
\*   Rust                               TLA+
\*   ----                               ----
\*   FrameAllocator::new                Init
\*   reserve_range                      (Reserved, constant)
\*   alloc / alloc_contiguous           Alloc
\*   free / free_contiguous             Free
\*   allocated_frames + free_frames     Accounting

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS Frames, Reserved, MaxOps

ASSUME Frames # {} /\ Reserved \subseteq Frames
ASSUME MaxOps \in Nat

VARIABLES free, allocated, ops

vars == <<free, allocated, ops>>

Init ==
    /\ free = Frames \ Reserved
    /\ allocated = {}
    /\ ops = 0

Alloc ==
    /\ ops < MaxOps
    /\ free /= {}
    /\ \E f \in free :
         /\ free' = free \ {f}
         /\ allocated' = allocated \cup {f}
         /\ ops' = ops + 1

Free ==
    /\ ops < MaxOps
    /\ allocated /= {}
    /\ \E f \in allocated :
         /\ allocated' = allocated \ {f}
         /\ free' = free \cup {f}
         /\ ops' = ops + 1

Next == Alloc \/ Free

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ free \subseteq Frames
    /\ allocated \subseteq Frames
    /\ ops \in 0 .. MaxOps

Partition ==
    free \cup allocated = Frames \ Reserved

Disjoint ==
    free \cap allocated = {}

ReservedSafe ==
    allocated \cap Reserved = {}

Accounting ==
    Cardinality(free) + Cardinality(allocated) + Cardinality(Reserved)
        = Cardinality(Frames)

=============================================================================
