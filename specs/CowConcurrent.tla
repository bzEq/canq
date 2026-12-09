---------------------------- MODULE CowConcurrent ---------------------------
\* Concurrent copy-on-write fault and frame refcount model.
\*
\* This isolates the mm race that appears when two CPUs fault the same COW
\* child mapping at the same time.  The parent and child both map `OldFrame`
\* and the frame has refcount 2.  Each CPU can independently:
\*
\*   Read(c)    snapshot the COW PTE
\*   Alloc(c)   allocate a private frame
\*   Copy(c)    copy OldFrame -> private frame
\*   Remap(c)   overwrite the shared child PTE
\*   Drop(c)    free_frame(OldFrame)
\*
\* With no serialization both CPUs can drop OldFrame, bringing the count to
\* zero while the parent still maps it.  The parent then observes a freed or
\* reused page.  A serialized fault (one owner at a time, or a per-page lock
\* around read/copy/remap/drop) makes the second fault re-read the now-private
\* PTE and do nothing.
\*
\*   Rust                                  TLA+
\*   ----                                  ----
\*   AddressSpace::fork_copy               Init (parent + child map OldFrame)
\*   AddressSpace::cow_fault               AtomicFault (serialized)
\*   cow_fault split steps                 Read/Alloc/Copy/Remap/Drop (buggy)
\*   frames::free_frame                    Drop
\*
\* The model intentionally does not cover COW faults on different virtual
\* pages or parent/child faults on different roots; it isolates the shared
\* PTE + shared frame refcount race.

EXTENDS Naturals, FiniteSets

CONSTANTS Frames, OldFrame, CPUs, Serialized

ASSUME Frames # {} /\ OldFrame \in Frames /\ CPUs # {}
ASSUME Serialized \in BOOLEAN

None == 0
IDLE == "idle"
READ == "read"
ALLOC == "alloc"
COPY == "copy"
REMAP == "remap"
Stage == {IDLE, READ, ALLOC, COPY, REMAP}

VARIABLES parent, child, cow, refs, stage, old, new, bad

vars == <<parent, child, cow, refs, stage, old, new, bad>>

Mapped(f) == parent = f \/ child = f
MappingCount(f) == (IF parent = f THEN 1 ELSE 0)
                + (IF child = f THEN 1 ELSE 0)
UsedFrames == {parent, child} \ {None}

Init ==
    /\ parent = OldFrame
    /\ child = OldFrame
    /\ cow = TRUE
    /\ refs = [f \in Frames |->
          IF f = OldFrame THEN 2 ELSE 0]
    /\ stage = [c \in CPUs |-> IDLE]
    /\ old = [c \in CPUs |-> None]
    /\ new = [c \in CPUs |-> None]
    /\ bad = FALSE

\* Correct implementation: the COW check, copy, PTE install and old-frame
\* drop are one serialized operation.  A second CPU either runs afterwards
\* and sees cow = FALSE, or cannot enter at all.
AtomicFault(c) ==
    /\ Serialized
    /\ cow
    /\ child # None
    /\ \E f \in Frames \ UsedFrames :
        /\ child' = f
        /\ cow' = FALSE
        /\ refs' = [refs EXCEPT
              ![child] = refs[child] - 1,
              ![f] = 1]
        /\ UNCHANGED <<parent, stage, old, new, bad>>

\* Buggy split implementation.  The guards are disabled in the serialized
\* configuration so TLC explores only the fixed protocol there.
ReadFault(c) ==
    /\ ~Serialized
    /\ stage[c] = IDLE
    /\ cow
    /\ child # None
    /\ old' = [old EXCEPT ![c] = child]
    /\ stage' = [stage EXCEPT ![c] = READ]
    /\ UNCHANGED <<parent, child, cow, refs, new, bad>>

AllocFault(c) ==
    /\ ~Serialized
    /\ stage[c] = READ
    /\ \E f \in Frames \ UsedFrames :
        /\ new' = [new EXCEPT ![c] = f]
        /\ refs' = [refs EXCEPT ![f] = 1]
        /\ stage' = [stage EXCEPT ![c] = ALLOC]
        /\ UNCHANGED <<parent, child, cow, old, bad>>

CopyFault(c) ==
    /\ ~Serialized
    /\ stage[c] = ALLOC
    /\ old[c] # None
    /\ bad' = bad \/ (refs[old[c]] = 0)
    /\ stage' = [stage EXCEPT ![c] = COPY]
    /\ UNCHANGED <<parent, child, cow, refs, old, new>>

RemapFault(c) ==
    /\ ~Serialized
    /\ stage[c] = COPY
    /\ new[c] # None
    /\ child' = new[c]
    /\ cow' = FALSE
    /\ stage' = [stage EXCEPT ![c] = REMAP]
    /\ UNCHANGED <<parent, refs, old, new, bad>>

DropFault(c) ==
    /\ ~Serialized
    /\ stage[c] = REMAP
    /\ old[c] # None
    /\ bad' = bad \/ (refs[old[c]] = 0)
    /\ refs' = [refs EXCEPT ![old[c]] =
          IF refs[old[c]] > 0 THEN refs[old[c]] - 1 ELSE 0]
    /\ stage' = [stage EXCEPT ![c] = IDLE]
    /\ UNCHANGED <<parent, child, cow, old, new>>

Stutter == UNCHANGED vars

Next ==
    \/ IF Serialized
       THEN \E c \in CPUs: AtomicFault(c)
       ELSE \E c \in CPUs:
              ReadFault(c) \/ AllocFault(c) \/ CopyFault(c)
              \/ RemapFault(c) \/ DropFault(c)
    \/ Stutter

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ parent \in Frames
    /\ child \in Frames
    /\ cow \in BOOLEAN
    /\ refs \in [Frames -> Nat]
    /\ stage \in [CPUs -> Stage]
    /\ old \in [CPUs -> Frames \cup {None}]
    /\ new \in [CPUs -> Frames \cup {None}]
    /\ bad \in BOOLEAN

\* Every frame that is still mapped has at least one reference.
MappedLive ==
    \A f \in Frames:
        MappingCount(f) > 0 => refs[f] >= MappingCount(f)

\* Copying from a frame whose refcount already reached zero, or dropping a
\* zero refcount, must never happen.
NoBadAccess == bad = FALSE

\* A completed fault owns exactly one private frame and the old shared frame
\* is not freed while the parent still maps it.
NoDoubleFree ==
    \A f \in Frames: refs[f] >= MappingCount(f)

=============================================================================
