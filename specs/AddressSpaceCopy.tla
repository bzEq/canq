--------------------- MODULE AddressSpaceCopy ----------------------
\* Copy-on-write address-space copy for fork.
\*
\* The model starts with one source mapping per VA.  Fork maps every source
\* page into the child and marks both mappings copy-on-write; the frame is
\* shared and its reference count rises.  A store through a COW mapping
\* allocates a fresh frame, copies the content and installs the new value in
\* the writer's address space only.  A store through a private mapping must
\* have no other mapping to its frame.
\*
\* `Refs(f)` is the frame reference count the kernel maintains explicitly;
\* the model derives it from the mappings so every reachable state can be
\* checked against the accounting rule.
\*
\*   Rust                                  TLA+
\*   ----                                  ----
\*   AddressSpace::fork_copy               ForkOne
\*   frames::share_frame                   Refs rises with the child mapping
\*   first store to PTE_COW                SrcWrite / DstWrite (COW branch)
\*   private store                         SrcWrite / DstWrite (private branch)
\*   cow_fault copy + refcount drop        fresh frame, old frame released
\*
\* The model abstracts the tmpfs and framebuffer mappings, which fork shares
\* without COW because they are backing stores rather than private pages.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS VAs, Frames, Values, MaxFork

ASSUME VAs /= {} /\ Frames /= {} /\ Values /= {}
       /\ MaxFork \in Nat /\ MaxFork >= Cardinality(VAs)
       /\ VAs \subseteq Frames

Spaces == {"src", "dst"}

VARIABLES src, dst, content, cow, val, forked, ops

vars == <<src, dst, content, cow, val, forked, ops>>

Map(s, v) == IF s = "src" THEN src[v] ELSE dst[v]

Refs(f) ==
    Cardinality({v \in VAs : src[v] = f})
    + Cardinality({v \in VAs : dst[v] = f})

Used ==
    {src[v] : v \in VAs}
    \cup {dst[v] : v \in {u \in VAs : dst[u] /= 0}}

Init ==
    /\ src = [v \in VAs |-> v]
    /\ dst = [v \in VAs |-> 0]
    /\ content = [f \in Frames |-> 0]
    /\ cow = {}
    /\ val = [p \in (Spaces \X VAs) |-> 0]
    /\ forked = {}
    /\ ops = 0

\* Map one source page into the child and mark both PTEs copy-on-write.
ForkOne(v) ==
    /\ ops < MaxFork
    /\ v \in VAs
    /\ dst[v] = 0
    /\ dst' = [dst EXCEPT ![v] = src[v]]
    /\ cow' = cow \cup {<<"src", v>>, <<"dst", v>>}
    /\ val' = [val EXCEPT ![<<"dst", v>>] = val[<<"src", v>>]]
    /\ forked' = forked \cup {v}
    /\ ops' = ops + 1
    /\ UNCHANGED <<src, content>>

SrcWrite(v, new) ==
    /\ v \in VAs
    /\ src[v] /= 0
    /\ \/ /\ <<"src", v>> \in cow
          /\ \E f \in Frames \ Used :
               /\ src' = [src EXCEPT ![v] = f]
               /\ content' = [content EXCEPT ![f] = new]
               /\ cow' = cow \ {<<"src", v>>}
               /\ val' = [val EXCEPT ![<<"src", v>>] = new]
               /\ UNCHANGED <<dst, forked, ops>>
       \/ /\ <<"src", v>> \notin cow
          /\ Refs(src[v]) = 1
          /\ content' = [content EXCEPT ![src[v]] = new]
          /\ val' = [val EXCEPT ![<<"src", v>>] = new]
          /\ UNCHANGED <<src, dst, cow, forked, ops>>

DstWrite(v, new) ==
    /\ v \in VAs
    /\ dst[v] /= 0
    /\ \/ /\ <<"dst", v>> \in cow
          /\ \E f \in Frames \ Used :
               /\ dst' = [dst EXCEPT ![v] = f]
               /\ content' = [content EXCEPT ![f] = new]
               /\ cow' = cow \ {<<"dst", v>>}
               /\ val' = [val EXCEPT ![<<"dst", v>>] = new]
               /\ UNCHANGED <<src, forked, ops>>
       \/ /\ <<"dst", v>> \notin cow
          /\ Refs(dst[v]) = 1
          /\ content' = [content EXCEPT ![dst[v]] = new]
          /\ val' = [val EXCEPT ![<<"dst", v>>] = new]
          /\ UNCHANGED <<src, dst, cow, forked, ops>>

ForkStep == \E v \in VAs : ForkOne(v)

WriteStep ==
    \E v \in VAs :
        \E new \in Values :
            SrcWrite(v, new) \/ DstWrite(v, new)

Next == ForkStep \/ WriteStep

Spec == Init /\ [][Next]_vars

Fairness == WF_vars(ForkStep)

LiveSpec == Spec /\ Fairness

TypeOK ==
    /\ src \in [VAs -> Frames]
    /\ dst \in [VAs -> Frames \cup {0}]
    /\ content \in [Frames -> Values]
    /\ cow \subseteq (Spaces \X VAs)
    /\ val \in [(Spaces \X VAs) -> Values]
    /\ forked \subseteq VAs
    /\ ops \in 0..MaxFork

\* A completed fork has a child mapping; a later COW write may replace the
\* frame, so the frames need not stay equal.
ForkedMapped ==
    \A v \in forked : dst[v] /= 0

\* Every address space observes the value it last wrote (or inherited at
\* fork).  A COW write must not leak into the other address space.
Isolation ==
    \A s \in Spaces, v \in VAs :
        Map(s, v) /= 0 => content[Map(s, v)] = val[<<s, v>>]

\* Every mapped frame is owned by at least one mapping.
OwnedFrames ==
    \A f \in Used : Refs(f) >= 1

EventuallyForked ==
    (forked /= VAs) ~> (forked = VAs)

=============================================================================
