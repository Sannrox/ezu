---------------------------- MODULE Replication ----------------------------
(***************************************************************************)
(* A leader, its sync standby, a plain follower and an operator, as        *)
(* shipped in src/durable.rs, src/wal.rs, src/follow.rs and src/api.rs.    *)
(* Bounds, assumptions and results are in ../0001-replication-model.md.    *)
(*                                                                         *)
(* No clock is stored, only ages: how long ago a stamp was taken or an     *)
(* acknowledgement let out, on the clock of the node that measures it,     *)
(* capped where the code stops caring. Runs are therefore not bounded in   *)
(* time. Every step may be put off for ever, which covers message delay,   *)
(* process pauses and nodes that are down.                                 *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    Absent,       \* nodes left out of the run
    MaxLsn,       \* longest log
    MaxAcks,      \* acknowledgements in flight
    MaxRestarts,  \* restarts of any node, in total
    MaxEpoch,     \* highest epoch a promotion may start
    RateLo,       \* slowest and fastest clock, in units a tick
    RateHi,
    Lease,        \* LEASE, in units
    Wait,         \* promotion_wait(LEASE), in units
    InitSync,     \* the standby A starts with, or None
    InitLog,      \* records A acknowledged alone before the run
    OldStandby,   \* S starts on the build before stamps
    Unforced,     \* nodes the operator promotes without force
    Forced,       \* nodes the operator forces at any time
    ForcedGone,   \* nodes forced only once every other possible server is gone
    MayDrop,      \* leaders that may restart without EZU_SYNC_STANDBY
    Rejoin,       \* leaders that may restart as followers
    MayGo,        \* nodes that may be lost for good
    Replace,      \* followers whose disk may be lost and replaced by an empty one
    Weak          \* safeguards switched off

Nodes == {"A", "S", "F"}
None == "none"
NoStamp == -1

Min(a, b) == IF a < b THEN a ELSE b
Max(a, b) == IF a > b THEN a ELSE b
On(safeguard) == safeguard \notin Weak

VARIABLES
    log,      \* node -> sequence of [e, n]: epoch and node that wrote it
    epoch,    \* node -> wal/EPOCH
    lineage,  \* node -> wal/LINEAGE, a sequence of [e, s, n]
    role,     \* node -> "leader", "follower" or "gone"
    old,      \* nodes on the build before stamps
    \* Leader process.
    sync,     \* node -> its sync standby or None
    acked,    \* node -> Acked.lsn
    lease,    \* node -> age of Acked.at; Lease is lapsed or never held
    seen,     \* node -> a stamped acknowledgement was counted (Acked.stamp > 0)
    opened,   \* node -> last LSN when it opened (SyncState.opened)
    caught,   \* node -> its standby's current stream caught up (caught_up)
    admitted, \* node -> a write passed check_lease and is not logged yet
    waiting,  \* node -> LSNs whose clients wait for the standby
    \* Follower process.
    target,   \* node -> the leader it is configured to follow
    live,     \* node -> its stream is open
    echo,     \* node -> age of the newest stamp on its stream, or NoStamp
    owes,     \* node -> it applied a batch it has not acknowledged yet
    contact,  \* node -> age of Contact.acknowledged
    stamped,  \* node -> Contact.stamped
    promoting,\* node -> Contact.promoting
    named,    \* node -> FOLLOWER says it is the sync standby (durable)
    stopped,  \* node -> it stopped fail closed
    \* Network.
    batch,    \* node -> <<>> or the batch on its way to it
    acks,     \* acknowledgements on their way, in any order
    \* Environment and history.
    restarts,
    clients   \* [lsn, r] of every write acknowledged to a client

leaderVars == <<sync, acked, lease, seen, opened, caught, admitted, waiting>>
followerVars == <<target, live, echo, owes, contact, stamped, promoting,
                  named, stopped>>
diskVars == <<log, epoch, lineage>>
vars == <<diskVars, role, old, leaderVars, followerVars, batch, acks,
          restarts, clients>>

Leads(n) == role[n] = "leader"
\* check_lease: without a sync standby a leader always serves.
Serves(n) == Leads(n) /\ (sync[n] = None \/ lease[n] < Lease)
\* Nodes whose Contact.acknowledged is ever read.
Promotable == Unforced \cup Forced \cup ForcedGone

IsPrefix(a, b) == Len(a) <= Len(b) /\ SubSeq(b, 1, Len(a)) = a

Init ==
    /\ log = [n \in Nodes |->
                IF n = "A" THEN [i \in 1..InitLog |-> [e |-> 0, n |-> "A"]]
                           ELSE <<>>]
    /\ epoch = [n \in Nodes |-> 0]
    /\ lineage = [n \in Nodes |-> <<>>]
    /\ role = [n \in Nodes |-> IF n \in Absent THEN "gone"
                             ELSE IF n = "A" THEN "leader" ELSE "follower"]
    /\ old = IF OldStandby THEN {"S"} ELSE {}
    /\ sync = [n \in Nodes |-> IF n = "A" THEN InitSync ELSE None]
    /\ acked = [n \in Nodes |-> 0]
    /\ lease = [n \in Nodes |-> Lease]
    /\ seen = [n \in Nodes |-> FALSE]
    /\ opened = [n \in Nodes |-> IF n = "A" THEN InitLog ELSE 0]
    /\ caught = [n \in Nodes |-> FALSE]
    /\ admitted = [n \in Nodes |-> FALSE]
    /\ waiting = [n \in Nodes |-> {}]
    /\ target = [n \in Nodes |-> IF n = "A" THEN None ELSE "A"]
    /\ live = [n \in Nodes |-> FALSE]
    /\ echo = [n \in Nodes |-> NoStamp]
    /\ owes = [n \in Nodes |-> FALSE]
    /\ contact = [n \in Nodes |-> IF n \in Promotable THEN 0 ELSE Wait]
    /\ stamped = [n \in Nodes |-> FALSE]
    /\ promoting = [n \in Nodes |-> FALSE]
    /\ named = [n \in Nodes |-> FALSE]
    /\ stopped = [n \in Nodes |-> FALSE]
    /\ batch = [n \in Nodes |-> <<>>]
    /\ acks = {}
    /\ restarts = 0
    /\ clients = [lsn : 1..InitLog, r : {[e |-> 0, n |-> "A"]}]

-----------------------------------------------------------------------------
(* Time. Each clock advances at any rate within the bound, anew each tick. *)

Aged(age, by, cap) == IF age = NoStamp THEN NoStamp ELSE Min(age + by, cap)

\* Nodes with something to time; the other clocks are never read.
Timing == {n \in Nodes : (Leads(n) /\ sync[n] # None) \/ contact[n] < Wait}

Tick ==
    \E fast \in SUBSET Timing :
        LET rate == [n \in Nodes |-> IF n \in fast THEN RateHi ELSE RateLo] IN
        /\ lease' = [n \in Nodes |-> Aged(lease[n], rate[n], Lease)]
        /\ contact' = [n \in Nodes |-> Aged(contact[n], rate[n], Wait)]
        /\ echo' = [n \in Nodes |->
                      IF target[n] = None THEN NoStamp
                      ELSE Aged(echo[n], rate[target[n]], Lease)]
        /\ batch' = [n \in Nodes |->
                       IF batch[n] = <<>> THEN <<>>
                       ELSE <<[batch[n][1] EXCEPT !.stamp =
                                 Aged(@, rate[target[n]], Lease)]>>]
        /\ acks' = {[a EXCEPT !.stamp = Aged(@, rate[a.to], Lease)] : a \in acks}
        /\ UNCHANGED <<diskVars, role, old, sync, acked, seen, opened, caught,
                       admitted, waiting, target, live, owes, stamped, promoting, named,
                       stopped, restarts, clients>>

-----------------------------------------------------------------------------
(* Client writes: DurableEngine::write. *)

\* check_lease, then anything may happen before the append.
Admit(n) ==
    /\ Serves(n) /\ ~admitted[n] /\ Len(log[n]) < MaxLsn
    /\ admitted' = [admitted EXCEPT ![n] = TRUE]
    /\ UNCHANGED <<diskVars, role, old, sync, acked, lease, seen, opened, caught,
                   waiting, followerVars, batch, acks, restarts, clients>>

\* write_locked: append and sync. Without a standby that acknowledges it.
Write(n) ==
    LET r == [e |-> epoch[n], n |-> n]
        lsn == Len(log[n]) + 1
    IN  /\ Leads(n) /\ admitted[n]
        /\ admitted' = [admitted EXCEPT ![n] = FALSE]
        /\ log' = [log EXCEPT ![n] = Append(@, r)]
        /\ IF sync[n] = None
             THEN /\ clients' = clients \cup {[lsn |-> lsn, r |-> r]}
                  /\ UNCHANGED waiting
             ELSE /\ waiting' = [waiting EXCEPT ![n] = @ \cup {lsn}]
                  /\ UNCHANGED clients
        /\ UNCHANGED <<epoch, lineage, role, old, sync, acked, lease, seen,
                       opened, caught, followerVars, batch, acks, restarts>>

\* await_standby returns: it looks at the acknowledged LSN, not the lease.
\* A timeout is a wait that never returns.
Release(n) ==
    \E lsn \in waiting[n] :
        /\ Leads(n)
        /\ lsn <= acked[n] \/ ~On("await-standby")
        /\ waiting' = [waiting EXCEPT ![n] = @ \ {lsn}]
        /\ clients' = clients \cup {[lsn |-> lsn, r |-> log[n][lsn]]}
        /\ UNCHANGED <<diskVars, role, old, sync, acked, lease, seen, opened,
                       caught, admitted, followerVars, batch, acks, restarts>>

-----------------------------------------------------------------------------
(* Shipping: Api::sync, Api::ship, DurableEngine::{shipping, ship}. *)

\* check_lineage, and the last record's epoch. The record's CRC is left out:
\* two different writes may have equal payloads, so it proves nothing alone.
SameHistory(l, f) ==
    LET ours == lineage[l]
        theirs == lineage[f]
        after == Len(log[f])
    IN  \/ after = 0 /\ theirs = <<>>
        \/ /\ after <= Len(log[l])
           /\ \/ ~On("lineage-check")
              \/ /\ IsPrefix(theirs, ours)
                 /\ \A i \in 1..Len(theirs) : theirs[i].s <= after
                 /\ \A i \in (Len(theirs) + 1)..Len(ours) : ours[i].s >= after
           /\ after > 0 /\ On("last-record") => log[f][after].e = log[l][after].e

\* caught_up: whether a follower proven to hold lsn on its current stream holds
\* everything l's log held at open and everything acknowledged to l since. The
\* code keeps the LSN; once true, it stays so for the stream's life.
HoldsAll(l, lsn) ==
    /\ lsn >= opened[l]
    /\ lsn >= acked[l] \/ ~On("caught-up-since-open")

\* A new sync stream supersedes the node's older ones before it is checked:
\* what still arrives on them is not counted, so it is dropped here.
Connect(f) ==
    LET l == target[f]
    IN  /\ role[f] = "follower" /\ l # None
        /\ ~live[f] /\ ~stopped[f] /\ ~promoting[f]
        /\ Leads(l)
        /\ acks' = IF On("session")
                      THEN {a \in acks : ~(a.from = f /\ a.to = l)} ELSE acks
        /\ IF SameHistory(l, f)
             THEN live' = [live EXCEPT ![f] = TRUE] /\ UNCHANGED stopped
             ELSE stopped' = [stopped EXCEPT ![f] = TRUE] /\ UNCHANGED live
        \* The resume point counts as held: it was just checked.
        /\ caught' = IF sync[l] = f
                       THEN [caught EXCEPT ![l] = SameHistory(l, f)
                                                   /\ HoldsAll(l, Len(log[f]))]
                       ELSE caught
        /\ UNCHANGED <<diskVars, role, old, sync, acked, lease, seen, opened,
                       admitted, waiting, target, echo, owes,
                       contact, stamped, promoting, named, batch, restarts,
                       clients>>

\* The stream breaks; what the follower already sent may still arrive.
Disconnect(f) ==
    /\ live[f]
    /\ live' = [live EXCEPT ![f] = FALSE]
    /\ echo' = [echo EXCEPT ![f] = NoStamp]
    /\ owes' = [owes EXCEPT ![f] = FALSE]
    /\ batch' = [batch EXCEPT ![f] = <<>>]
    /\ UNCHANGED <<diskVars, role, old, leaderVars, target, contact, stamped,
                   promoting, named, stopped, acks, restarts, clients>>

\* How far l ships to f: everything to its standby, to others only what the
\* standby acknowledged.
Through(l, f) ==
    IF sync[l] \in {None, f} \/ ~On("ship-acknowledged")
      THEN Len(log[l]) ELSE Min(acked[l], Len(log[l]))

\* One record at a time, and a heartbeat only once all of them are sent. (One
\* that crosses a new write is a heartbeat sent before it.) A standby is named
\* only once its stream caught up.
Ship(f) ==
    LET l == target[f]
        next == Len(log[f]) + 1
        send(e, rec) ==
            batch' = [batch EXCEPT ![f] =
                <<[e |-> e, rec |-> rec, lineage |-> lineage[l],
                   stamp |-> IF sync[l] = None THEN NoStamp ELSE 0,
                   names |-> /\ sync[l] = f
                             /\ caught[l] \/ ~On("caught-up")]>>]
    IN  /\ live[f] /\ batch[f] = <<>> /\ ~owes[f]
        /\ \/ next <= Through(l, f) /\ send(log[l][next].e, <<log[l][next]>>)
           \/ next > Through(l, f) /\ send(epoch[l], <<>>)
        /\ UNCHANGED <<diskVars, role, old, leaderVars, followerVars, acks,
                       restarts, clients>>

\* apply_shipped, follow_leader_epoch and follow_epoch.
Apply(f) ==
    LET b == batch[f][1]
        last == Len(log[f])
        starts == SelectSeq(b.lineage, LAMBDA s : s.e > epoch[f] /\ s.e <= b.e)
        ahead == \E i \in 1..Len(starts) : starts[i].s > last
        startOf(lin) == {lin[i] : i \in {j \in 1..Len(lin) : lin[j].e = epoch[f]}}
        otherStart == /\ On("lineage-check")
                      /\ b.e = epoch[f] /\ epoch[f] > 0 /\ b.lineage # <<>>
                      /\ startOf(b.lineage) # startOf(lineage[f])
        back == b.e < epoch[f] /\ On("epoch-back")
        refused == back \/ otherStart \/ (b.rec # <<>> /\ ahead)
        takes == b.e > epoch[f] /\ ~ahead
    IN  /\ role[f] = "follower" /\ batch[f] # <<>>
        /\ ~stopped[f] /\ ~promoting[f]
        /\ batch' = [batch EXCEPT ![f] = <<>>]
        /\ IF refused
             THEN /\ stopped' = [stopped EXCEPT ![f] = TRUE]
                  /\ live' = [live EXCEPT ![f] = FALSE]
                  /\ echo' = [echo EXCEPT ![f] = NoStamp]
                  /\ UNCHANGED <<diskVars, owes, named>>
             ELSE /\ log' = [log EXCEPT ![f] = @ \o b.rec]
                  /\ epoch' = [epoch EXCEPT ![f] = IF takes THEN b.e ELSE @]
                  /\ lineage' = [lineage EXCEPT ![f] =
                                   IF takes THEN @ \o starts ELSE @]
                  \* The build before stamps ignores them and keeps no name.
                  /\ echo' = [echo EXCEPT ![f] =
                                IF f \in old \/ b.stamp = NoStamp THEN @
                                ELSE IF @ = NoStamp THEN b.stamp
                                ELSE Min(@, b.stamp)]
                  /\ named' = [named EXCEPT ![f] =
                                 IF f \in old THEN @ ELSE b.names]
                  /\ owes' = [owes EXCEPT ![f] = TRUE]
                  /\ UNCHANGED <<stopped, live>>
        /\ UNCHANGED <<role, old, leaderVars, target, contact, stamped,
                       promoting, acks, restarts, clients>>

\* may_acknowledge notes the time, then the acknowledgement leaves; it may be
\* lost, and is when the network is full.
Acknowledge(f) ==
    LET a == [from |-> f, to |-> target[f], lsn |-> Len(log[f]),
              e |-> epoch[f], stamp |-> echo[f]]
    IN  /\ owes[f] /\ (~promoting[f] \/ ~On("stop-acknowledging"))
        /\ owes' = [owes EXCEPT ![f] = FALSE]
        /\ contact' = [contact EXCEPT ![f] =
                         IF f \in Promotable /\ ~promoting[f] THEN 0 ELSE @]
        /\ stamped' = [stamped EXCEPT ![f] = @ \/ echo[f] # NoStamp]
        \* Only the standby's are ever counted.
        /\ \/ Cardinality(acks) < MaxAcks /\ sync[target[f]] = f
                /\ acks' = acks \cup {a}
           \/ UNCHANGED acks
        /\ UNCHANGED <<diskVars, role, old, leaderVars, target, live, echo,
                       promoting, named, stopped, batch, restarts, clients>>

\* count_acknowledgement.
Count(a) ==
    LET l == a.to
        counts == /\ Leads(l) /\ sync[l] = a.from
                  /\ a.e = epoch[l] \/ ~On("ack-epoch")
                  /\ a.lsn <= Len(log[l])
                  /\ ~(a.stamp = NoStamp /\ seen[l] /\ On("refuse-unstamped"))
        fromReceipt == a.stamp = NoStamp \/ ~On("stamp")
    IN  /\ a \in acks
        /\ acks' = acks \ {a}
        /\ IF counts
             THEN /\ acked' = [acked EXCEPT ![l] = Max(@, a.lsn)]
                  /\ caught' = [caught EXCEPT ![l] = @ \/ HoldsAll(l, a.lsn)]
                  /\ lease' = [lease EXCEPT ![l] =
                                 IF fromReceipt THEN 0
                                 ELSE IF seen[l] THEN Min(@, a.stamp)
                                 ELSE a.stamp]
                  /\ seen' = [seen EXCEPT ![l] = @ \/ a.stamp # NoStamp]
             ELSE UNCHANGED <<acked, caught, lease, seen>>
        /\ UNCHANGED <<diskVars, role, old, sync, opened, admitted, waiting,
                       followerVars, batch, restarts, clients>>

-----------------------------------------------------------------------------
(* The operator: promote_follower. *)

BeginPromotion(f) ==
    /\ role[f] = "follower" /\ f \notin old /\ ~promoting[f]
    /\ epoch[f] < MaxEpoch
    /\ \/ /\ f \in Unforced
          /\ named[f] \/ ~On("standby-only")
          /\ stamped[f] \/ ~On("stamped-first")
       \/ f \in Forced
       \* The operator's assertion holds: nobody else serves or can be promoted.
       \/ /\ f \in ForcedGone
          /\ \A n \in Nodes \ {f} :
                role[n] = "gone" \/ (role[n] = "follower" /\ n \notin Promotable)
    /\ promoting' = [promoting EXCEPT ![f] = TRUE]
    /\ UNCHANGED <<diskVars, role, old, leaderVars, target, live, echo, owes,
                   contact, stamped, named, stopped, batch, acks, restarts,
                   clients>>

\* The follower part of n's process ends.
NoFollower(n) ==
    /\ live' = [live EXCEPT ![n] = FALSE]
    /\ echo' = [echo EXCEPT ![n] = NoStamp]
    /\ owes' = [owes EXCEPT ![n] = FALSE]
    /\ stamped' = [stamped EXCEPT ![n] = FALSE]
    /\ promoting' = [promoting EXCEPT ![n] = FALSE]
    /\ stopped' = [stopped EXCEPT ![n] = FALSE]

\* The wait is over: intent, raise and FOLLOWER's removal, as one step (a
\* crash in between serves nothing until a leader open completes them).
FinishPromotion(f) ==
    LET start == [e |-> epoch[f] + 1, s |-> Len(log[f]), n |-> f]
    IN  /\ role[f] = "follower" /\ promoting[f]
        /\ contact[f] >= Wait \/ ~On("promotion-wait")
        /\ role' = [role EXCEPT ![f] = "leader"]
        /\ epoch' = [epoch EXCEPT ![f] = @ + 1]
        /\ lineage' = [lineage EXCEPT ![f] = Append(@, start)]
        /\ sync' = [sync EXCEPT ![f] = None]
        /\ opened' = [opened EXCEPT ![f] = Len(log[f])]
        /\ contact' = [contact EXCEPT ![f] = Wait]
        /\ named' = [named EXCEPT ![f] = FALSE]
        /\ target' = [target EXCEPT ![f] = None]
        /\ batch' = [batch EXCEPT ![f] = <<>>]
        /\ NoFollower(f)
        /\ UNCHANGED <<log, old, acked, lease, seen, caught, admitted, waiting,
                       acks, restarts, clients>>

-----------------------------------------------------------------------------
(* Crashes and restarts. A down node is one that takes no step, so the crash *)
(* and the next open are one step.                                           *)

\* What a leader process's end takes with it: its streams, and what was on
\* its way to it.
EndLeader(n) ==
    /\ acks' = {a \in acks : a.to # n}
    /\ acked' = [acked EXCEPT ![n] = 0]
    /\ seen' = [seen EXCEPT ![n] = FALSE]
    /\ caught' = [caught EXCEPT ![n] = FALSE]
    /\ admitted' = [admitted EXCEPT ![n] = FALSE]
    /\ waiting' = [waiting EXCEPT ![n] = {}]

EndStreams(gone) ==
    /\ live' = [f \in Nodes |-> live[f] /\ f \notin gone]
    /\ echo' = [f \in Nodes |-> IF f \in gone THEN NoStamp ELSE echo[f]]
    /\ owes' = [f \in Nodes |-> owes[f] /\ f \notin gone]
    /\ batch' = [f \in Nodes |-> IF f \in gone THEN <<>> ELSE batch[f]]

Following(n) == {f \in Nodes : target[f] = n}

RestartLeader(n) ==
    /\ Leads(n) /\ restarts < MaxRestarts
    /\ restarts' = restarts + 1
    /\ \E s \in {sync[n]} \cup (IF n \in MayDrop THEN {None} ELSE {}) :
          sync' = [sync EXCEPT ![n] = s]
    /\ EndLeader(n)
    /\ lease' = [lease EXCEPT ![n] = IF On("restart-lapsed") THEN Lease ELSE 0]
    /\ opened' = [opened EXCEPT ![n] = Len(log[n])]
    /\ EndStreams(Following(n))
    /\ UNCHANGED <<diskVars, role, old, target, contact, stamped, promoting,
                   named, stopped, clients>>

\* An old leader's directory opened with EZU_FOLLOW set to another node.
RestartAsFollower(n) ==
    /\ Leads(n) /\ n \in Rejoin /\ restarts < MaxRestarts
    /\ restarts' = restarts + 1
    /\ role' = [role EXCEPT ![n] = "follower"]
    /\ sync' = [sync EXCEPT ![n] = None]
    /\ EndLeader(n)
    /\ lease' = [lease EXCEPT ![n] = Lease]
    /\ \E l \in Nodes \ {n} : target' = [target EXCEPT ![n] = l]
    /\ EndStreams(Following(n))
    /\ contact' = [contact EXCEPT ![n] = IF n \in Promotable THEN 0 ELSE @]
    /\ UNCHANGED <<diskVars, old, opened, stamped, promoting, named, stopped,
                   clients>>

\* Its acknowledgements stay on their way. It may come back upgraded, or
\* following another node.
RestartFollower(n) ==
    /\ role[n] = "follower" /\ restarts < MaxRestarts
    /\ restarts' = restarts + 1
    /\ \E o \in {old, old \ {n}} : old' = o
    /\ \E l \in {target[n]} \cup {m \in Nodes \ {n} : Leads(m)} :
          target' = [target EXCEPT ![n] = l]
    /\ contact' = [contact EXCEPT ![n] =
                     IF n \in Promotable /\ On("restart-wait") THEN 0 ELSE Wait]
    /\ batch' = [batch EXCEPT ![n] = <<>>]
    /\ NoFollower(n)
    /\ UNCHANGED <<diskVars, role, leaderVars, named, acks, clients>>

\* A follower whose disk was lost comes back empty under its node id.
ReplaceFollower(n) ==
    /\ role[n] = "follower" /\ n \in Replace /\ restarts < MaxRestarts
    /\ restarts' = restarts + 1
    /\ log' = [log EXCEPT ![n] = <<>>]
    /\ epoch' = [epoch EXCEPT ![n] = 0]
    /\ lineage' = [lineage EXCEPT ![n] = <<>>]
    /\ named' = [named EXCEPT ![n] = FALSE]
    /\ contact' = [contact EXCEPT ![n] = IF n \in Promotable THEN 0 ELSE Wait]
    /\ batch' = [batch EXCEPT ![n] = <<>>]
    /\ NoFollower(n)
    /\ UNCHANGED <<role, old, leaderVars, target, acks, clients>>

Lose(n) ==
    /\ n \in MayGo /\ role[n] # "gone"
    /\ role' = [role EXCEPT ![n] = "gone"]
    /\ sync' = [sync EXCEPT ![n] = None]
    /\ EndLeader(n)
    /\ lease' = [lease EXCEPT ![n] = Lease]
    /\ EndStreams(Following(n) \cup {n})
    /\ UNCHANGED <<diskVars, old, opened, target, contact, stamped, promoting,
                   named, stopped, restarts, clients>>

-----------------------------------------------------------------------------
Next ==
    \/ Tick
    \/ \E n \in Nodes :
        \/ Admit(n) \/ Write(n) \/ Release(n)
        \/ Connect(n) \/ Disconnect(n) \/ Ship(n) \/ Apply(n) \/ Acknowledge(n)
        \/ BeginPromotion(n) \/ FinishPromotion(n)
        \/ RestartLeader(n) \/ RestartAsFollower(n) \/ RestartFollower(n)
        \/ ReplaceFollower(n) \/ Lose(n)
    \/ \E a \in acks : Count(a)

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Invariants. *)

\* A leader nobody was promoted past.
Newest(n) == Leads(n) /\ \A m \in Nodes : epoch[m] <= epoch[n]

\* The promoted node holds every write acknowledged to a client, by any node,
\* before or after the promotion.
NoLostWrite ==
    \A n \in Nodes : Newest(n) /\ epoch[n] > 0 =>
        \A w \in clients : w.lsn <= Len(log[n]) /\ log[n][w.lsn] = w.r

\* No two writes acknowledged to clients took one LSN.
OneHistory == \A v, w \in clients : v.lsn = w.lsn => v.r = w.r

\* Two nodes never serve at once: check_lease admits reads and writes on one.
OneServer == \A m, n \in Nodes : Serves(m) /\ Serves(n) => m = n

\* No node can acknowledge a write to a client while a newer leader serves
\* (Release is enabled in every state this forbids).
NoLateAcknowledgement ==
    \A m, n \in Nodes : Serves(m) /\ Leads(n) /\ epoch[m] > epoch[n] =>
        \A lsn \in waiting[n] : lsn > acked[n]

\* A follower's history is a prefix of the history it is shipped.
FollowerIsPrefix ==
    \A f \in Nodes : live[f] =>
        /\ IsPrefix(log[f], log[target[f]])
        /\ IsPrefix(lineage[f], lineage[target[f]])

\* What check_lineage rests on: nodes with one lineage have one history.
LineageNamesHistory ==
    \A m, n \in Nodes : lineage[m] = lineage[n] =>
        IsPrefix(log[m], log[n]) \/ IsPrefix(log[n], log[m])

\* No other follower holds a write the standby lacks, so each can follow it.
FollowersBehindStandby == IsPrefix(log["F"], log["S"])
=============================================================================
