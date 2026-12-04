--------------------- MODULE AddressSpaceCopy ----------------------
\* Deep-copy of a user address space for fork.
\*
\* The model starts with one source mapping per VA and copies each mapping
\* into a fresh physical frame, preserving the source contents.  It checks
\* that the source mapping/content are untouched, the destination has no
\* aliases, and every copied page carries the source value.
\*
\*   Rust                                  TLA+
\*   ----                                  ----
\*   AddressSpace::fork_copy               CopyPage
\*   frames::alloc_frame + copy            fresh frame selection
\*   dst_pt.copy_leaf                      dst[v] = f
\*   content copy                          content[f] = content[src[v]]
\*   fork completion                       copied = VAs

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS VAs, Frames, Values, MaxOps

ASSUME VAs /= {} /\ Frames /= {} /\ Values /= {}
       /\ MaxOps \in Nat /\ MaxOps >= Cardinality(VAs)
       /\ VAs \subseteq Frames

VARIABLES src, dst, content, fresh, copied, ops

vars == <<src, dst, content, fresh, copied, ops>>

Init ==
    /\ src = [v \in VAs |-> v]
    /\ dst = [v \in VAs |-> 0]
    /\ content = [f \in Frames |-> f]
    /\ fresh = {}
    /\ copied = {}
    /\ ops = 0

\* Copy one source page into a fresh frame.  `{src[u] : u \in VAs} \cup fresh` is the
\* set of frames already owned by either address space.
CopyPage(v) ==
    /\ ops < MaxOps
    /\ v \in VAs
    /\ dst[v] = 0
    /\ \E f \in Frames \ ({src[u] : u \in VAs} \cup fresh) :
         /\ dst' = [dst EXCEPT ![v] = f]
         /\ content' = [content EXCEPT ![f] = content[src[v]]]
         /\ fresh' = fresh \cup {f}
         /\ copied' = copied \cup {v}
         /\ ops' = ops + 1
         /\ UNCHANGED src

Next == \E v \in VAs : CopyPage(v)

Spec == Init /\ [][Next]_vars

Fairness == WF_vars(\E v \in VAs : CopyPage(v))
LiveSpec == Spec /\ Fairness

TypeOK ==
    /\ src \in [VAs -> Frames]
    /\ dst \in [VAs -> Frames \cup {0}]
    /\ content \in [Frames -> Values]
    /\ fresh \subseteq Frames
    /\ copied \subseteq VAs
    /\ ops \in 0..MaxOps

\* The source address space is never modified by the copy.
SourceStable ==
    src = [v \in VAs |-> v]

SourceContentStable ==
    \A f \in {src[u] : u \in VAs} : content[f] = f

\* Destination frames are disjoint from all source frames.
NoAliasing ==
    {src[u] : u \in VAs} \cap fresh = {}

\* Two copied VAs cannot share a destination frame.
UniqueDstFrames ==
    \A v1, v2 \in VAs :
        v1 /= v2 /\ dst[v1] /= 0 /\ dst[v2] /= 0 => dst[v1] /= dst[v2]

\* Every completed copy has the source content, in a fresh frame.
CopiedSound ==
    \A v \in copied :
        dst[v] /= 0 /\ dst[v] \in fresh
        /\ content[dst[v]] = content[src[v]]

EventuallyCopied ==
    (copied /= VAs) ~> (copied = VAs)

=============================================================================
