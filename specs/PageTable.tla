------------------------------ MODULE PageTable ------------------------------
\* Abstract model of the Sv39 mapping structure.
\*
\*   Rust                               TLA+
\*   ----                               ----
\*   PageTable::map                     Map
\*   PageTable::unmap                   Unmap
\*   PageTable::protect                 Protect
\*   PageTable::translate               (map lookup)
\*
\* Checks: at most one mapping per VA, W^X, valid flags.  The concrete
\* PTE encoding, three-level walk, canonical checks and page-table memory
\* are covered by the Kani harnesses in verify/.

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS VAddrs, PAddrs, MaxOps

ASSUME VAddrs /= {} /\ PAddrs /= {}
ASSUME MaxOps \in Nat

Flags == SUBSET {"r", "w", "x", "u"}

Valid(f) == "r" \in f /\ ~("w" \in f /\ "x" \in f)

VARIABLES map, ops

vars == <<map, ops>>

Init ==
    /\ map = {}
    /\ ops = 0

Map ==
    /\ ops < MaxOps
    /\ \E v \in VAddrs, p \in PAddrs, f \in Flags :
         /\ Valid(f)
         /\ \A e \in map : e[1] /= v
         /\ map' = map \cup {<<v, p, f>>}
         /\ ops' = ops + 1

Unmap ==
    /\ ops < MaxOps
    /\ map /= {}
    /\ \E e \in map :
         /\ map' = map \ {e}
         /\ ops' = ops + 1

Protect ==
    /\ ops < MaxOps
    /\ map /= {}
    /\ \E e \in map, f \in Flags :
         /\ Valid(f)
         /\ map' = (map \ {e}) \cup {<<e[1], e[2], f>>}
         /\ ops' = ops + 1

Next == Map \/ Unmap \/ Protect

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ map \subseteq {<<v, p, f>> : v \in VAddrs, p \in PAddrs, f \in Flags}
    /\ ops \in 0 .. MaxOps

NoAlias ==
    \A e1, e2 \in map : e1[1] = e2[1] => e1 = e2

WxorX ==
    \A e \in map : ~("w" \in e[3] /\ "x" \in e[3])

ValidAll ==
    \A e \in map : Valid(e[3])

=============================================================================
