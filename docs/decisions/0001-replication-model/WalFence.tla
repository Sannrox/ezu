------------------------------ MODULE WalFence ------------------------------
(***************************************************************************)
(* The fence inside one data directory, as shipped in src/wal.rs: an owner *)
(* appends under a shared lock on wal/EPOCH (Wal::hold_fence) while a      *)
(* directory-local Wal::promote raises the epoch under the exclusive one,  *)
(* lineage before epoch. Either process may crash between any two steps,   *)
(* and the next owner opens once the last is gone (LOCK).                  *)
(***************************************************************************)
EXTENDS Integers, Sequences

CONSTANTS MaxLsn, MaxEpoch,
          Weak  \* safeguards switched off

On(safeguard) == safeguard \notin Weak
Pending == -1

VARIABLES
    file,     \* wal/EPOCH
    lineage,  \* wal/LINEAGE: sequence of [e, s]
    log,      \* the epoch of each record
    owner,    \* "down", "idle", "locked" or "checked"
    mine,     \* the epoch the owner opened at
    raiser,   \* "idle", "locked" or "recorded" (its start is in LINEAGE)
    stale     \* a record was appended behind a raise

vars == <<file, lineage, log, owner, mine, raiser, stale>>

Init ==
    /\ file = 0 /\ lineage = <<>> /\ log = <<>>
    /\ owner = "idle" /\ mine = 0 /\ raiser = "idle" /\ stale = FALSE

Shared == owner \in {"locked", "checked"} /\ On("append-lock")
Exclusive == raiser # "idle"

OwnerLocks ==
    /\ owner = "idle" /\ (~Exclusive \/ ~On("append-lock"))
    /\ owner' = "locked"
    /\ UNCHANGED <<file, lineage, log, mine, raiser, stale>>

OwnerChecks ==
    /\ owner = "locked"
    /\ owner' = IF file = mine \/ ~On("epoch-check") THEN "checked" ELSE "idle"
    /\ UNCHANGED <<file, lineage, log, mine, raiser, stale>>

OwnerAppends ==
    /\ owner = "checked" /\ Len(log) < MaxLsn
    /\ log' = Append(log, mine)
    /\ stale' = (stale \/ file > mine)
    /\ owner' = "idle"
    /\ UNCHANGED <<file, lineage, mine, raiser>>

RaiserLocks ==
    /\ raiser = "idle" /\ ~Shared /\ file < MaxEpoch
    /\ raiser' = "locked"
    /\ UNCHANGED <<file, lineage, log, owner, mine, stale>>

RaiserRecords ==
    /\ raiser = "locked"
    /\ raiser' = "recorded"
    /\ lineage' = IF On("lineage-first")
                    THEN Append(SelectSeq(lineage, LAMBDA s : s.e <= file),
                                [e |-> file + 1, s |-> Pending])
                    ELSE lineage
    /\ UNCHANGED <<file, log, owner, mine, stale>>

RaiserRaises ==
    /\ raiser = "recorded"
    /\ raiser' = "idle" /\ file' = file + 1
    /\ UNCHANGED <<lineage, log, owner, mine, stale>>

\* A crash lets go of every lock the process held.
Crash ==
    \/ /\ owner # "down" /\ owner' = "down"
       /\ UNCHANGED <<file, lineage, log, mine, raiser, stale>>
    \/ /\ raiser # "idle" /\ raiser' = "idle"
       /\ UNCHANGED <<file, lineage, log, owner, mine, stale>>

\* Wal::open, under the exclusive lock: fill in the pending start, complete a
\* raise that stopped after its start.
Open ==
    LET starts == [i \in 1..Len(lineage) |->
                     IF lineage[i].s = Pending
                       THEN [lineage[i] EXCEPT !.s = Len(log)] ELSE lineage[i]]
        started == IF lineage = <<>> THEN 0 ELSE lineage[Len(lineage)].e
        at == IF started > file THEN started ELSE file
    IN  /\ owner = "down" /\ ~Exclusive
        /\ owner' = "idle" /\ mine' = at /\ file' = at /\ lineage' = starts
        /\ UNCHANGED <<log, raiser, stale>>

Next == \/ OwnerLocks \/ OwnerChecks \/ OwnerAppends
        \/ RaiserLocks \/ RaiserRecords \/ RaiserRaises
        \/ Crash \/ Open

Spec == Init /\ [][Next]_vars

\* No record is appended by an owner the directory was promoted past.
NoStaleAppend == ~stale

\* Every record past epoch 0 follows a recorded start of its epoch.
RecordsFollowTheirStart ==
    \A i \in 1..Len(log) : log[i] > 0 =>
        \E j \in 1..Len(lineage) :
            lineage[j].e = log[i] /\ lineage[j].s # Pending /\ lineage[j].s < i
=============================================================================
