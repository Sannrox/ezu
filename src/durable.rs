//! Durability: the live index behind a write-ahead log and snapshots.
//!
//! A write is applied to the index, appended to the WAL and synced before it
//! is acknowledged; a batch shares one sync (group commit). Every N records
//! or T milliseconds a snapshot of all namespaces is written and the WAL it
//! covers is dropped, so the log stays bounded. Recovery loads the newest
//! snapshot, bulk-loads the index and replays the WAL after it. When the
//! snapshot is lost or damaged, a [`RebuildSource`] re-syncs the entities.
//!
//! One process owns a directory at a time: `LOCK` is held for the engine's
//! life, so a second instance fails to open instead of writing alongside.
//! [`DurableEngine::promote`] fences an owner that may still run: it refuses
//! every write after. A new owner opens the directory once the old process
//! is gone.
//!
//! A follower ([`DurableEngine::open_follower`]) is read-only: it refuses
//! every write, and changes only by records its leader ships
//! ([`DurableEngine::ship`] there, [`DurableEngine::apply_shipped`] here).
//! It logs them in its own directory, byte for byte at the same LSNs, so its
//! applied LSN is its own last LSN, a restart resumes after it, and its
//! event ids are the leader's. Its directory is marked with a `FOLLOWER`
//! file, and [`DurableEngine::open`] refuses a marked directory: a leader
//! there would write past its leader's log. Before shipping more, a leader
//! checks the follower's last record against its own at that LSN
//! ([`Fingerprint`]), so a follower of another history is refused. A gap, an epoch going back, or a sealed
//! record stops it, fail closed: it keeps serving what it applied, reports
//! unhealthy, and needs a rebuild.
//!
//! A leader with a sync standby ([`DurableEngine::open_sync`])
//! acknowledges a write only once that standby acknowledged its LSN at this
//! leader's epoch ([`DurableEngine::acknowledge`]), waiting after the writer
//! lock is released, so concurrent writes share one round trip. Without an
//! acknowledgement for the lease it refuses reads and writes and reports
//! unhealthy, and it serves fence events only up to the acknowledged LSN.
//! Its other followers are shipped only what the standby acknowledged, so
//! none holds a write the standby lacks.
//!
//! [`DurableEngine::promote_follower`] turns a follower into a leader in
//! place: it stops following, waits out its old leader's lease, records the
//! intent in `FOLLOWER`, raises the epoch past the highest it followed with
//! a new start in the log's lineage (`wal/LINEAGE`, see [`crate::wal`]), and
//! drops the mark. LSNs, and so event ids, continue after the applied LSN.
//! Without force only the leader's sync standby promotes, as it holds every
//! acknowledged write. A crash in between is completed by the next open as
//! a leader. A follower switching to another leader is checked against that
//! leader's lineage ([`DurableEngine::check_lineage`]) as well as its last
//! record, so a log promoted differently is refused even when its last
//! record is the same.

use crate::entity::{Entity, Labels, Namespace, visible};
use crate::fence::{
    EventId, EventPage, Expired, Fence, FenceEvent, Fences, Recent, Space, decode_state,
    encode_state,
};
use crate::index::{Engine, IndexError, Quotas, Upsert};
use crate::keys::sekai_keys::{Dek, KeyId};
use crate::keys::{self, KeyConfig, Keyring};
use crate::metrics::{Gauges, Metrics};
use crate::snapshot::{self, DataFile, Found, Part, SealInfo, SnapshotError};
pub use crate::wal::EpochStart;
use crate::wal::{Entry, Op, Record, Tail, TailError, Wal, WalError};
use std::cell::Cell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct DurabilityConfig {
    pub dir: PathBuf,
    /// Sync every batch before acknowledging it. Off trades durability of
    /// the last moments before a crash for throughput.
    pub fsync: bool,
    /// A segment rolls over after this many bytes.
    pub segment_bytes: u64,
    pub snapshot_every_records: u64,
    pub snapshot_every_ms: i64,
    /// Fence events kept per namespace, in memory and in snapshots, for
    /// readers to resume from; older ones are dropped.
    pub events_retained: usize,
    /// Namespaces encrypted with keys from an external provider; `None`
    /// keeps every namespace in plaintext.
    pub keys: Option<KeyConfig>,
}

/// Where entities and fences come from again when no usable snapshot
/// exists. The rebuilt state replaces everything, so a source must return
/// the fences too (none when it keeps none).
pub trait RebuildSource {
    fn entities(&self) -> Result<Vec<(Namespace, Entity)>, String>;
    fn fences(&self) -> Result<Vec<(Namespace, Fence)>, String>;
}

#[derive(Debug)]
pub enum DurableError {
    Index(IndexError),
    Wal(WalError),
    Snapshot(SnapshotError),
    /// Another process holds the directory.
    Locked,
    /// No usable snapshot and no rebuild source, while the WAL alone no
    /// longer starts at the beginning.
    NeedsRebuild(String),
    /// A write would not fit in one WAL record.
    TooLarge,
    /// The namespace's key is revoked or missing; it refuses reads and
    /// writes until the key returns. Other namespaces are unaffected.
    Sealed(String),
    /// The key store could not be read or written.
    Keys(String),
    /// A reader resumed from before events that are no longer kept.
    Expired(Expired),
    /// A map package could not be written.
    Package(String),
    /// A write could not be made durable after it reached the index; the
    /// engine refuses further writes until it is reopened.
    Failed,
    /// The directory's owner runs a release that ignores epochs, so it could
    /// not be fenced; nothing was promoted.
    LegacyOwner,
    /// The directory was promoted past this engine's epoch: another owner
    /// took over, and this engine refuses every write from now on.
    Fenced {
        epoch: u64,
        directory: u64,
    },
    /// The engine is a follower: only its leader's log changes it.
    ReadOnly,
    /// The directory belongs to a follower and may not be opened as a
    /// leader.
    FollowerDirectory,
    /// Shipping between a leader and a follower cannot go on.
    Replica(ReplicaError),
    /// The sync standby has not acknowledged anything for the lease: the
    /// leader refuses reads and writes until it does again.
    NoStandby,
    /// The sync standby did not acknowledge the write's LSN in time. The
    /// write is logged here and may still reach the standby: its outcome is
    /// unknown. Upserts and deletes are safe to retry.
    Unacknowledged(u64),
    /// A reader resumed from an event past this leader's log: it read from
    /// another history.
    ResumeAhead {
        after: u64,
        last: u64,
    },
    /// The follower directory holds a promotion that did not finish: open it
    /// as a leader, which completes it.
    PromotionPending,
    /// This follower stopped following: it is being promoted, or was.
    Promoted,
    /// A promotion was refused; nothing changed.
    NotPromotable(String),
}

/// Why shipped records cannot be applied, or shipping cannot go on. A
/// follower that meets any of these stops applying (fail closed) and needs
/// a rebuild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplicaError {
    /// The leader no longer holds the records after this LSN: a snapshot
    /// covered and dropped them, or a rebuild skipped past them.
    Gone(u64),
    /// The follower has applied past the leader's last durable LSN: it
    /// followed another log.
    Ahead { applied: u64, leader: u64 },
    /// Shipped records do not continue the applied LSN.
    Gap { applied: u64, next: u64 },
    /// The follower's record at this LSN is not the leader's: it followed
    /// another history.
    Diverged(u64),
    /// A record of an older epoch after one of a newer.
    EpochBack { seen: u64, shipped: u64 },
    /// A record of an encrypted namespace; followers hold no keys.
    Sealed(String),
    /// A shipped payload does not decode.
    Damaged(String),
    /// The leader refused to ship, for a reason that will not pass.
    Leader(String),
    /// The follower's lineage through this LSN is not the leader's: one of
    /// them was promoted where the other was not.
    Lineage(u64),
}

impl std::fmt::Display for ReplicaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone(lsn) => write!(
                f,
                "the leader no longer holds the records after {lsn}; rebuild the follower"
            ),
            Self::Ahead { applied, leader } => write!(
                f,
                "the follower applied {applied}, past the leader's last {leader}"
            ),
            Self::Diverged(lsn) => write!(
                f,
                "the follower's record {lsn} differs from the leader's; rebuild the follower"
            ),
            Self::Gap { applied, next } => {
                write!(f, "shipped record {next} does not follow applied {applied}")
            }
            Self::EpochBack { seen, shipped } => write!(
                f,
                "a record of epoch {shipped} after epoch {seen} was shipped"
            ),
            Self::Sealed(namespace) => write!(
                f,
                "namespace {namespace} is encrypted, and followers do not replicate encrypted namespaces"
            ),
            Self::Damaged(why) => write!(f, "a shipped record is damaged: {why}"),
            Self::Leader(why) => write!(f, "the leader refused to ship: {why}"),
            Self::Lineage(lsn) => write!(
                f,
                "the follower's epoch history through {lsn} is not the leader's (a promotion \
                 differs); rebuild the follower"
            ),
        }
    }
}

impl std::fmt::Display for DurableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Index(error) => write!(f, "{error}"),
            Self::Wal(error) => write!(f, "{error}"),
            Self::Snapshot(error) => write!(f, "{error}"),
            Self::Locked => f.write_str("the data directory is held by another process"),
            Self::TooLarge => f.write_str("the write is larger than one log record"),
            Self::Sealed(why) => write!(f, "namespace unavailable: {why}"),
            Self::Keys(why) => write!(f, "key store: {why}"),
            Self::Package(why) => write!(f, "package: {why}"),
            Self::Expired(Expired {
                dropped: (lsn, index),
            }) => write!(
                f,
                "events up to {lsn}/{index} are no longer kept; resume from a later id"
            ),
            Self::NeedsRebuild(why) => write!(f, "recovery needs a rebuild source: {why}"),
            Self::Failed => {
                f.write_str("durability was lost after a failed write; reopen to recover")
            }
            Self::LegacyOwner => {
                f.write_str("the directory's owner does not honor epochs; stop it first")
            }
            Self::Fenced { epoch, directory } => write!(
                f,
                "fenced: this engine is at epoch {epoch}, the directory at {directory}"
            ),
            Self::ReadOnly => f.write_str("this node is a read-only follower; write to its leader"),
            Self::FollowerDirectory => f.write_str(
                "the data directory belongs to a follower (it holds FOLLOWER); open it as a \
                 follower, or promote it (Replication.Promote)",
            ),
            Self::Replica(error) => write!(f, "replication: {error}"),
            Self::NoStandby => f.write_str(
                "no acknowledgement from the sync standby within the lease; \
                 refusing reads and writes until it acknowledges again",
            ),
            Self::Unacknowledged(lsn) => write!(
                f,
                "the sync standby did not acknowledge LSN {lsn} in time; the outcome is \
                 unknown, retry the write"
            ),
            Self::ResumeAhead { after, last } => write!(
                f,
                "resume point {after} is past this leader's last LSN {last}; it was read \
                 from another history"
            ),
            Self::PromotionPending => f.write_str(
                "a promotion of this follower did not finish; start it as a leader (without \
                 EZU_FOLLOW) to complete it",
            ),
            Self::Promoted => f.write_str("this node stopped following to be promoted"),
            Self::NotPromotable(why) => write!(f, "promotion refused: {why}"),
        }
    }
}

impl std::error::Error for DurableError {}

impl From<IndexError> for DurableError {
    fn from(error: IndexError) -> Self {
        Self::Index(error)
    }
}
impl From<WalError> for DurableError {
    fn from(error: WalError) -> Self {
        match error {
            WalError::Fenced { epoch, directory } => Self::Fenced { epoch, directory },
            WalError::LegacyOwner => Self::LegacyOwner,
            error => Self::Wal(error),
        }
    }
}
impl From<ReplicaError> for DurableError {
    fn from(error: ReplicaError) -> Self {
        Self::Replica(error)
    }
}
impl From<SnapshotError> for DurableError {
    fn from(error: SnapshotError) -> Self {
        Self::Snapshot(error)
    }
}

struct Writer {
    fences: Fences,
    /// Sealed namespaces' data, as stored, carried into every snapshot
    /// until their keys return.
    carried: HashMap<String, Part>,
    wal: Wal,
    since_snapshot: u64,
    snapshot_at_ms: i64,
    /// The LSN the newest snapshot covers; every record after it is read
    /// again on recovery.
    snapshot_lsn: u64,
}

pub struct DurableEngine {
    engine: Engine,
    writer: Mutex<Writer>,
    events: Mutex<HashMap<Namespace, Recent>>,
    /// Event ids below this are unknown to every namespace; fixed at open.
    events_floor: Option<EventId>,
    /// Counts publishes, so a subscriber waits for new events.
    published: tokio::sync::watch::Sender<u64>,
    /// The last LSN known durable, which is as far as followers are
    /// shipped; on a follower, the applied LSN.
    durable: tokio::sync::watch::Sender<u64>,
    /// Set on a follower.
    following: Option<Following>,
    /// Set on a leader with a sync standby.
    sync: Option<SyncState>,
    /// The log's lineage, as shipped to followers and checked against
    /// theirs; it changes only with the epoch.
    lineage: Mutex<Vec<EpochStart>>,
    quotas: Quotas,
    config: DurabilityConfig,
    keyring: Keyring,
    failed: AtomicBool,
    metrics: Metrics,
    /// Shared on `wal/OWNER`, telling a promotion this owner honors epochs.
    /// Declared before `_lock`, so it is released first: fields drop in
    /// order, and `OWNER` held without `LOCK` would let a release without
    /// epochs take `LOCK` and pass for this owner.
    _owner: File,
    _lock: File,
}

/// A follower's view of its leader, for health and metrics, and its
/// promotion.
#[derive(Default)]
struct Following {
    leader_lsn: AtomicU64,
    connected: AtomicBool,
    /// Why it stopped applying, fail closed.
    stopped: Mutex<Option<String>>,
    /// It stopped for a reason other than its leader's log (durability was
    /// lost), so it cannot be promoted in place.
    lost: AtomicBool,
    /// Its leader named it the sync standby, caught up; kept in `FOLLOWER`.
    designated: AtomicBool,
    contact: Mutex<Contact>,
    /// Promoted in place: a leader from then on.
    promoted: AtomicBool,
}

/// A follower's acknowledgements, ordered against a promotion.
struct Contact {
    /// When the last acknowledgement was let out; when the engine opened
    /// before its first, as an acknowledgement sent by an earlier process is
    /// unknown.
    acknowledged: Instant,
    /// A promotion began: no acknowledgement leaves any more.
    promoting: bool,
    /// This process let out a stamped acknowledgement: its leader runs its
    /// lease from stamps, so no unstamped one (of an earlier process of
    /// this node) is counted any more.
    stamped: bool,
}

impl Default for Contact {
    fn default() -> Self {
        Self {
            acknowledged: Instant::now(),
            promoting: false,
            stamped: false,
        }
    }
}

/// How long a leader without an acknowledgement from its sync standby goes
/// on serving (its lease), and so how long a promotion waits after the last
/// acknowledgement before taking writes.
pub const LEASE: Duration = Duration::from_secs(10);

/// How long a promotion waits after the follower's last acknowledgement, for
/// an old leader's `lease`. The old leader's lease runs from when it sent
/// what that acknowledgement echoes (see [`DurableEngine::acknowledge`]),
/// which was before the acknowledgement left, however late it arrives. The
/// two clocks need not agree on the time, only on its rate: the twentieth
/// added covers rates up to 5% apart.
fn promotion_wait(lease: Duration) -> Duration {
    lease + lease / 20
}

/// A sync standby, as a leader is configured with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStandby {
    /// The standby's node id (its `EZU_NODE_ID`); acknowledgements from any
    /// other node are not counted.
    pub node_id: String,
    /// How long a write waits for the standby's acknowledgement.
    pub timeout: Duration,
    /// Without an acknowledgement this long, reads and writes are refused.
    pub lease: Duration,
}

/// A leader's sync standby and what it acknowledged.
struct SyncState {
    standby: SyncStandby,
    /// The leader's epoch, fixed while it is open: a raise fences it.
    epoch: u64,
    /// The log's last LSN when this engine opened: any write through it may
    /// have been acknowledged without this standby.
    opened: u64,
    acked: Mutex<Acked>,
    /// Signalled when the acknowledged LSN grows, for blocking waits.
    advanced: Condvar,
    /// The acknowledged LSN, for async waits ([`DurableEngine::acknowledged`]).
    acked_lsn: tokio::sync::watch::Sender<u64>,
    /// What stamps count from ([`DurableEngine::stamp`]).
    origin: Instant,
}

thread_local! {
    /// Set inside [`DurableEngine::deferring`]: the engine whose writes on
    /// this thread do not wait for the standby, and the LSN they must be
    /// acknowledged through.
    static DEFERRED: Cell<Option<(usize, u64)>> = const { Cell::new(None) };
}

/// The result of work run by [`DurableEngine::deferring`]: not yet
/// acknowledged by the sync standby. Only [`DurableEngine::acknowledged`]
/// gives the value up.
#[must_use = "a write is acknowledged only once DurableEngine::acknowledged returns its value"]
pub struct Pending<T> {
    value: T,
    /// The LSN the standby must acknowledge first.
    lsn: u64,
}

#[derive(Default)]
struct Acked {
    /// The highest LSN the standby acknowledged since this engine opened.
    lsn: u64,
    /// When the standby last acknowledged anything; `None` before its first.
    at: Option<Instant>,
    /// The last acknowledgement carried no stamp: a standby from before
    /// promotion.
    unstamped: bool,
    /// The newest stamp acknowledged; 0 before the first. From the first
    /// on, unstamped acknowledgements are refused for good.
    stamp: u64,
    /// Unstamped acknowledgements refused after a stamped one.
    refused_unstamped: u64,
    /// The standby's current sync stream ([`DurableEngine::sync_session`]).
    session: u64,
    /// The highest LSN acknowledged since that stream opened: unlike `lsn`,
    /// never what a lost disk held under the same node id.
    held: u64,
}

/// Where a leader's sync standby stands, read for health and metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standby {
    pub acked_lsn: u64,
    /// Whether an acknowledgement arrived within the lease.
    pub lease_held: bool,
    /// Whether the last acknowledgement carried no stamp (a standby from
    /// before promotion, whose lease renews from receipt).
    pub unstamped: bool,
    /// Unstamped acknowledgements refused after a stamped one: from a
    /// standby process older than the one now acknowledging.
    pub refused_unstamped: u64,
}

/// Where a follower stands, read for health and metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replication {
    /// The leader's last durable LSN, as last heard.
    pub leader_lsn: u64,
    pub applied_lsn: u64,
    /// Whether a stream from the leader is open.
    pub connected: bool,
    /// Why the follower stopped applying, fail closed.
    pub stopped: Option<String>,
}

impl Replication {
    /// Records the leader holds that the follower has not applied.
    pub fn lag(&self) -> u64 {
        self.leader_lsn.saturating_sub(self.applied_lsn)
    }
}

/// A leader's read position in its log for one follower; see
/// [`DurableEngine::ship`].
pub struct Shipping {
    tail: Tail,
    /// Ship only what the sync standby acknowledged.
    acknowledged: bool,
}

impl Shipping {
    /// Ship only records the sync standby acknowledged (all without one):
    /// for every follower but the standby, so none ever holds a write the
    /// standby lacks, and each can follow the standby once it is promoted.
    pub fn acknowledged_only(self) -> Self {
        Self {
            acknowledged: true,
            ..self
        }
    }
}

/// What identifies a logged record across a leader and its followers: the
/// CRC32 of its payload (which holds its LSN) and the epoch it was logged
/// at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint {
    pub crc32: u32,
    pub epoch: u64,
}

/// A follower's data directory carries this file.
const FOLLOWER: &str = "FOLLOWER";
const FOLLOWER_TEXT: &str = "A follower's data directory; a leader refuses to open it.";

/// What a follower's `FOLLOWER` file records besides marking the directory,
/// one line each after the text: `standby`, and `promoting <epoch>
/// <start lsn> <node id>`. Releases before promotion only check the file
/// exists.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Marker {
    /// The leader named this node its sync standby, caught up.
    standby: bool,
    /// A promotion began: it starts this epoch.
    promoting: Option<EpochStart>,
}

impl Marker {
    /// The marker in `dir`, `None` without one.
    fn read(dir: &std::path::Path) -> Result<Option<Self>, DurableError> {
        let text = match fs::read_to_string(dir.join(FOLLOWER)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(WalError::Io(error).into()),
        };
        let damaged = || DurableError::Wal(WalError::Corrupt("FOLLOWER: damaged".into()));
        let mut marker = Self::default();
        for line in text.lines() {
            if line == "standby" {
                marker.standby = true;
            } else if let Some(intent) = line.strip_prefix("promoting ") {
                let mut fields = intent.splitn(3, ' ');
                let mut number = || fields.next().and_then(|field| field.parse().ok());
                let (Some(epoch), Some(start_lsn)) = (number(), number()) else {
                    return Err(damaged());
                };
                let node_id = fields.next().ok_or_else(damaged)?.to_string();
                marker.promoting = Some(EpochStart {
                    epoch,
                    start_lsn,
                    node_id,
                });
            }
        }
        Ok(Some(marker))
    }

    /// Write this marker into `dir`, durably and whole.
    fn write(&self, dir: &std::path::Path) -> Result<(), DurableError> {
        let mut text = format!("{FOLLOWER_TEXT}\n");
        if self.standby {
            text.push_str("standby\n");
        }
        if let Some(start) = &self.promoting {
            text.push_str(&format!(
                "promoting {} {} {}\n",
                start.epoch, start.start_lsn, start.node_id
            ));
        }
        let fresh = dir.join("FOLLOWER.new");
        let written = (|| {
            let mut file = File::create(&fresh)?;
            std::io::Write::write_all(&mut file, text.as_bytes())?;
            file.sync_all()?;
            fs::rename(&fresh, dir.join(FOLLOWER))?;
            crate::wal::sync_dir(dir)
        })();
        written.map_err(|error| WalError::Io(error).into())
    }

    /// Unmark `dir`: it is a leader's from now on.
    fn remove(dir: &std::path::Path) -> Result<(), DurableError> {
        fs::remove_file(dir.join(FOLLOWER))
            .and_then(|()| crate::wal::sync_dir(dir))
            .map_err(|error| WalError::Io(error).into())
    }
}

/// Complete in `wal` the promotion `intent` names, as far as it got: the
/// raise to its epoch, starting after the log's last LSN. Anything else in
/// the log than that promotion left is refused.
fn finish_promotion(wal: &mut Wal, intent: &EpochStart) -> Result<(), DurableError> {
    if wal.epoch() == intent.epoch && wal.lineage().last() == Some(intent) {
        return Ok(());
    }
    if wal.epoch() + 1 != intent.epoch || wal.last_lsn() != intent.start_lsn {
        return Err(WalError::Corrupt(format!(
            "FOLLOWER: a promotion to epoch {} after LSN {} does not continue this log at \
             epoch {}, LSN {}",
            intent.epoch,
            intent.start_lsn,
            wal.epoch(),
            wal.last_lsn()
        ))
        .into());
    }
    Ok(wal.raise(intent.epoch, vec![intent.clone()])?)
}

/// Committed records for a follower, all of one epoch, the leader's last
/// LSN it may be shipped when they were read, and the leader's lineage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shipped {
    pub epoch: u64,
    /// Record payloads as logged, in LSN order.
    pub records: Vec<Vec<u8>>,
    pub leader_lsn: u64,
    /// The leader's epoch starts, which a follower takes with its epochs.
    pub lineage: Vec<EpochStart>,
    /// The leader's [`DurableEngine::stamp`] taken before the read, which
    /// the follower's acknowledgement echoes.
    pub stamp: u64,
}

impl DurableEngine {
    /// Open or recover the engine in `config.dir`.
    pub fn open(
        config: DurabilityConfig,
        quotas: Quotas,
        rebuild: Option<&dyn RebuildSource>,
        now_ms: i64,
    ) -> Result<Self, DurableError> {
        Self::open_as(config, quotas, rebuild, now_ms, None, None)
    }

    /// [`Self::open`] as a leader that waits for `standby`: a write is
    /// acknowledged only once the standby acknowledged its LSN at this
    /// leader's epoch, and without an acknowledgement for the lease reads and
    /// writes are refused. Until the standby's first acknowledgement after
    /// opening, it is refused too: an old leader that restarts serves nothing
    /// on its own. Recovery keeps every event it restores beyond the
    /// retention: this leader does not know which of them the standby
    /// acknowledged, and none may be dropped before it could be served.
    pub fn open_sync(
        config: DurabilityConfig,
        quotas: Quotas,
        rebuild: Option<&dyn RebuildSource>,
        now_ms: i64,
        standby: SyncStandby,
    ) -> Result<Self, DurableError> {
        Self::open_as(config, quotas, rebuild, now_ms, None, Some(standby))
    }

    /// Open or recover a follower in `config.dir`, its own directory: it
    /// serves reads and refuses writes, and its applied LSN is the last it
    /// logged. A new directory starts before the leader's first record; one
    /// seeded with a copy of a leader's snapshot set starts after it. It
    /// takes no keys, as encrypted namespaces are not replicated, and no
    /// rebuild source, as its leader is its source.
    pub fn open_follower(
        config: DurabilityConfig,
        quotas: Quotas,
        now_ms: i64,
    ) -> Result<Self, DurableError> {
        if config.keys.is_some() {
            return Err(DurableError::Keys(
                "a follower takes no keys: encrypted namespaces are not replicated".into(),
            ));
        }
        Self::open_as(
            config,
            quotas,
            None,
            now_ms,
            Some(Following::default()),
            None,
        )
    }

    fn open_as(
        config: DurabilityConfig,
        quotas: Quotas,
        rebuild: Option<&dyn RebuildSource>,
        now_ms: i64,
        following: Option<Following>,
        standby: Option<SyncStandby>,
    ) -> Result<Self, DurableError> {
        // Events restored at or below this LSN may be dropped past the
        // retention: none with a sync standby, which acknowledged nothing yet
        // to this engine.
        let recovered = match standby {
            Some(_) => 0,
            None => u64::MAX,
        };
        let (wal_dir, snapshot_dir) = (config.dir.join("wal"), config.dir.join("snapshots"));
        create_dir_durably(&wal_dir).map_err(WalError::Io)?;
        create_dir_durably(&snapshot_dir).map_err(WalError::Io)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(config.dir.join("LOCK"))
            .map_err(WalError::Io)?;
        lock.try_lock().map_err(|_| DurableError::Locked)?;
        // A follower's directory opens as a leader's only to complete a
        // promotion, and then no longer as a follower's.
        let promoting = match (&following, Marker::read(&config.dir)?) {
            (
                None,
                Some(Marker {
                    promoting: Some(intent),
                    ..
                }),
            ) => Some(intent),
            (None, Some(_)) => return Err(DurableError::FollowerDirectory),
            (
                Some(_),
                Some(Marker {
                    promoting: Some(_), ..
                }),
            ) => return Err(DurableError::PromotionPending),
            (Some(following), Some(marker)) => {
                following
                    .designated
                    .store(marker.standby, Ordering::Release);
                None
            }
            // Durable before anything is applied, so a follower's directory
            // is never mistaken for a leader's.
            (Some(_), None) => {
                Marker::default().write(&config.dir)?;
                None
            }
            (None, None) => None,
        };
        // Taken only once the directory lock is held, so a held `OWNER`
        // always belongs to the directory's owner, never to an opener that
        // is about to fail on `LOCK`. A promotion in the gap between the two
        // sees no `OWNER` and refuses, which fails closed.
        let owner = Wal::hold_owner(&wal_dir)?;

        create_dir_durably(&config.dir.join("keys")).map_err(WalError::Io)?;
        let keyring = Keyring::open(&config.dir.join("keys"), config.keys.clone())
            .map_err(DurableError::Keys)?;
        // Every granted namespace has its key before anything is restored or
        // written: sealing a logged change then never has to mint (and
        // possibly fail) after the index changed. One that cannot get a key
        // opens sealed, alone, and its stored data is carried.
        for namespace in keyring.granted() {
            if keyring.check(&namespace).is_ok()
                && let Err(sealed) = keyring.current(&namespace)
            {
                keyring
                    .seal_namespace(&namespace, &sealed.0)
                    .map_err(DurableError::Keys)?;
            }
        }
        let engine = Engine::new(quotas);
        let newest = snapshot::newest(&snapshot_dir)?;
        let highest_snapshot = newest.as_ref().map_or(0, |(lsn, _)| *lsn);
        // When the newest snapshot was taken, so the time trigger carries on
        // across restarts instead of starting over.
        let snapshot_at_ms = newest
            .as_ref()
            .and_then(|(_, Found::V1(path) | Found::V2(path))| {
                fs::metadata(path).ok()?.modified().ok()
            })
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| {
                i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
            });
        let mut loaded = None;
        let mut fences = Fences::default();
        // Event ids below this are unknown: history the store did not keep.
        let mut events_floor = None;
        let (base_lsn, rebuilt) = match newest.map(|(_, found)| load_snapshot(&keyring, found)) {
            Some(Ok(snapshot)) => {
                let lsn = snapshot.lsn;
                events_floor = snapshot.events_floor;
                loaded = Some(snapshot);
                (lsn, false)
            }
            damaged_or_missing => {
                let why = match damaged_or_missing {
                    Some(Err(error)) => Some(error.to_string()),
                    _ => None,
                };
                let rebuilt = Self::rebuild_if_needed(
                    &engine,
                    &mut fences,
                    &keyring,
                    &wal_dir,
                    rebuild,
                    why,
                )?;
                (0, rebuilt)
            }
        };
        // A rebuilt state is published above every existing snapshot, so a
        // damaged one is superseded rather than chosen again.
        let floor = if rebuilt {
            highest_snapshot + 1
        } else {
            base_lsn
        };
        let (mut wal, records) = Wal::open(
            &wal_dir,
            floor,
            config.segment_bytes,
            config.fsync,
            !rebuilt,
        )?;
        if let Some(intent) = &promoting {
            finish_promotion(&mut wal, intent)?;
            Marker::remove(&config.dir)?;
        }
        if rebuilt {
            // Every event before the rebuild is gone; new writes take LSNs
            // past every discarded record, so every id before them is.
            events_floor = Some((wal.last_lsn(), u32::MAX));
        }
        // Records the snapshot already holds are skipped; the rest replay in
        // order with the same newer-wins rule as live writes. The first one
        // must follow the snapshot directly, or writes in between are lost.
        if !rebuilt
            && let Some(first) = records.iter().find(|record| record.lsn > base_lsn)
            && first.lsn != base_lsn + 1
        {
            return Err(DurableError::Wal(WalError::Corrupt(format!(
                "log resumes at {}, after snapshot {base_lsn}",
                first.lsn
            ))));
        }
        // Every namespace the log shows to be unreadable is sealed before
        // anything of it is restored.
        for record in records.iter().filter(|record| record.lsn > base_lsn) {
            if let Entry::Sealed {
                namespace, dek_id, ..
            } = &record.entry
            {
                seal_if_unreadable(&keyring, namespace.as_str(), dek_id)?;
            }
        }
        let mut carried = HashMap::new();
        // Replay raises the events it raised before, with the same ids,
        // kept within the retention as it goes.
        let mut events = HashMap::new();
        let retained = config.events_retained;
        if let Some(mut loaded) = loaded {
            loaded.carry_sealed(&keyring)?;
            restore_all(&engine, loaded.entities)?;
            for (namespace, (space, mut recent)) in loaded.spaces {
                fences.insert(Namespace::stored(namespace.clone()), space);
                // The retention may have been lowered since the snapshot.
                recent.trim(retained, recovered);
                events.insert(Namespace::stored(namespace), recent);
            }
            for (lsn, entry) in loaded.tail {
                let raised = apply_entry(&engine, &mut fences, &keyring, lsn, entry)?;
                keep(&mut events, raised, retained, recovered);
            }
            carried = loaded.carried;
        }
        let durable_lsn = wal.last_lsn();
        let epoch = wal.epoch();
        let lineage = wal.lineage().to_vec();
        let mut replayed = 0;
        for record in records {
            if record.lsn <= base_lsn {
                continue;
            }
            let namespace = record.entry.namespace().as_str();
            // A sealed namespace's records are carried as written.
            if keyring.check(namespace).is_err() {
                carried
                    .entry(namespace.to_string())
                    .or_insert_with(|| Part {
                        namespace: namespace.to_string(),
                        ..Part::default()
                    })
                    .tail
                    .push(record.payload);
                continue;
            }
            let raised = apply_entry(&engine, &mut fences, &keyring, record.lsn, record.entry)?;
            keep(&mut events, raised, retained, recovered);
            replayed += 1;
        }

        // A follower takes no keys, so a sealed namespace it recovered (from
        // a seeded snapshot or its log) would be silently missing: refuse it,
        // as a sealed record arriving by shipping does.
        if following.is_some()
            && let Some(namespace) = carried.keys().min()
        {
            return Err(ReplicaError::Sealed(namespace.clone()).into());
        }
        let durable = Self {
            engine,
            // Replayed records still count toward the next snapshot.
            writer: Mutex::new(Writer {
                fences,
                carried,
                wal,
                since_snapshot: replayed,
                snapshot_at_ms,
                snapshot_lsn: base_lsn,
            }),
            events: Mutex::new(events),
            published: tokio::sync::watch::Sender::new(0),
            durable: tokio::sync::watch::Sender::new(durable_lsn),
            following,
            sync: standby.map(|standby| SyncState {
                standby,
                epoch,
                opened: durable_lsn,
                acked: Mutex::new(Acked::default()),
                advanced: Condvar::new(),
                acked_lsn: tokio::sync::watch::Sender::new(0),
                origin: Instant::now(),
            }),
            lineage: Mutex::new(lineage),
            events_floor,
            quotas,
            config,
            keyring,
            failed: AtomicBool::new(false),
            metrics: Metrics::default(),
            _lock: lock,
            _owner: owner,
        };
        // Entities that expired while the engine was down release their
        // quota now, through the log like any other removal. A follower's
        // removals come from its leader's log. One that waits for a standby
        // has none yet; its periodic sweep catches up once it has.
        if durable.follower().is_none() && durable.sync.is_none() {
            durable.sweep_expired(now_ms)?;
        }
        if rebuilt {
            // Pin the re-synced state so the next recovery does not need it.
            durable.snapshot(now_ms)?;
        }
        Ok(durable)
    }

    /// Count an acknowledgement from the follower `node_id`: it holds this
    /// log through `lsn`, synced, and follows `epoch`, and it echoes `stamp`,
    /// the newest [`Self::stamp`] it was shipped (0: none). Only the sync standby's
    /// counts, only at this leader's epoch, and never past this log's last
    /// durable LSN; acknowledgements are cumulative, so an older one changes
    /// nothing but the lease. The lease runs from when the stamp was taken,
    /// not from when the acknowledgement arrived: one delayed in transit
    /// cannot keep this leader serving past a promotion of its standby,
    /// which waits from when it let the acknowledgement out. An unstamped
    /// acknowledgement, from a standby of a release before promotion, renews
    /// it from receipt, as that release did ([`Standby::unstamped`]), but
    /// only until the first stamped one: from then on, for this engine's
    /// life, unstamped ones are refused ([`Standby::refused_unstamped`]),
    /// and the lease is the newest stamp's alone. Returns whether it
    /// counted.
    pub fn acknowledge(&self, node_id: &str, lsn: u64, epoch: u64, stamp: u64) -> bool {
        self.count_acknowledgement(None, node_id, lsn, epoch, stamp)
    }

    /// Open a sync stream for the follower `node_id` and return its session
    /// when it is this leader's standby: every older stream of it is
    /// superseded, and what still arrives on one is not counted.
    pub fn sync_session(&self, node_id: &str) -> Option<u64> {
        let sync = self
            .sync
            .as_ref()
            .filter(|_| self.is_sync_standby(node_id))?;
        let mut acked = sync.acked.lock().ok()?;
        acked.session += 1;
        acked.held = 0;
        Some(acked.session)
    }

    /// Whether the standby on the sync stream `session`, resumed after
    /// `resumed`, holds every write this leader or one before it on this log
    /// acknowledged: all the log held when this engine opened, and all
    /// acknowledged to it since, by whichever disk had the standby's node id.
    /// Only then is it named the standby ([`Self::designate`]). It stays so
    /// for the stream's life, as a later write is acknowledged only once this
    /// stream acknowledged it.
    pub fn caught_up(&self, session: u64, resumed: u64) -> bool {
        self.sync.as_ref().is_some_and(|sync| {
            sync.acked.lock().is_ok_and(|acked| {
                acked.session == session && acked.held.max(resumed) >= sync.opened.max(acked.lsn)
            })
        })
    }

    /// Whether `session` is still the standby's current sync stream.
    pub fn session_current(&self, session: u64) -> bool {
        self.sync
            .as_ref()
            .and_then(|sync| sync.acked.lock().ok())
            .is_some_and(|acked| acked.session == session)
    }

    /// [`Self::acknowledge`] arriving on the sync stream `session`; not
    /// counted once a newer stream of the standby opened.
    pub fn acknowledge_on(
        &self,
        session: u64,
        node_id: &str,
        lsn: u64,
        epoch: u64,
        stamp: u64,
    ) -> bool {
        self.count_acknowledgement(Some(session), node_id, lsn, epoch, stamp)
    }

    fn count_acknowledgement(
        &self,
        session: Option<u64>,
        node_id: &str,
        lsn: u64,
        epoch: u64,
        stamp: u64,
    ) -> bool {
        let Some(sync) = &self.sync else {
            return false;
        };
        if node_id != sync.standby.node_id || epoch != sync.epoch || lsn > *self.durable.borrow() {
            return false;
        }
        let Ok(mut acked) = sync.acked.lock() else {
            return false;
        };
        if session.is_some_and(|session| session != acked.session) {
            return false;
        }
        let now = Instant::now();
        match stamp {
            // A standby process from before stamps, after one that stamps:
            // a stale acknowledgement, never counted.
            0 if acked.stamp > 0 => {
                acked.refused_unstamped += 1;
                return false;
            }
            // A standby from before promotion, which cannot be promoted
            // while it sends none: the lease renews from receipt.
            0 => {
                acked.unstamped = true;
                acked.at = Some(acked.at.map_or(now, |at| at.max(now)));
            }
            stamp => {
                acked.unstamped = false;
                if stamp > acked.stamp {
                    acked.stamp = stamp;
                    // A stamp from the future was never sent; it counts as
                    // sent now. Assigned, not raised: no renewal from a
                    // receipt outlasts the first stamp.
                    acked.at = Some((sync.origin + Duration::from_micros(stamp - 1)).min(now));
                }
            }
        }
        acked.held = acked.held.max(lsn);
        if lsn <= acked.lsn {
            return true;
        }
        acked.lsn = lsn;
        drop(acked);
        sync.advanced.notify_all();
        // Monotonic: two acknowledgements racing past the mutex must not
        // publish in reverse and leave async waiters behind the horizon.
        sync.acked_lsn.send_if_modified(|published| {
            let advanced = lsn > *published;
            if advanced {
                *published = lsn;
            }
            advanced
        });
        // Events up to the new LSN may now be served, and records up to it
        // shipped to the other followers.
        self.published
            .send_modify(|count| *count = count.wrapping_add(1));
        self.durable.send_modify(|_| {});
        true
    }

    /// The follower state, while this engine follows (not once promoted).
    fn follower(&self) -> Option<&Following> {
        self.following
            .as_ref()
            .filter(|following| !following.promoted.load(Ordering::Acquire))
    }

    /// The follower state, to apply what the leader ships: refused on a
    /// leader, and once promoted.
    fn applying(&self) -> Result<&Following, DurableError> {
        match &self.following {
            None => Err(DurableError::ReadOnly),
            Some(following) if following.promoted.load(Ordering::Acquire) => {
                Err(DurableError::Promoted)
            }
            Some(following) => Ok(following),
        }
    }

    /// The log's lineage: where each epoch started, oldest first.
    pub fn lineage(&self) -> Vec<EpochStart> {
        self.lineage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Refuse a follower whose `lineage` through `after`, its applied LSN,
    /// is not this log's: it must be a prefix of this lineage that holds
    /// every epoch start before `after`. With the last record's fingerprint
    /// ([`Self::shipping`]), this proves the follower's history is this
    /// log's: within one epoch start, one node wrote the log.
    pub fn check_lineage(&self, after: u64, lineage: &[EpochStart]) -> Result<(), DurableError> {
        let ours = self.lineage();
        let shared = ours.get(..lineage.len()) == Some(lineage);
        let rest = ours.get(lineage.len()..).unwrap_or_default();
        match shared
            && lineage.iter().all(|start| start.start_lsn <= after)
            && rest.iter().all(|start| start.start_lsn >= after)
        {
            true => Ok(()),
            false => Err(ReplicaError::Lineage(after).into()),
        }
    }

    /// Whether this is the node id of this leader's sync standby.
    pub fn is_sync_standby(&self, node_id: &str) -> bool {
        self.sync
            .as_ref()
            .is_some_and(|sync| sync.standby.node_id == node_id)
    }

    /// This leader's clock, for a shipped batch to carry and its
    /// acknowledgement to echo: the lease runs from it. One more than the
    /// microseconds since it opened, so it is never 0, which is no stamp. 0
    /// without a sync standby.
    pub fn stamp(&self) -> u64 {
        self.sync.as_ref().map_or(0, |sync| {
            u64::try_from(sync.origin.elapsed().as_micros())
                .unwrap_or(u64::MAX - 1)
                .saturating_add(1)
        })
    }

    /// Where the sync standby stands; `None` without one.
    pub fn standby(&self) -> Option<Standby> {
        let sync = self.sync.as_ref()?;
        let acked = sync.acked.lock().ok()?;
        Some(Standby {
            acked_lsn: acked.lsn,
            lease_held: lease_held(&acked, sync.standby.lease),
            unstamped: acked.unstamped,
            refused_unstamped: acked.refused_unstamped,
        })
    }

    /// The last LSN the sync standby acknowledged; every LSN without one.
    fn acked_horizon(&self) -> Result<u64, DurableError> {
        match &self.sync {
            None => Ok(u64::MAX),
            Some(sync) => Ok(sync.acked.lock().map_err(|_| DurableError::Failed)?.lsn),
        }
    }

    /// Refuse reads and writes while the sync standby's lease is lapsed.
    fn check_lease(&self) -> Result<(), DurableError> {
        let Some(sync) = &self.sync else {
            return Ok(());
        };
        let acked = sync.acked.lock().map_err(|_| DurableError::Failed)?;
        match lease_held(&acked, sync.standby.lease) {
            true => Ok(()),
            false => Err(DurableError::NoStandby),
        }
    }

    /// Run `work`, its writes to this engine not waiting for the sync
    /// standby: they log and return, and the [`Pending`] result carries the
    /// LSN to wait for with [`Self::acknowledged`]. For async hosts, which run
    /// the work on a blocking thread and wait without holding one, so waits
    /// never crowd out the shipping that produces the acknowledgements.
    pub fn deferring<T>(&self, work: impl FnOnce(&Self) -> T) -> Pending<T> {
        /// Restores the enclosing scope, also when `work` panics.
        struct Restore(Option<(usize, u64)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                DEFERRED.set(self.0);
            }
        }
        let _restore = Restore(DEFERRED.replace(Some((self.id(), 0))));
        let value = work(self);
        let lsn = DEFERRED.get().map_or(0, |(_, lsn)| lsn);
        Pending { value, lsn }
    }

    /// The value of `pending` once the sync standby acknowledged its writes,
    /// waiting at most the standby's timeout: past it,
    /// [`DurableError::Unacknowledged`] (the outcome is unknown). At once
    /// without a standby.
    pub async fn acknowledged<T>(&self, pending: Pending<T>) -> Result<T, DurableError> {
        let Some(sync) = &self.sync else {
            return Ok(pending.value);
        };
        let mut acked = sync.acked_lsn.subscribe();
        let lsn = pending.lsn;
        match tokio::time::timeout(sync.standby.timeout, acked.wait_for(|acked| *acked >= lsn))
            .await
        {
            Ok(Ok(_)) => Ok(pending.value),
            // The sender lives as long as the engine.
            Ok(Err(_)) => Err(DurableError::Failed),
            Err(_) => Err(DurableError::Unacknowledged(lsn)),
        }
    }

    /// Identifies this engine to [`Self::deferring`].
    fn id(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    /// Record `lsn` for the enclosing [`Self::deferring`] of this engine, if
    /// any; returns whether one took it.
    fn defer(&self, lsn: u64) -> bool {
        match DEFERRED.get() {
            Some((id, deferred)) if id == self.id() => {
                DEFERRED.set(Some((id, deferred.max(lsn))));
                true
            }
            _ => false,
        }
    }

    /// Wait until the sync standby acknowledged `lsn`, for at most its
    /// timeout, blocking this thread. Called with the writer lock released,
    /// so every write waiting is released by the one acknowledgement that
    /// covers it.
    fn await_standby(&self, lsn: u64) -> Result<(), DurableError> {
        let Some(sync) = &self.sync else {
            return Ok(());
        };
        let acked = sync.acked.lock().map_err(|_| DurableError::Failed)?;
        let (acked, _) = sync
            .advanced
            .wait_timeout_while(acked, sync.standby.timeout, |acked| acked.lsn < lsn)
            .map_err(|_| DurableError::Failed)?;
        match acked.lsn >= lsn {
            true => Ok(()),
            false => Err(DurableError::Unacknowledged(lsn)),
        }
    }

    /// Raise the epoch of the data directory `dir` and return it. An engine
    /// that has it open, in this process or another, is fenced: its next
    /// write is refused, and it stays failed. The next open, once that
    /// engine is gone, takes the new epoch. A write that passed its fence
    /// check finishes, index change and log append both, before the raise,
    /// so the next open sees it. An owner of a release without
    /// epochs cannot be fenced: [`DurableError::LegacyOwner`].
    pub fn promote(dir: &std::path::Path) -> Result<u64, DurableError> {
        let wal_dir = dir.join("wal");
        create_dir_durably(&wal_dir).map_err(WalError::Io)?;
        Ok(Wal::promote(&wal_dir, &dir.join("LOCK"))?)
    }

    /// No snapshot to load: the WAL alone suffices only if it still starts
    /// at the first record. Otherwise the rebuild source re-syncs.
    fn rebuild_if_needed(
        engine: &Engine,
        fences: &mut Fences,
        keyring: &Keyring,
        wal_dir: &std::path::Path,
        rebuild: Option<&dyn RebuildSource>,
        damaged: Option<String>,
    ) -> Result<bool, DurableError> {
        let first = fs::read_dir(wal_dir)
            .map_err(WalError::Io)?
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                entry
                    .path()
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| stem.parse::<u64>().ok())
            })
            .min();
        let complete_log = first.is_none_or(|first| first <= 1);
        if damaged.is_none() && complete_log {
            return Ok(false);
        }
        let Some(source) = rebuild else {
            return Err(DurableError::NeedsRebuild(
                damaged.unwrap_or_else(|| "the snapshot is missing".into()),
            ));
        };
        // The rebuilt snapshot replaces everything; a sealed namespace's
        // data could not be stored in it and would be lost.
        let sealed = keyring.sealed();
        if !sealed.is_empty() {
            return Err(DurableError::NeedsRebuild(format!(
                "namespaces {sealed:?} are sealed; restore their keys before a rebuild"
            )));
        }
        let entities = source.entities().map_err(DurableError::NeedsRebuild)?;
        for (ns, fence) in source.fences().map_err(DurableError::NeedsRebuild)? {
            fences.space_mut(&ns).put(fence);
        }
        // Memberships are derived from where entities are now, without
        // events: those were raised before the loss. Dwell timers restart
        // at each entity's last observation.
        for (ns, entity) in &entities {
            fences.upserted(ns, entity, 0);
        }
        restore_all(engine, entities)?;
        Ok(true)
    }

    /// Reads go to the live index; writes only through this engine, so
    /// every change is logged.
    /// The entity, if it is live and `readable` may see it (`None`: no
    /// label filter).
    pub fn get(
        &self,
        ns: &Namespace,
        collection: &str,
        id: &str,
        readable: Option<&Labels>,
        now_ms: i64,
    ) -> Result<Option<Entity>, DurableError> {
        self.open_namespace(ns)?;
        Ok(self
            .engine
            .get(ns, collection, id, now_ms)?
            .filter(|entity| visible(&entity.labels, readable)))
    }

    /// The collections of `ns`, in name order.
    pub fn collections(&self, ns: &Namespace) -> Result<Vec<String>, DurableError> {
        self.open_namespace(ns)?;
        Ok(self.engine.collections(ns)?)
    }

    /// Visit the live entities of `collection` in `window` that `readable`
    /// may see; see [`Engine::visit_region`].
    pub fn visit_region(
        &self,
        ns: &Namespace,
        collection: &str,
        window: [f64; 4],
        readable: Option<&Labels>,
        now_ms: i64,
        visit: &mut dyn FnMut(&Entity) -> bool,
    ) -> Result<bool, DurableError> {
        self.open_namespace(ns)?;
        Ok(self
            .engine
            .visit_region(ns, collection, window, readable, now_ms, visit)?)
    }

    /// The epoch this engine writes at.
    pub fn epoch(&self) -> Result<u64, DurableError> {
        let writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        Ok(writer.wal.epoch())
    }

    /// The LSN the last logged write took.
    pub fn last_lsn(&self) -> Result<u64, DurableError> {
        let writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        Ok(writer.wal.last_lsn())
    }

    /// Entities counted against `ns`'s quota.
    pub fn entity_count(&self, ns: &Namespace) -> Result<usize, DurableError> {
        self.open_namespace(ns)?;
        Ok(self.engine.entity_count(ns)?)
    }

    /// Refuse a sealed namespace, and every read while the sync standby's
    /// lease is lapsed.
    fn open_namespace(&self, ns: &Namespace) -> Result<(), DurableError> {
        self.check_lease()?;
        self.keyring
            .check(ns.as_str())
            .map_err(|sealed| DurableError::Sealed(sealed.0))
    }

    pub fn query(
        &self,
        ns: &Namespace,
        request: &crate::query::QueryRequest,
        now_ms: i64,
    ) -> Result<crate::query::QueryPage, DurableError> {
        self.open_namespace(ns)?;
        let started = std::time::Instant::now();
        let page = self.engine.query(ns, request, now_ms)?;
        self.metrics.queried(started.elapsed());
        Ok(page)
    }

    pub fn upsert(
        &self,
        ns: &Namespace,
        entity: Entity,
        now_ms: i64,
    ) -> Result<Upsert, DurableError> {
        Ok(self
            .upsert_batch(ns, vec![entity], now_ms)?
            .into_iter()
            .next()
            .unwrap_or(Ok(Upsert::Stale))?)
    }

    /// Apply a batch and make every applied write durable with one sync.
    /// Each entry reports its own outcome; refused entries are not logged.
    pub fn upsert_batch(
        &self,
        ns: &Namespace,
        entities: Vec<Entity>,
        now_ms: i64,
    ) -> Result<Vec<Result<Upsert, IndexError>>, DurableError> {
        // Checked before anything is applied: a record recovery would refuse
        // must never be acknowledged.
        if entities
            .iter()
            .any(|entity| !crate::wal::fits(&Op::Upsert(ns.clone(), entity.clone())))
        {
            return Err(DurableError::TooLarge);
        }
        self.write(Some(ns), now_ms, |engine, _, ops| {
            entities
                .into_iter()
                .map(|entity| {
                    let logged = entity.clone();
                    let outcome = engine.upsert(ns, entity, now_ms);
                    if matches!(outcome, Ok(Upsert::Inserted | Upsert::Updated)) {
                        ops.push(Op::Upsert(ns.clone(), logged));
                    }
                    outcome
                })
                .collect()
        })
    }

    pub fn delete(
        &self,
        ns: &Namespace,
        collection: &str,
        id: &str,
        now_ms: i64,
    ) -> Result<bool, DurableError> {
        self.write(Some(ns), now_ms, |engine, _, ops| {
            let removed = engine.delete(ns, collection, id);
            if matches!(removed, Ok(true)) {
                ops.push(Op::Delete {
                    namespace: ns.clone(),
                    collection: collection.into(),
                    id: id.into(),
                });
            }
            removed
        })?
        .map_err(DurableError::Index)
    }

    /// Run `change` under the writer lock, then log and sync what it
    /// applied. A logging failure poisons the engine: the index is ahead of
    /// the log, so further writes are refused until a reopen recovers.
    /// `ns`, the namespace written, must be open and have its key before
    /// anything changes; sealing state only changes under this lock. With a
    /// sync standby, the result waits, outside the lock, until the standby
    /// acknowledged the log through this write: even one that logged
    /// nothing answers from state the standby must hold. Inside
    /// [`Self::deferring`] the wait is left to [`Self::acknowledged`].
    fn write<T>(
        &self,
        ns: Option<&Namespace>,
        now_ms: i64,
        change: impl FnOnce(&Engine, &Fences, &mut Vec<Op>) -> T,
    ) -> Result<T, DurableError> {
        if self.follower().is_some() {
            return Err(DurableError::ReadOnly);
        }
        self.check_lease()?;
        let (result, last) = self.write_locked(ns, now_ms, change)?;
        if !self.defer(last) {
            self.await_standby(last)?;
        }
        Ok(result)
    }

    /// [`Self::write`] under the writer lock; also returns the last LSN.
    fn write_locked<T>(
        &self,
        ns: Option<&Namespace>,
        now_ms: i64,
        change: impl FnOnce(&Engine, &Fences, &mut Vec<Op>) -> T,
    ) -> Result<(T, u64), DurableError> {
        let mut writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        // Under the lock: a writer that waited behind a failed append must
        // not log after the damaged frame.
        if self.failed.load(Ordering::Acquire) {
            return Err(DurableError::Failed);
        }
        // Every write, even one that logs nothing, is refused once fenced.
        // The fence is held from the check through the index change and the
        // append, so a promotion cannot land between them and leave the
        // index ahead of the log.
        if let Err(error) = writer.wal.hold_fence() {
            self.failed.store(true, Ordering::Release);
            return Err(error.into());
        }
        let applied = self.apply_and_log(&mut writer, ns, change);
        if let Err(error) = writer.wal.release_fence() {
            self.failed.store(true, Ordering::Release);
            return Err(error.into());
        }
        let result = applied?;
        self.snapshot_if_due(&mut writer, now_ms)?;
        Ok((result, writer.wal.last_lsn()))
    }

    /// Snapshot when enough records were logged, or enough time passed,
    /// since the last one.
    fn snapshot_if_due(&self, writer: &mut Writer, now_ms: i64) -> Result<(), DurableError> {
        if writer.since_snapshot >= self.config.snapshot_every_records
            || (writer.since_snapshot > 0
                && now_ms - writer.snapshot_at_ms >= self.config.snapshot_every_ms)
        {
            self.snapshot_locked(writer, now_ms)?;
        }
        Ok(())
    }

    /// The fenced part of [`Self::write`]: `change` applied to the index,
    /// and what it applied logged and synced.
    fn apply_and_log<T>(
        &self,
        writer: &mut Writer,
        ns: Option<&Namespace>,
        change: impl FnOnce(&Engine, &Fences, &mut Vec<Op>) -> T,
    ) -> Result<T, DurableError> {
        if let Some(ns) = ns {
            self.keyring
                .current(ns.as_str())
                .map_err(|sealed| DurableError::Sealed(sealed.0))?;
        }
        let mut ops = Vec::new();
        let result = change(&self.engine, &writer.fences, &mut ops);
        if !ops.is_empty() {
            let mut seal = |lsn: u64, op: &Op, plain: &[u8]| {
                let ns = op.namespace();
                let Some((id, dek)) = self.keyring.current(ns.as_str()).map_err(|s| s.0)? else {
                    return Ok(None);
                };
                let aad = crate::wal::sealed_aad(lsn, ns.as_str(), id.as_str());
                keys::seal(&dek, &aad, plain).map(|body| Some((id.as_str().to_string(), body)))
            };
            let last = match writer.wal.append(&ops, &mut seal) {
                Ok(last) => last,
                Err(error) => {
                    self.failed.store(true, Ordering::Release);
                    return Err(error.into());
                }
            };
            self.durable.send_replace(last);
            writer.since_snapshot += ops.len() as u64;
            self.metrics.wrote(
                ops.iter()
                    .filter(|op| matches!(op, Op::Upsert(..) | Op::Delete { .. }))
                    .count(),
            );
            // Fences change, and raise events, only once the write is
            // durable, in log order, as replay will do it again.
            let first = last + 1 - ops.len() as u64;
            let mut raised: Raised = Vec::new();
            for (lsn, op) in (first..).zip(&ops) {
                raised.extend(apply_fences(&mut writer.fences, op, lsn));
            }
            self.publish(raised)?;
        }
        Ok(result)
    }

    /// Remove expired entities, releasing their quota. Each removal is
    /// logged as a delete, so replay keeps it in order with later writes (a
    /// later, older observation of the same key is then admitted again).
    pub fn sweep_expired(&self, now_ms: i64) -> Result<usize, DurableError> {
        self.write(None, now_ms, |engine, _, ops| {
            let removed = engine.take_expired(now_ms)?;
            let count = removed.len();
            ops.extend(
                removed
                    .into_iter()
                    .map(|(namespace, collection, id)| Op::Delete {
                        namespace,
                        collection,
                        id,
                    }),
            );
            Ok(count)
        })?
    }

    /// Write a snapshot now and drop the WAL it covers.
    pub fn snapshot(&self, now_ms: i64) -> Result<u64, DurableError> {
        let mut writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        // After a failed append the index is ahead of the log; a snapshot
        // would certify changes that never reached it.
        if self.failed.load(Ordering::Acquire) {
            return Err(DurableError::Failed);
        }
        self.snapshot_locked(&mut writer, now_ms)
    }

    fn snapshot_locked(&self, writer: &mut Writer, now_ms: i64) -> Result<u64, DurableError> {
        let lsn = writer.wal.last_lsn();
        // With a sync standby, the log it has not acknowledged stays, so it
        // can still be shipped: a snapshot never drops a record the standby
        // may lack, whatever triggered it.
        let retain_after = self.acked_horizon()?;
        let mut by_namespace: HashMap<Namespace, Vec<(Namespace, Entity)>> = HashMap::new();
        for (ns, entity) in self.engine.export()? {
            by_namespace
                .entry(ns.clone())
                .or_default()
                .push((ns, entity));
        }
        let mut parts: Vec<Part> = writer.carried.values().cloned().collect();
        let mut namespaces: Vec<Namespace> = by_namespace.keys().cloned().collect();
        // A copy, so readers are not held up by the snapshot's disk work.
        // Events only change under the writer lock, which this holds. Those
        // kept past the retention until acknowledged (see `publish`) are
        // dropped here once they are.
        let events = {
            let mut events = self.events.lock().map_err(|_| DurableError::Failed)?;
            for recent in events.values_mut() {
                recent.trim(self.config.events_retained, retain_after);
            }
            events.clone()
        };
        let mut with_state: Vec<Namespace> = writer
            .fences
            .iter()
            .filter(|(_, space)| !space.is_empty())
            .map(|(ns, _)| ns.clone())
            .chain(
                events
                    .iter()
                    .filter(|(_, recent)| !recent.is_empty())
                    .map(|(ns, _)| ns.clone()),
            )
            .collect();
        with_state.sort();
        with_state.dedup();
        namespaces.extend(
            with_state
                .iter()
                .filter(|ns| !by_namespace.contains_key(*ns))
                .cloned(),
        );
        for ns in namespaces {
            let key = self
                .keyring
                .current(ns.as_str())
                .map_err(|sealed| DurableError::Sealed(sealed.0))?;
            let store =
                |bytes: Vec<u8>, aad: Aad| stored_file(key.as_ref(), ns.as_str(), lsn, bytes, aad);
            let file = match by_namespace.get(&ns) {
                Some(entities) => Some(store(
                    snapshot::encode_arrow(lsn, entities)?,
                    snapshot::sealed_aad,
                )?),
                None => None,
            };
            let fences = match with_state.binary_search(&ns) {
                Ok(_) => Some(store(
                    encode_state(
                        writer.fences.space(&ns).unwrap_or(&Space::default()),
                        events.get(&ns).unwrap_or(&Recent::default()),
                    ),
                    snapshot::fences_aad,
                )?),
                Err(_) => None,
            };
            parts.push(Part {
                namespace: ns.as_str().to_string(),
                file,
                fences_with_events: fences.is_some(),
                fences,
                tail: Vec::new(),
            });
        }
        let published = snapshot::write_set(
            &self.config.dir.join("snapshots"),
            lsn,
            &parts,
            self.events_floor,
        )?;
        // Only after the snapshot is durable may the log it covers go. A
        // failure here leaves the segment layout unknown, so writes stop.
        if let Err(error) = writer
            .wal
            .rotate()
            .and_then(|()| writer.wal.drop_through(lsn.min(retain_after)))
        {
            self.failed.store(true, Ordering::Release);
            return Err(error.into());
        }
        // Everything is now sealed under the current keys (an emptied
        // namespace holds nothing at all), so older keys are no longer
        // needed. A set kept from before (no write since) may still use them.
        if published {
            for (namespace, id) in self.keyring.current_ids() {
                self.keyring
                    .retire_older(&namespace, &id)
                    .map_err(DurableError::Keys)?;
            }
        }
        writer.since_snapshot = 0;
        writer.snapshot_at_ms = now_ms;
        writer.snapshot_lsn = lsn;
        Ok(lsn)
    }

    /// Check every open namespace's keys with the provider again. A
    /// namespace whose key was revoked or whose grant expired is sealed: its
    /// entities leave memory, sealed one last time under the key it had,
    /// and are carried unread until a restart finds the key again. Returns
    /// the namespaces sealed now.
    pub fn refresh_keys(&self) -> Result<Vec<String>, DurableError> {
        let mut writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        if self.failed.load(Ordering::Acquire) {
            return Err(DurableError::Failed);
        }
        let lsn = writer.wal.last_lsn();
        let mut sealed = Vec::new();
        for (namespace, last) in self.keyring.refresh() {
            // The namespace is sealed already; its data must reach the
            // carried parts, or the next snapshot would drop it with the log.
            // On failure writes and snapshots stop until a reopen recovers it
            // from disk.
            let ns = Namespace::stored(namespace.clone());
            let space = writer.fences.take(&ns).unwrap_or_default();
            let recent = match self.events.lock() {
                Ok(mut events) => events.remove(&ns).unwrap_or_default(),
                Err(_) => {
                    self.failed.store(true, Ordering::Release);
                    return Err(DurableError::Failed);
                }
            };
            match self.carry(&namespace, space, recent, last, lsn) {
                Ok(Some(part)) => {
                    writer.carried.insert(namespace.clone(), part);
                }
                Ok(None) => {}
                Err(error) => {
                    self.failed.store(true, Ordering::Release);
                    return Err(error);
                }
            }
            sealed.push(namespace);
        }
        // Wake subscribers, so those of a sealed namespace end now.
        if !sealed.is_empty() {
            self.published
                .send_modify(|count| *count = count.wrapping_add(1));
        }
        Ok(sealed)
    }

    /// Take `namespace` out of the index and, with its fences and recent
    /// events, seal it under `last`, its final key, as a part to carry.
    /// `None` when it held nothing.
    fn carry(
        &self,
        namespace: &str,
        space: Space,
        recent: Recent,
        last: Option<(KeyId, Dek)>,
        lsn: u64,
    ) -> Result<Option<Part>, DurableError> {
        let ns = Namespace::stored(namespace.to_string());
        let entities: Vec<(Namespace, Entity)> = self
            .engine
            .drop_namespace(&ns)?
            .into_iter()
            .map(|entity| (ns.clone(), entity))
            .collect();
        let state = !(space.is_empty() && recent.is_empty());
        if entities.is_empty() && !state {
            return Ok(None);
        }
        let Some(key) = last else {
            return Err(DurableError::Keys(format!(
                "{namespace}: no key to carry it under"
            )));
        };
        let store = |bytes: Vec<u8>, aad: Aad| stored_file(Some(&key), namespace, lsn, bytes, aad);
        Ok(Some(Part {
            namespace: namespace.to_string(),
            fences_with_events: state,
            file: match entities.is_empty() {
                true => None,
                false => Some(store(
                    snapshot::encode_arrow(lsn, &entities)?,
                    snapshot::sealed_aad,
                )?),
            },
            fences: match state {
                true => Some(store(encode_state(&space, &recent), snapshot::fences_aad)?),
                false => None,
            },
            tail: Vec::new(),
        }))
    }

    /// Keep `raised` for readers, oldest dropped past the retention.
    fn publish(&self, raised: Raised) -> Result<(), DurableError> {
        if raised.is_empty() {
            return Ok(());
        }
        self.metrics.raised(raised.len());
        let mut events = self.events.lock().map_err(|_| DurableError::Failed)?;
        // Events past the acknowledged LSN are not servable yet, so they are
        // not dropped yet either.
        let horizon = self.acked_horizon()?;
        keep(&mut events, raised, self.config.events_retained, horizon);
        drop(events);
        self.published
            .send_modify(|count| *count = count.wrapping_add(1));
        Ok(())
    }

    /// Fence events of `ns` after `after` (from the oldest kept when
    /// `None`), of the given fences (all when empty), oldest first, at most
    /// `limit`, and the id read through. A reader whose `after` is older
    /// than the newest dropped event, or than history the store kept, gets
    /// [`DurableError::Expired`]: it has missed events. On a leader, a reader
    /// past this log's last LSN gets [`DurableError::ResumeAhead`]. With a
    /// sync standby, only events of writes the standby acknowledged are read.
    pub fn events(
        &self,
        ns: &Namespace,
        after: Option<EventId>,
        fences: &[String],
        readable: Option<&Labels>,
        limit: usize,
    ) -> Result<EventPage, DurableError> {
        self.open_namespace(ns)?;
        let floor = self.events_floor.unwrap_or((0, 0));
        if let Some(after) = after
            && after < floor
        {
            return Err(DurableError::Expired(Expired { dropped: floor }));
        }
        // A follower may be behind the reader; a leader holds everything.
        let last = *self.durable.borrow();
        if self.follower().is_none()
            && let Some((lsn, _)) = after
            && lsn > last
        {
            return Err(DurableError::ResumeAhead { after: lsn, last });
        }
        let horizon = self.acked_horizon()?;
        let events = self.events.lock().map_err(|_| DurableError::Failed)?;
        let mut page = match events.get(ns) {
            Some(recent) => recent
                .after(after, fences, readable, limit, horizon)
                .map_err(DurableError::Expired)?,
            None => EventPage {
                events: Vec::new(),
                through: after.unwrap_or((0, 0)),
            },
        };
        // A reader that started from the oldest kept resumes past the floor.
        page.through = page.through.max(floor);
        // A resume point handed out never passes the acknowledged LSN (the
        // floor or the newest dropped event may), unless it is the reader's
        // own: past it lies history the standby may not hold.
        if self.sync.is_some() {
            let cap = (horizon, u32::MAX).max(after.unwrap_or((0, 0)));
            page.through = page.through.min(cap);
        }
        Ok(page)
    }

    /// Changes whenever events are published; a subscriber marks it seen,
    /// reads [`Self::events`], and waits on it when there were none.
    pub fn watch_events(&self) -> tokio::sync::watch::Receiver<u64> {
        self.published.subscribe()
    }

    /// Add or replace a fence; true when it replaced one.
    pub fn put_fence(
        &self,
        ns: &Namespace,
        fence: Fence,
        now_ms: i64,
    ) -> Result<bool, DurableError> {
        fence.validate(&self.quotas)?;
        let id = fence.id.clone();
        let op = Op::FencePut(ns.clone(), fence);
        if !crate::wal::fits(&op) {
            return Err(DurableError::TooLarge);
        }
        self.write(Some(ns), now_ms, |_, fences, ops| {
            let existing = fences
                .space(ns)
                .is_some_and(|space| space.get(&id).is_some());
            let count = fences.space(ns).map_or(0, Space::len);
            if !existing && count >= self.quotas.max_fences {
                return Err(IndexError::FenceQuota {
                    limit: self.quotas.max_fences,
                });
            }
            ops.push(op);
            Ok(existing)
        })?
        .map_err(DurableError::Index)
    }

    /// Remove a fence; true when it existed. Its members raise no exits.
    pub fn delete_fence(
        &self,
        ns: &Namespace,
        id: &str,
        now_ms: i64,
    ) -> Result<bool, DurableError> {
        self.write(Some(ns), now_ms, |_, fences, ops| {
            let existing = fences
                .space(ns)
                .is_some_and(|space| space.get(id).is_some());
            if existing {
                ops.push(Op::FenceDelete {
                    namespace: ns.clone(),
                    id: id.to_string(),
                });
            }
            existing
        })
    }

    /// The fence, if `readable` may see it.
    pub fn get_fence(
        &self,
        ns: &Namespace,
        id: &str,
        readable: Option<&Labels>,
    ) -> Result<Option<Fence>, DurableError> {
        self.open_namespace(ns)?;
        let writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        Ok(writer
            .fences
            .space(ns)
            .and_then(|space| space.get(id))
            .filter(|fence| visible(&fence.labels, readable))
            .cloned())
    }

    /// Fences of `ns` after the id `after` that `readable` may see, in id
    /// order, at most `limit`.
    pub fn list_fences(
        &self,
        ns: &Namespace,
        after: Option<&str>,
        readable: Option<&Labels>,
        limit: usize,
    ) -> Result<Vec<Fence>, DurableError> {
        self.open_namespace(ns)?;
        let writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        Ok(writer
            .fences
            .space(ns)
            .map(|space| {
                space
                    .list()
                    .filter(|fence| after.is_none_or(|after| fence.id.as_str() > after))
                    .filter(|fence| visible(&fence.labels, readable))
                    .take(limit)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Start a new current key for `ns`. New writes use it at once; the
    /// next snapshot re-seals older data under it and retires the old key.
    pub fn rotate_key(&self, ns: &Namespace) -> Result<(), DurableError> {
        if self.follower().is_some() {
            return Err(DurableError::ReadOnly);
        }
        let mut writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        if self.failed.load(Ordering::Acquire) {
            return Err(DurableError::Failed);
        }
        // A fenced owner mints no keys: the rotation runs under the fence.
        let rotated = writer
            .wal
            .under_fence(|| self.keyring.rotate(ns.as_str()))
            .inspect_err(|error| {
                if matches!(error, WalError::Fenced { .. }) {
                    self.failed.store(true, Ordering::Release);
                }
            })?;
        rotated
            .map(|_| ())
            .map_err(|sealed| DurableError::Sealed(sealed.0))
    }

    /// A read position for a follower that applied through `after`.
    ///
    /// With `last`, the follower's fingerprint of its record at `after`,
    /// that record is checked against this log's first:
    /// [`ReplicaError::Diverged`] when it differs, [`ReplicaError::Gone`]
    /// when this log no longer holds it. Without, nothing is checked; a
    /// follower sends none only before its first record, or when seeded
    /// from a snapshot copy.
    pub fn shipping(
        &self,
        after: u64,
        last: Option<Fingerprint>,
    ) -> Result<Shipping, DurableError> {
        let through = *self.durable.borrow();
        if after > through {
            return Err(ReplicaError::Ahead {
                applied: after,
                leader: through,
            }
            .into());
        }
        let wal = self.config.dir.join("wal");
        let shipping = |tail| Shipping {
            tail,
            acknowledged: false,
        };
        let Some(last) = last.filter(|_| after > 0) else {
            return Ok(shipping(Tail::new(&wal, after)));
        };
        // Read through the durable horizon, not just `after`: a follower may
        // have stopped inside one of this log's batches (shipping splits
        // them), and the rest of the batch is shipped from this tail.
        let mut tail = Tail::new(&wal, after - 1);
        match fingerprint_at(&mut tail, after, through)? {
            Some(held) if held == last => Ok(shipping(tail)),
            Some(_) => Err(ReplicaError::Diverged(after).into()),
            None => Err(ReplicaError::Gone(after - 1).into()),
        }
    }

    /// The fingerprint of this engine's logged record at `lsn`, `None` when
    /// its log no longer holds it (or never did: a snapshot seeded it).
    pub fn fingerprint(&self, lsn: u64) -> Result<Option<Fingerprint>, DurableError> {
        if lsn == 0 {
            return Ok(None);
        }
        let through = *self.durable.borrow();
        fingerprint_at(
            &mut Tail::new(&self.config.dir.join("wal"), lsn - 1),
            lsn,
            through,
        )
    }

    /// The next committed records for the follower reading at `from`,
    /// about `budget` bytes, never past the last durable LSN (or the
    /// acknowledged one, see [`Shipping::acknowledged_only`]); none when it
    /// has everything. A follower whose next record is gone, or that is
    /// ahead of this log, gets [`DurableError::Replica`].
    pub fn ship(&self, from: &mut Shipping, budget: usize) -> Result<Shipped, DurableError> {
        let stamp = self.stamp();
        let durable = *self.durable.borrow();
        let after = from.tail.after();
        if after > durable {
            return Err(ReplicaError::Ahead {
                applied: after,
                leader: durable,
            }
            .into());
        }
        let through = match from.acknowledged {
            true => durable.min(self.acked_horizon()?),
            false => durable,
        };
        let (epoch, records) = from
            .tail
            .next(through, budget)
            .map_err(|error| match error {
                TailError::Gone(lsn) => DurableError::Replica(ReplicaError::Gone(lsn)),
                TailError::Wal(error) => error.into(),
            })?;
        Ok(Shipped {
            epoch,
            records: records.into_iter().map(|record| record.payload).collect(),
            leader_lsn: through,
            lineage: self.lineage(),
            stamp,
        })
    }

    /// Changes whenever the last durable LSN does; a shipping leader waits
    /// on it.
    pub fn watch_durable(&self) -> tokio::sync::watch::Receiver<u64> {
        self.durable.subscribe()
    }

    /// Apply records the leader shipped: log them in this follower's
    /// directory as they were logged there, then apply them as replay does,
    /// raising the same events with the same ids. Records already applied
    /// are skipped, so a resent batch changes nothing. Returns the applied
    /// LSN. A gap, an epoch going back, a sealed or damaged record, or a
    /// failure to log stops the follower for good (fail closed).
    pub fn apply_shipped(&self, shipped: Shipped, now_ms: i64) -> Result<u64, DurableError> {
        let following = self.applying()?;
        following
            .leader_lsn
            .fetch_max(shipped.leader_lsn, Ordering::AcqRel);
        let mut writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        // Under the writer lock, which a promotion takes after it began: it
        // applies nothing after.
        if promoting(following)? {
            return Err(DurableError::Promoted);
        }
        if self.failed.load(Ordering::Acquire) {
            return Err(DurableError::Failed);
        }
        self.apply_locked(&mut writer, shipped, now_ms)
            .map_err(|error| self.stop(following, error))
    }

    /// Stop this follower for good (fail closed) for `error`, and return
    /// it; it keeps serving reads of what it applied.
    pub fn stop_following(&self, error: ReplicaError) -> DurableError {
        self.end_following(error.into())
    }

    /// Record `error` as why this follower stopped, unless a reason is
    /// already recorded, and fail it; every terminal exit of following goes
    /// through here so health never reports a follower that cannot apply.
    pub fn end_following(&self, error: DurableError) -> DurableError {
        match &self.following {
            Some(following) => self.stop(following, error),
            None => error,
        }
    }

    fn stop(&self, following: &Following, error: DurableError) -> DurableError {
        // Following ends for a promotion without failing anything; any other
        // reason, also during a promotion, fails it as always. Once promoted,
        // what the old following reports no longer concerns this leader.
        if matches!(error, DurableError::Promoted) || following.promoted.load(Ordering::Acquire) {
            return error;
        }
        if !matches!(error, DurableError::Replica(_)) {
            following.lost.store(true, Ordering::Release);
        }
        self.failed.store(true, Ordering::Release);
        if let Ok(mut stopped) = following.stopped.lock() {
            stopped.get_or_insert_with(|| error.to_string());
        }
        error
    }

    fn apply_locked(
        &self,
        writer: &mut Writer,
        shipped: Shipped,
        now_ms: i64,
    ) -> Result<u64, DurableError> {
        let applied = writer.wal.last_lsn();
        let mut records = Vec::new();
        for payload in shipped.records {
            let (lsn, entry) = crate::wal::decode_payload(&payload)
                .map_err(|error| ReplicaError::Damaged(error.to_string()))?;
            let next = records.last().map_or(applied, |record: &Record| record.lsn) + 1;
            if lsn < next {
                continue;
            }
            if lsn > next {
                return Err(ReplicaError::Gap {
                    applied: next - 1,
                    next: lsn,
                }
                .into());
            }
            if let Entry::Sealed { namespace, .. } = &entry {
                return Err(ReplicaError::Sealed(namespace.as_str().to_string()).into());
            }
            records.push(Record {
                lsn,
                entry,
                payload,
            });
        }
        if records.is_empty() {
            return Ok(applied);
        }
        let seen = writer.wal.epoch();
        if shipped.epoch < seen {
            return Err(ReplicaError::EpochBack {
                seen,
                shipped: shipped.epoch,
            }
            .into());
        }
        // Recorded before any record of the new epoch, as on the leader.
        self.follow_epoch(writer, shipped.epoch, &shipped.lineage)?;
        // Logged before the index changes: on a failure the log is ahead,
        // and a reopen replays it.
        let last = writer.wal.append_shipped(&records)?;
        writer.since_snapshot += records.len() as u64;
        let mut raised = Vec::new();
        let mut wrote = 0;
        for record in records {
            if let Entry::Op(Op::Upsert(..) | Op::Delete { .. }) = &record.entry {
                wrote += 1;
            }
            raised.extend(apply_entry(
                &self.engine,
                &mut writer.fences,
                &self.keyring,
                record.lsn,
                record.entry,
            )?);
        }
        self.metrics.wrote(wrote);
        self.publish(raised)?;
        self.durable.send_replace(last);
        self.snapshot_if_due(writer, now_ms)?;
        Ok(last)
    }

    /// Take `epoch`, the leader's, as a sync standby hears it in a heartbeat
    /// once it holds everything shipped, so it acknowledges at the leader's
    /// epoch even before a record of it arrives; with it, the leader's
    /// epoch starts from its `lineage`. An epoch starting past this
    /// follower's last record is left until the records up to its start
    /// arrive, which take it then. A leader at an older epoch than this
    /// follower's is refused, and the follower stops (fail closed): an old
    /// leader never gets an acknowledgement from it.
    pub fn follow_leader_epoch(
        &self,
        epoch: u64,
        lineage: &[EpochStart],
    ) -> Result<(), DurableError> {
        let following = self.applying()?;
        let mut writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        if promoting(following)? {
            return Err(DurableError::Promoted);
        }
        if self.failed.load(Ordering::Acquire) {
            return Err(DurableError::Failed);
        }
        let (seen, last) = (writer.wal.epoch(), writer.wal.last_lsn());
        // An epoch that starts past what this follower holds (a leader that
        // ships it only what its standby acknowledged, behind the promotion
        // point) is taken later, with the records before its start.
        let ahead = lineage
            .iter()
            .any(|start| start.epoch > seen && start.epoch <= epoch && start.start_lsn > last);
        let followed = match epoch < seen {
            true => Err(ReplicaError::EpochBack {
                seen,
                shipped: epoch,
            }
            .into()),
            false if ahead => Ok(()),
            false => self.follow_epoch(&mut writer, epoch, lineage),
        };
        followed.map_err(|error| self.stop(following, error))
    }

    /// Take `epoch`, when past this follower's, with the starts of the epochs
    /// up to it from the leader's `lineage` (none for epochs the leader has no
    /// start of). A start past what this follower holds is not its history,
    /// and neither is the epoch it is at when the leader's started elsewhere.
    fn follow_epoch(
        &self,
        writer: &mut Writer,
        epoch: u64,
        lineage: &[EpochStart],
    ) -> Result<(), DurableError> {
        let (seen, last) = (writer.wal.epoch(), writer.wal.last_lsn());
        if epoch < seen {
            return Ok(());
        }
        if epoch == seen {
            // The epoch this follower is at must have started where the
            // leader's did: two nodes promoted to one epoch are two histories.
            // A leader without a lineage (an earlier release) is not checked.
            let start =
                |lineage: &[EpochStart]| lineage.iter().find(|start| start.epoch == seen).cloned();
            if seen > 0 && !lineage.is_empty() && start(lineage) != start(writer.wal.lineage()) {
                return Err(ReplicaError::Lineage(last).into());
            }
            return Ok(());
        }
        let starts: Vec<EpochStart> = lineage
            .iter()
            .filter(|start| start.epoch > seen && start.epoch <= epoch)
            .cloned()
            .collect();
        if let Some(ahead) = starts.iter().find(|start| start.start_lsn > last) {
            return Err(ReplicaError::Lineage(ahead.start_lsn).into());
        }
        writer.wal.follow_epoch(epoch, starts)?;
        self.set_lineage(writer.wal.lineage());
        Ok(())
    }

    fn set_lineage(&self, lineage: &[EpochStart]) {
        let mut held = self
            .lineage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *held = lineage.to_vec();
    }

    /// Record whether this follower's leader names it its sync standby, which
    /// it does once the follower caught up ([`Self::caught_up`]),
    /// durably in `FOLLOWER`, so a promotion without force knows it. Only a
    /// change is written.
    pub fn designate(&self, standby: bool) -> Result<(), DurableError> {
        let following = self.applying()?;
        if following.designated.load(Ordering::Acquire) == standby {
            return Ok(());
        }
        // Under the writer lock, as a promotion writes the file under it.
        let _writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        if promoting(following)? {
            return Err(DurableError::Promoted);
        }
        Marker {
            standby,
            promoting: None,
        }
        .write(&self.config.dir)?;
        following.designated.store(standby, Ordering::Release);
        Ok(())
    }

    /// Whether this follower may let out an acknowledgement of what it
    /// applied, noting when: not once a promotion began, which so knows the
    /// last acknowledgement its old leader can have counted.
    pub fn may_acknowledge(&self, stamped: bool) -> bool {
        let Some(following) = self.follower() else {
            return false;
        };
        let Ok(mut contact) = following.contact.lock() else {
            return false;
        };
        if contact.promoting {
            return false;
        }
        contact.acknowledged = Instant::now();
        contact.stamped |= stamped;
        true
    }

    /// Promote this follower to a leader in place, as the node `node_id`,
    /// and return its new epoch. Without `force`, only the leader's sync
    /// standby is promoted, once it caught up and was named
    /// ([`Self::designate`]): it holds every acknowledged write. Forcing
    /// another follower is for a leader and standby known to be gone; it
    /// loses what the standby had that this follower lacks.
    ///
    /// It stops following, so no acknowledgement leaves after, and waits
    /// until `lease` (the old leader's, with a margin for clock rates, see
    /// [`promotion_wait`]) passed since its last one, or since it opened when
    /// it sent none since, so the old leader serves nothing once this one
    /// takes writes. Under the writer
    /// lock it then writes the intent into `FOLLOWER`, raises the epoch past
    /// the highest it followed with a start of its own in the lineage (a new
    /// segment begins with the promotion frame), and removes `FOLLOWER`. The
    /// next write takes the LSN after the applied one, so event ids go on
    /// without a gap. A crash in between is completed by the next open as a
    /// leader ([`Self::open`]); [`Self::open_follower`] refuses the
    /// directory. Asked again, it returns the same epoch, also after a
    /// restart as a leader. Blocks for the wait.
    pub fn promote_follower(
        &self,
        node_id: &str,
        force: bool,
        lease: Duration,
    ) -> Result<u64, DurableError> {
        if node_id.is_empty() || node_id.chars().any(char::is_control) {
            return Err(DurableError::NotPromotable(
                "a promotion needs this node's id (EZU_NODE_ID) to record in the lineage".into(),
            ));
        }
        let Some(following) = &self.following else {
            let writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
            return match writer.wal.lineage().last() {
                // This node's own promotion, asked again after a restart.
                Some(start) if start.node_id == node_id && start.epoch == writer.wal.epoch() => {
                    Ok(start.epoch)
                }
                _ => Err(DurableError::NotPromotable(
                    "this node is not a follower".into(),
                )),
            };
        };
        if following.promoted.load(Ordering::Acquire) {
            return self.epoch();
        }
        if !force && !following.designated.load(Ordering::Acquire) {
            return Err(DurableError::NotPromotable(
                "this follower is not its leader's sync standby, or has not caught up with it \
                 yet; force it only once the leader and its standby are gone"
                    .into(),
            ));
        }
        self.refuse_failed(following)?;
        let acknowledged = {
            let mut contact = following.contact.lock().map_err(|_| DurableError::Failed)?;
            // An acknowledgement from this node's process before, unstamped,
            // could still renew the old leader's lease from its receipt;
            // after a stamped one from this process, the leader counts none.
            if !force && !contact.stamped {
                return Err(DurableError::NotPromotable(
                    "this standby has not acknowledged its leader with a lease stamp since it \
                     started; wait until it follows a leader of this release; force it only once \
                     the leader and its standby are gone"
                        .into(),
                ));
            }
            contact.promoting = true;
            contact.acknowledged
        };
        let until = acknowledged + promotion_wait(lease);
        std::thread::sleep(until.saturating_duration_since(Instant::now()));
        let mut writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        if following.promoted.load(Ordering::Acquire) {
            return Ok(writer.wal.epoch());
        }
        // A failure while this waited (an apply under way when it began) is
        // not hidden by the promotion.
        self.refuse_failed(following)?;
        let intent = EpochStart {
            epoch: writer.wal.epoch() + 1,
            start_lsn: writer.wal.last_lsn(),
            node_id: node_id.to_string(),
        };
        let marker = Marker {
            standby: following.designated.load(Ordering::Acquire),
            promoting: Some(intent.clone()),
        };
        let promoted = marker
            .write(&self.config.dir)
            .and_then(|()| Ok(writer.wal.raise(intent.epoch, vec![intent.clone()])?))
            .and_then(|()| Marker::remove(&self.config.dir));
        if let Err(error) = promoted {
            // The intent may be on disk: a restart as a leader completes it.
            following.lost.store(true, Ordering::Release);
            self.failed.store(true, Ordering::Release);
            return Err(error);
        }
        self.set_lineage(writer.wal.lineage());
        following.connected.store(false, Ordering::Release);
        following.promoted.store(true, Ordering::Release);
        // Only a follower stopped by its leader's log gets here failed (see
        // `refuse_failed`): it holds a consistent log.
        self.failed.store(false, Ordering::Release);
        Ok(intent.epoch)
    }

    /// Refuse to promote a follower that failed other than by its leader's
    /// log refusing it (a gap, an epoch going back, a refusal): after a
    /// durability failure its index may be ahead of its log, and it needs a
    /// restart or a rebuild.
    fn refuse_failed(&self, following: &Following) -> Result<(), DurableError> {
        let refused_by_leader = !following.lost.load(Ordering::Acquire)
            && following
                .stopped
                .lock()
                .map_err(|_| DurableError::Failed)?
                .is_some();
        match self.failed() && !refused_by_leader {
            true => Err(DurableError::NotPromotable(
                "it failed (durability was lost); restart it, then promote".into(),
            )),
            false => Ok(()),
        }
    }

    /// Record whether a stream from the leader is open.
    pub fn set_connected(&self, connected: bool) {
        if let Some(following) = self.follower() {
            following.connected.store(connected, Ordering::Release);
        }
    }

    /// Where this follower stands; `None` on a leader, also once promoted.
    pub fn replication(&self) -> Option<Replication> {
        let following = self.follower()?;
        Some(Replication {
            leader_lsn: following.leader_lsn.load(Ordering::Acquire),
            applied_lsn: *self.durable.borrow(),
            connected: following.connected.load(Ordering::Acquire),
            stopped: following
                .stopped
                .lock()
                .map_or_else(|_| Some("poisoned".into()), |stopped| stopped.clone()),
        })
    }

    /// Bytes the WAL holds now.
    pub fn wal_bytes(&self) -> Result<u64, DurableError> {
        let writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
        Ok(writer.wal.size()?)
    }

    /// Whether the engine failed for good (durability lost or fenced), as
    /// opposed to waiting for its sync standby.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Whether the engine can still take writes: no durability failure
    /// since it opened, not fenced, which is found here without waiting
    /// for a write (and stays failed), and with a sync standby, its lease
    /// held. While a write is in flight, that write finds a fence instead;
    /// any other failure to check reports unhealthy. A follower is healthy
    /// while it can serve reads and go on applying: not stopped fail closed.
    pub fn healthy(&self) -> bool {
        if self.failed.load(Ordering::Acquire) || self.check_lease().is_err() {
            return false;
        }
        let mut writer = match self.writer.try_lock() {
            Ok(writer) => writer,
            Err(std::sync::TryLockError::WouldBlock) => return true,
            Err(std::sync::TryLockError::Poisoned(_)) => return false,
        };
        match writer.wal.check_fence() {
            Ok(()) => true,
            Err(WalError::Fenced { .. }) => {
                self.failed.store(true, Ordering::Release);
                false
            }
            Err(_) => false,
        }
    }

    /// Metrics in the Prometheus text format, aggregated over namespaces.
    pub fn render_metrics(&self, now_ms: i64) -> Result<String, DurableError> {
        let (wal_bytes, since_snapshot, snapshot_at_ms) = {
            let writer = self.writer.lock().map_err(|_| DurableError::Failed)?;
            (
                writer.wal.size()?,
                // Sealed namespaces' records count too: recovery reads them.
                writer.wal.last_lsn().saturating_sub(writer.snapshot_lsn),
                writer.snapshot_at_ms,
            )
        };
        Ok(self.metrics.render(&Gauges {
            entities: self.engine.total_entities()? as u64,
            wal_bytes,
            wal_records_since_snapshot: since_snapshot,
            snapshot_age_seconds: now_ms.saturating_sub(snapshot_at_ms).max(0) as f64 / 1000.0,
            sealed_namespaces: self.keyring.sealed().len() as u64,
            healthy: self.healthy(),
            replication: self.replication(),
            standby: self.standby(),
        }))
    }
}

/// Whether a promotion of this follower began.
fn promoting(following: &Following) -> Result<bool, DurableError> {
    Ok(following
        .contact
        .lock()
        .map_err(|_| DurableError::Failed)?
        .promoting)
}

/// Whether the standby acknowledged anything within `lease`.
fn lease_held(acked: &Acked, lease: Duration) -> bool {
    acked.at.is_some_and(|at| at.elapsed() < lease)
}

/// The fingerprint of the record at `lsn`, read with `tail` positioned
/// right before it and reading batches committed through `through`, or
/// `None` when the log does not hold it. The tail is left right after it.
fn fingerprint_at(
    tail: &mut Tail,
    lsn: u64,
    through: u64,
) -> Result<Option<Fingerprint>, DurableError> {
    match tail.next(through, 0) {
        Ok((epoch, records)) => {
            Ok(records
                .first()
                .filter(|record| record.lsn == lsn)
                .map(|record| Fingerprint {
                    crc32: crc32fast::hash(&record.payload),
                    epoch,
                }))
        }
        Err(TailError::Gone(_)) => Ok(None),
        Err(TailError::Wal(error)) => Err(error.into()),
    }
}

/// Fence events raised by writes, with their namespaces.
type Raised = Vec<(Namespace, FenceEvent)>;

/// Add `raised` to the kept events, dropping the oldest past `retained` per
/// namespace.
fn keep(events: &mut HashMap<Namespace, Recent>, raised: Raised, retained: usize, horizon: u64) {
    for (ns, event) in raised {
        events.entry(ns).or_default().push(event, retained, horizon);
    }
}

/// Authenticated data for one kind of sealed snapshot file.
type Aad = fn(u64, &str, &str) -> Vec<u8>;

/// `bytes` of `namespace` as a snapshot stores them: sealed under `key`, or
/// plaintext for a namespace without one.
fn stored_file(
    key: Option<&(KeyId, Dek)>,
    namespace: &str,
    lsn: u64,
    bytes: Vec<u8>,
    aad: Aad,
) -> Result<DataFile, DurableError> {
    let Some((id, dek)) = key else {
        return Ok(DataFile {
            sealed: None,
            bytes,
        });
    };
    Ok(DataFile {
        bytes: keys::seal(dek, &aad(lsn, namespace, id.as_str()), &bytes)
            .map_err(DurableError::Keys)?,
        sealed: Some(SealInfo {
            dek_id: id.as_str().to_string(),
            sealed_lsn: lsn,
        }),
    })
}

/// A loaded snapshot: entities and fences to restore, records carried in its
/// parts to apply after them, the parts of sealed namespaces as stored, and
/// every part as stored, to carry a namespace the log turns out to seal.
struct Loaded {
    lsn: u64,
    events_floor: Option<EventId>,
    entities: Vec<(Namespace, Entity)>,
    spaces: HashMap<String, (Space, Recent)>,
    tail: Vec<(u64, Entry)>,
    carried: HashMap<String, Part>,
    stored: HashMap<String, Part>,
}

impl Loaded {
    /// Move every namespace sealed since loading to the carried parts.
    fn carry_sealed(&mut self, keyring: &Keyring) -> Result<(), DurableError> {
        let mut sealed: HashMap<String, Vec<(Namespace, Entity)>> = HashMap::new();
        let entities = std::mem::take(&mut self.entities);
        for (ns, entity) in entities {
            if keyring.check(ns.as_str()).is_ok() {
                self.entities.push((ns, entity));
            } else {
                sealed
                    .entry(ns.as_str().to_string())
                    .or_default()
                    .push((ns, entity));
            }
        }
        self.tail
            .retain(|(_, entry)| keyring.check(entry.namespace().as_str()).is_ok());
        self.spaces
            .retain(|namespace, _| keyring.check(namespace).is_ok());
        for (namespace, part) in std::mem::take(&mut self.stored) {
            if keyring.check(&namespace).is_err() {
                self.carried.entry(namespace).or_insert(part);
            }
        }
        // Without a stored part (a version 1 snapshot) the data was
        // plaintext on disk already, and is carried as such.
        for (namespace, entities) in sealed {
            if !self.carried.contains_key(&namespace) {
                let bytes = snapshot::encode_arrow(self.lsn, &entities)?;
                self.carried.insert(
                    namespace.clone(),
                    Part {
                        namespace,
                        file: Some(DataFile {
                            sealed: None,
                            bytes,
                        }),
                        fences: None,
                        fences_with_events: false,
                        tail: Vec::new(),
                    },
                );
            }
        }
        Ok(())
    }
}

/// Seal `namespace` when sealed data of it names a key the keyring cannot
/// give, so one lost key isolates its namespace instead of failing the open.
fn seal_if_unreadable(
    keyring: &Keyring,
    namespace: &str,
    dek_id: &str,
) -> Result<(), DurableError> {
    if keyring.check(namespace).is_ok() && keyring.key(namespace, dek_id).is_err() {
        keyring
            .seal_namespace(namespace, &format!("its key {dek_id} is unavailable"))
            .map_err(DurableError::Keys)?;
    }
    Ok(())
}

/// Read the snapshot `found`, opening each namespace's data with its key.
/// Any unreadable part makes the whole snapshot damaged.
fn load_snapshot(keyring: &Keyring, found: Found) -> Result<Loaded, DurableError> {
    let damaged = |why: String| DurableError::Snapshot(SnapshotError(why));
    let set = match found {
        Found::V1(path) => {
            let (lsn, entities) = snapshot::read_v1(&path)?;
            let mut loaded = Loaded {
                lsn,
                // Version 1 kept no events.
                events_floor: Some((lsn, u32::MAX)),
                entities,
                spaces: HashMap::new(),
                tail: Vec::new(),
                carried: HashMap::new(),
                stored: HashMap::new(),
            };
            loaded.carry_sealed(keyring)?;
            return Ok(loaded);
        }
        Found::V2(dir) => snapshot::read_set(&dir)?,
    };
    let mut loaded = Loaded {
        lsn: set.lsn,
        events_floor: set.events_floor,
        entities: Vec::new(),
        spaces: HashMap::new(),
        tail: Vec::new(),
        carried: HashMap::new(),
        stored: HashMap::new(),
    };
    for part in set.parts {
        let mut tail = Vec::new();
        for payload in &part.tail {
            let (lsn, entry) =
                crate::wal::decode_payload(payload).map_err(|error| damaged(error.to_string()))?;
            if entry.namespace().as_str() != part.namespace {
                return Err(damaged(format!("{}: foreign record", part.namespace)));
            }
            if let Entry::Sealed { dek_id, .. } = &entry {
                seal_if_unreadable(keyring, &part.namespace, dek_id)?;
            }
            tail.push((lsn, entry));
        }
        for info in [&part.file, &part.fences]
            .into_iter()
            .flatten()
            .filter_map(|file| file.sealed.as_ref())
        {
            seal_if_unreadable(keyring, &part.namespace, &info.dek_id)?;
        }
        if keyring.check(&part.namespace).is_err() {
            loaded.carried.insert(part.namespace.clone(), part);
            continue;
        }
        // A file's plaintext, opened with its key when sealed.
        let open = |file: &DataFile, aad: Aad| match &file.sealed {
            None => Ok(file.bytes.clone()),
            Some(info) => {
                let dek = keyring
                    .key(&part.namespace, &info.dek_id)
                    .map_err(|sealed| damaged(sealed.0))?;
                let aad = aad(info.sealed_lsn, &part.namespace, &info.dek_id);
                keys::open(&dek, &aad, &file.bytes).map_err(damaged)
            }
        };
        if let Some(file) = &part.fences {
            let state = decode_state(&open(file, snapshot::fences_aad)?, part.fences_with_events)
                .map_err(|error| damaged(error.to_string()))?;
            loaded.spaces.insert(part.namespace.clone(), state);
        }
        if let Some(file) = &part.file {
            let entities = match &file.sealed {
                None => snapshot::plain_entities(file)?,
                Some(_) => snapshot::current_entities(open(file, snapshot::sealed_aad)?)?,
            };
            // A part holds only its own namespace.
            if entities.iter().any(|(ns, _)| ns.as_str() != part.namespace) {
                return Err(damaged(format!("{}: foreign entities", part.namespace)));
            }
            loaded.entities.extend(entities);
        }
        loaded.tail.extend(tail);
        loaded.stored.insert(part.namespace.clone(), part);
    }
    Ok(loaded)
}

/// Apply one logged entry, opening a sealed one with its namespace's key,
/// and return the fence events it raises.
fn apply_entry(
    engine: &Engine,
    fences: &mut Fences,
    keyring: &Keyring,
    lsn: u64,
    entry: Entry,
) -> Result<Raised, DurableError> {
    let op = match entry {
        Entry::Op(op) => op,
        Entry::Sealed {
            namespace,
            dek_id,
            body,
        } => {
            let corrupt = |why: String| {
                DurableError::Wal(WalError::Corrupt(format!(
                    "record {lsn} of {}: {why}",
                    namespace.as_str()
                )))
            };
            let dek = keyring
                .key(namespace.as_str(), &dek_id)
                .map_err(|sealed| corrupt(sealed.0))?;
            let aad = crate::wal::sealed_aad(lsn, namespace.as_str(), &dek_id);
            let plain = keys::open(&dek, &aad, &body).map_err(corrupt)?;
            match crate::wal::decode_payload(&plain).map_err(|error| corrupt(error.to_string()))? {
                (inner, Entry::Op(op))
                    if inner == lsn && op.namespace().as_str() == namespace.as_str() =>
                {
                    op
                }
                _ => return Err(corrupt("sealed record does not match its frame".into())),
            }
        }
    };
    match &op {
        Op::Upsert(ns, entity) => {
            engine.restore(ns, entity.clone())?;
        }
        Op::Delete {
            namespace,
            collection,
            id,
        } => {
            engine.delete(namespace, collection, id)?;
        }
        Op::FencePut(..) | Op::FenceDelete { .. } => {}
    }
    Ok(apply_fences(fences, &op, lsn))
}

/// Apply a logged write at `lsn` to the fences: a fence change, or the
/// events an entity write raises.
fn apply_fences(fences: &mut Fences, op: &Op, lsn: u64) -> Raised {
    let ns = op.namespace();
    let events = match op {
        Op::Upsert(ns, entity) => fences.upserted(ns, entity, lsn),
        Op::Delete {
            namespace,
            collection,
            id,
        } => fences.deleted(namespace, collection, id, lsn),
        Op::FencePut(ns, fence) => {
            fences.space_mut(ns).put(fence.clone());
            Vec::new()
        }
        Op::FenceDelete { namespace, id } => {
            fences.space_mut(namespace).remove(id);
            Vec::new()
        }
    };
    events
        .into_iter()
        .map(|event| (ns.clone(), event))
        .collect()
}

/// Load recovered entities per collection in one bulk pass each.
fn restore_all(engine: &Engine, entities: Vec<(Namespace, Entity)>) -> Result<(), DurableError> {
    let mut groups: HashMap<(Namespace, String), Vec<Entity>> = HashMap::new();
    for (ns, entity) in entities {
        groups
            .entry((ns, entity.collection.clone()))
            .or_default()
            .push(entity);
    }
    for ((ns, collection), entities) in groups {
        engine.bulk_restore(&ns, &collection, entities)?;
    }
    Ok(())
}

/// Create `dir` and any missing ancestors, syncing each new entry's parent so
/// a power cut cannot drop the directory and the log inside it.
fn create_dir_durably(dir: &std::path::Path) -> std::io::Result<()> {
    let mut missing = Vec::new();
    let mut at = Some(dir);
    while let Some(path) = at
        && !path.exists()
    {
        missing.push(path.to_path_buf());
        at = path.parent();
    }
    fs::create_dir_all(dir)?;
    for created in missing.iter().rev() {
        // A relative path's top component has the empty parent: the working
        // directory.
        let parent = match created.parent() {
            Some(parent) if parent.as_os_str().is_empty() => std::path::Path::new("."),
            Some(parent) => parent,
            None => continue,
        };
        crate::wal::sync_dir(parent)?;
    }
    Ok(())
}
