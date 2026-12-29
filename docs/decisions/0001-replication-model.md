# ADR 0001: Keep a checked model of the replication protocol

- Status: Accepted (2026-12-29)
- Issue: [#95](https://github.com/Sannrox/ezu/issues/95)
- Models the source at `d5693d5`, with the fix of
  [#97](https://github.com/Sannrox/ezu/issues/97)

## Decision

Keep the model in [`0001-replication-model/`](0001-replication-model/) and run
it in CI when a file in that directory changes. A pull request that changes
the lease, acknowledgements, epochs, lineage or promotion changes the model
with it, or says why the model still fits.

The protocol stays as it is under this ADR. The model found three states the
README rules out. Each gets its own bug Issue. The first, a standby promoted
while still catching up, is fixed and now holds; see Naming the standby.

CI cannot tell that the code moved away from the model: it only proves the
model still says what this page says. That is why the run is tied to the
model's directory and the code side is a review rule. The CI job is not part
of this change.

Alternatives:

- **One-off proof.** The next protocol change would start from nothing, and
  the full run takes under two minutes.
- **Change the protocol now.** The core (lease, stamps, wait, lineage) holds.
  What fails is when a standby may be promoted without `force`, which is a
  local fix.

## Answer

With a sync standby, new, replaced or in sync from the first write, and one
operator who promotes it without `force`, no reachable state within the bounds
loses an acknowledged write, lets two nodes serve at once, or gives a follower
a history that is not a prefix of its leader's. Message loss, delay and
reordering, pauses, restarts and clock drift within the margin are covered. A
standby that sends unstamped acknowledgements does not change that: it cannot
be promoted without `force` until it is upgraded and has acknowledged with a
stamp.

Outside those conditions the shipped protocol reaches these states:

| Case | Violated | What happens |
| --- | --- | --- |
| `standby-dropped` | `OneServer` | The leader restarts without `EZU_SYNC_STANDBY`, as the README says to continue alone. The cut-off standby is still named and is promoted without `force`. Both acknowledge writes. |
| `late-acknowledgement` | `NoLateAcknowledgement` | The standby's acknowledgement is held up past the promotion. The old leader, its lease lapsed, still answers the waiting client with success. The promoted node holds that write, so nothing is lost. |
| `force-alive` | `OneServer` | A forced follower while the old leader and standby live. Documented. |
| `force-old-standby` | `OneServer` | A standby upgraded and forced while an unstamped acknowledgement of its earlier process is on its way. The operator's assertion covers it. |

The first two were reproduced against the engine with tests that are not
committed. The second needs a write to wait longer than the lease: a paused
process, or `EZU_SYNC_TIMEOUT` above 10.5 seconds. The first has no fix on the
standby alone, as it cannot hear that it was dropped.

### Naming the standby

The leader names its standby, which allows its promotion without `force`, only
once the standby's current stream holds everything the leader's log held when
it opened (`standby-behind`) and everything acknowledged since
(`standby-replaced`: an empty disk under the same node id, the leader running
on). What the stream resumed after counts as held, as the leader checked it
against its log, so a reconnect does not take the name from a standby that has
everything. The leader decides this, so one of an earlier release still names
a standby that is behind.

## Invariants

| Name | Meaning |
| --- | --- |
| `NoLostWrite` | The promoted node holds every write any node acknowledged to a client. |
| `OneHistory` | No two acknowledged writes took the same LSN. |
| `OneServer` | At most one node passes `check_lease` (a leader without a standby always does). |
| `NoLateAcknowledgement` | No node can acknowledge a write to a client while a newer leader serves. |
| `FollowerIsPrefix` | The log and lineage of a follower with an open stream are prefixes of its leader's. |
| `LineageNamesHistory` | Of two nodes with the same lineage, one log is a prefix of the other. |
| `FollowersBehindStandby` | The plain follower holds nothing the standby lacks. |
| `NoStaleAppend` | No record is appended to a directory promoted past its writer. |
| `RecordsFollowTheirStart` | Every record past epoch 0 follows a recorded start of its epoch. |

## Bounds

[`check.py`](0001-replication-model/check.py) holds the bounds of each case.
"Holds" means every reachable state within them was visited. The largest:

| Case | Nodes | Log | Acknowledgements in flight | Restarts | States |
| --- | --- | --- | --- | --- | --- |
| `pair` | leader, standby | 3 | 2 | 2 | 514,950 |
| `pair-fine-clocks` | leader, standby | 1 | 1 | 1 | 457,019 |
| `pair-old-standby` | leader, standby | 1 | 2 | 2 | 28,075 |
| `standby-behind` | leader, standby | 3 | 2 | 2 | 61,215 |
| `standby-replaced` | leader, standby | 2 | 2 | 2 | 41,413 |
| `rejoin` | leader, standby | 2 | 1 | 2 | 65,968 |
| `three` | with a plain follower | 2 | 1 | 1 | 283,003 |
| `three-rejoin` | with a plain follower | 2 | 1 | 1 | 284,077 |
| `force-follower` | with a plain follower | 2 | 1 | 1 | 198,592 |

Every case has at most one promotion a node, to epoch 1. Runs are not bounded
in time: the model keeps ages, not clocks, capped where the code stops caring.

**Time.** Each tick moves each clock at its own rate, chosen anew. The real
margin is 5% for clocks up to 5% apart. The model uses a 25% margin for 25%
(`pair-fine-clocks`) and 100% for 100% (the other pair cases), which needs far
fewer ticks. What carries over is that the margin equals the largest ratio of
the two rates: 1.05 leases on the faster clock are never shorter than one
lease on the slower. The bound is on that ratio. Two clocks that are each 5%
off true time in opposite directions are 10.5% apart and outside it. The
three-node cases are about history and run without drift.

## Assumptions

- A clock keeps counting while its process is paused. One that stops while the
  machine is suspended breaks the rate bound: the resumed leader would still
  think it holds its lease.
- Synced data survives a crash, and a node's directory is not copied or
  restored from a backup. A lost one is replaced by an empty one.
- Node ids are unique, and only the operator's actions above are taken.
- Forcing the plain follower (`force-follower`) happens once the leader and
  the standby are gone for good. The history invariants are not checked there,
  as `force` is documented to lose writes.

## Safeguards

Each was switched off alone. The run passes only if the named invariant breaks.

| Safeguard | Breaks |
| --- | --- |
| A write waits for the standby (`await_standby`) | `NoLostWrite` |
| The lease runs from the stamp, not from receipt | `OneServer` |
| A promotion waits out the lease | `OneServer` |
| The wait has the clock margin | `OneServer` |
| No acknowledgement leaves once a promotion began | `OneServer` |
| A restarted leader starts without a lease | `OneServer` |
| A restarted standby waits from its open (when forced) | `OneServer` |
| Only a standby that sent a stamp is promoted | `OneServer` |
| Only the newest sync stream counts | `OneServer` |
| Only the named standby is promoted | `OneServer` |
| The standby is named only once it caught up | `NoLostWrite` |
| Caught up includes what was acknowledged since the leader opened | `NoLostWrite` |
| Other followers get only what the standby acknowledged | `FollowersBehindStandby` |
| The lineage check on connect and on each epoch | `FollowerIsPrefix` |
| `Wal`: the epoch check before an append | `NoStaleAppend` |
| `Wal`: the lock held from that check through the append | `NoStaleAppend` |
| `Wal`: the lineage written before the epoch | `RecordsFollowTheirStart` |

Four break nothing alone, because another safeguard stands behind them:

- Refusing unstamped acknowledgements after a stamped one. The newest-stream
  rule already drops everything it would refuse.
- Comparing the last record on connect, refusing an older epoch, and counting
  acknowledgements only at the leader's epoch. With the lineage check off, any
  one of the three still keeps `NoLostWrite` and `OneHistory`
  (`only-last-record`, `only-epoch-back`, `only-ack-epoch`). With all four
  off, `OneHistory` breaks (`no-history-guard`).

## Modelled, and only read in code

Modelled in `Replication.tla`: the lease check and the gap before the append,
the wait for the standby, shipping one record or a heartbeat at a time, epoch
and lineage adoption, acknowledgements and their stamps, sync sessions, the
standby's name in `FOLLOWER`, promotion with and without `force`, restarts, a
standby's disk replaced, and an old leader coming back as a follower. Modelled in `WalFence.tla`: appends
against a directory-local `Wal::promote`, with crashes between their steps.

Read in code and left out:

- **A crash inside an in-place promotion.** Intent, raise and the removal of
  `FOLLOWER` are one step. In between, the node serves nothing: a follower open
  refuses the directory and a leader open completes the promotion.
- **The record's CRC.** Two writes can have equal payloads, so the model
  compares only the last record's epoch, which is weaker than the code.
- **A follower without a last record or lineage** is trusted by the leader. In
  the model it is always empty. One seeded from a snapshot copy is not covered.
- **Reads.** A leader's reads can show writes not yet acknowledged, as
  documented. The model only says which node may serve them.
- **Snapshots, retention, event gating, segments and torn writes.** They
  decide whether a record can still be shipped or read, not who may write.
- **Owners from before epochs**, and epochs without a recorded start. A
  promotion refuses the first.
- **A leader rolled back to a build without stamps.** The standby remembers for
  its process's life that it sent a stamp, so it would still be promotable
  without `force`. v0.1.0 already sends stamps, so no tagged release is
  affected. The same holds for the unstamped standby above.
- **Liveness.** Nothing here shows that a promotion finishes or a follower
  catches up.

## Run it

Java 11 or later and the TLA+ tools 1.7.4 (`tla2tools.jar`, SHA-256
`936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88`), kept
outside the repository:

```sh
TLA2TOOLS_JAR=/path/to/tla2tools.jar python3 docs/decisions/0001-replication-model/check.py
```

It uses four workers and at most 2.8 GB of heap. Name cases to run only those,
and set `TRACE=1` to see a violation's trace.
