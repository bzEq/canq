------------------------ MODULE TlbShootdownWitness ------------------------
\* Reachability witnesses for the batched/concurrent shootdown model.
\*
\* Both invariants are expected to be violated: TLC finding a violation
\* proves that the corresponding feature is actually exercised by the model.
EXTENDS TlbShootdown

NoConcurrent == ~ConcurrentReached
NoBatch == ~BatchReached

=============================================================================
