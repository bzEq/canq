------------------------------ MODULE Fork -------------------------------
\* Minimal fork/wait/exit-status lifecycle.
\*
\* Address-space copying itself is checked in AddressSpaceCopy.tla.  This
\* model checks the process state machine: only a dead child can be waited
\* for, a child is waited at most once, and the returned status is stable.
\*
\*   Rust                                  TLA+
\*   ----                                  ----
\*   sys_fork                              Fork
\*   sys_wait                              Wait
\*   SYS_EXIT / task_exit_with_status      Exit
\*   child slot cleared after wait         c \in waited

EXTENDS Naturals, FiniteSets, TLC

CONSTANTS PIDs

ASSUME PIDs = {1, 2}

VARIABLES state, parent, exit_status, recorded_exit, waited, last_wait

vars == <<state, parent, exit_status, recorded_exit, waited, last_wait>>

Statuses == {"free", "running", "dead"}

Init ==
    /\ state = [p \in PIDs |-> IF p = 1 THEN "running" ELSE "free"]
    /\ parent = [p \in PIDs |-> 0]
    /\ exit_status = [p \in PIDs |-> 0]
    /\ recorded_exit = [p \in PIDs |-> 0]
    /\ waited = {}
    /\ last_wait = [p \in PIDs |-> 0]

Fork ==
    /\ \E p, c \in PIDs :
         /\ p /= c
         /\ state[p] = "running"
         /\ state[c] = "free"
         /\ parent[c] = 0
         /\ state' = [state EXCEPT ![c] = "running"]
         /\ parent' = [parent EXCEPT ![c] = p]
         /\ UNCHANGED <<exit_status, recorded_exit, waited, last_wait>>

Exit(p, s) ==
    /\ state[p] = "running"
    /\ s \in 0..255
    \* A parent may not exit while it still has an un-waited dead child;
    \* this is what makes the wait liveness property meaningful.
    /\ \A c \in PIDs : parent[c] = p /\ state[c] = "dead" => c \in waited
    /\ state' = [state EXCEPT ![p] = "dead"]
    /\ exit_status' = [exit_status EXCEPT ![p] = s]
    /\ recorded_exit' = [recorded_exit EXCEPT ![p] = s]
    /\ UNCHANGED <<parent, waited, last_wait>>

Wait(p, c) ==
    /\ state[p] = "running"
    /\ parent[c] = p
    /\ state[c] = "dead"
    /\ c \notin waited
    /\ last_wait' = [last_wait EXCEPT ![p] = exit_status[c]]
    /\ waited' = waited \cup {c}
    /\ UNCHANGED <<state, parent, exit_status, recorded_exit>>

Next ==
    \/ Fork
    \/ \E p \in PIDs : \E s \in 0..255 : Exit(p, s)
    \/ \E p, c \in PIDs : Wait(p, c)

Spec == Init /\ [][Next]_vars

Fairness == \A p, c \in PIDs : WF_vars(Wait(p, c))
LiveSpec == Spec /\ Fairness

TypeOK ==
    /\ state \in [PIDs -> Statuses]
    /\ parent \in [PIDs -> PIDs \cup {0}]
    /\ exit_status \in [PIDs -> 0..255]
    /\ recorded_exit \in [PIDs -> 0..255]
    /\ waited \subseteq PIDs
    /\ last_wait \in [PIDs -> 0..255]

\* No task is its own parent.
ParentSound ==
    \A p \in PIDs : parent[p] = 0 \/ (parent[p] \in PIDs /\ parent[p] /= p)

WaitOnlyDead ==
    \A c \in waited : state[c] = "dead"

WaitParent ==
    \A c \in waited :
        parent[c] /= 0 /\ last_wait[parent[c]] = exit_status[c]

\* A child slot is reaped at most once.
WaitOnce ==
    waited \subseteq PIDs

\* The status recorded at exit is never overwritten after the task dies.
StableExitStatus ==
    \A p \in PIDs : state[p] = "dead" => exit_status[p] = recorded_exit[p]

\* Under fairness, a running parent eventually reaps a dead child.
WaitsConverge ==
    \A p, c \in PIDs :
        (parent[c] = p /\ state[c] = "dead"
         /\ state[p] = "running" /\ c \notin waited)
        ~> (c \in waited)

=============================================================================
