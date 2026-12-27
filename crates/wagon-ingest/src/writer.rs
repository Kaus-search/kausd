//! The single writer per index.
//!
//! SPEC non-negotiable 4: writes are events in an ordered log applied by one
//! writer, so no code path needs retry-on-conflict. This module is that writer.
//! It consumes an [`EventSource`] in offset order, routes each [`WriteOp`] to
//! exactly one of the three stores, and controls when the index commits.
//!
//! # Routing
//!
//! | `WriteOp`       | Store          | Touches the index? |
//! |-----------------|----------------|--------------------|
//! | `Index`         | index          | yes                |
//! | `Update`        | index          | yes                |
//! | `Delete`        | index, counters| yes                |
//! | `DeleteByQuery` | index, counters| yes                |
//! | `Counters`      | counters       | **no**             |
//! | `DocPut`        | doc store      | no                 |
//! | `DocDelete`     | doc store      | no                 |
//!
//! `Counters` not touching the index is SPEC non-negotiable 3 made mechanical:
//! the hot path neither writes a document nor marks the index dirty, so a burst
//! of likes cannot provoke a commit, let alone a reindex. `Delete` also drops
//! the document's counters, because otherwise a deleted id's counts would be
//! inherited by whatever is indexed under that id next.
//!
//! # Idempotence on replay — the part that matters
//!
//! Three of the operations above are **not** idempotent. `CounterOp::Incr`
//! double-counts if applied twice. `UpdateOp::Incr` does the same to a field.
//! `DocPut` with `if_version: Some(v)` succeeds the first time and then fails
//! with a version conflict, because the version has moved on. So the engine
//! cannot rely on "replaying is harmless"; it has to guarantee that an already
//! applied event is never applied again. It does that with two rules.
//!
//! **Rule 1 — the offset fence.** The writer holds `next_offset`: the offset of
//! the first event it has not applied. Every event with `offset < next_offset`
//! is dropped without touching any store, and `next_offset` only ever moves
//! forward. That makes the writer safe against an at-least-once source: a Kafka
//! rebalance, a reconnect, or a `seek` back to a committed offset that lagged
//! reality all redeliver events, and all of them are dropped. An event with
//! `offset > next_offset` is a *gap* — events are missing — and is refused
//! rather than applied, because silently skipping a lost event corrupts state
//! just as badly as applying one twice.
//!
//! **Rule 2 — the fence and the store state are made durable together, or not
//! at all.** The fence is only useful if, after a crash, it comes back matching
//! what the stores actually contain. Wagon achieves that by declaring that *the
//! only durable state is a snapshot*:
//!
//! * The live store directories (index, counters, doc store) are scratch. On
//!   boot they are **replaced wholesale** from the newest snapshot — see
//!   `wagon_snapshot::LocalSnapshotter::restore_latest` — so all three go back to
//!   one instant together, and the index cannot come back ahead of the counters
//!   just because Tantivy happened to commit more recently.
//! * The snapshot carries the [`Checkpoint`] recorded **under the apply gate**,
//!   so the offset in it is exactly the fence that matches those files.
//! * The writer resumes with `next_offset` set from that checkpoint and replays
//!   the WAL from there.
//!
//! The result: every event is applied exactly once to each store, across any
//! number of crashes and restarts, even though every individual store commits
//! on its own schedule. The cost is that an unsnapshotted suffix of the log is
//! replayed after a restart — which is correct, just work — and that this is
//! why the snapshot cadence exists.
//!
//! A fourth guarantee falls out of the same design: because replay always
//! starts from a state the events were originally applied to, `DocPut` CAS
//! checks see the same versions they saw the first time and produce the same
//! results, so document versions are reproducible rather than merely monotonic.
//!
//! # What happens when an event fails
//!
//! A rejected `DocPut` (version conflict) or a malformed document is a *client*
//! error that the writer discovers asynchronously. The fence advances anyway and
//! the error is counted in [`WriterStats::failed`] and returned to the caller of
//! [`Writer::apply`]. It must advance: leaving the fence parked on a poison
//! event would wedge the whole index, and retrying it would produce the same
//! failure forever. Because the failure is deterministic — same stores, same
//! state, same event — a replay reaches the same verdict, so the fence and the
//! stores stay in agreement.
//!
//! # What the log may throw away
//!
//! Only a published snapshot makes a prefix of the log disposable, because only
//! a snapshot is something to replay *from*. An index commit makes writes
//! visible but not recoverable — a restore replaces the index directory
//! wholesale — so the writer releases log at the snapshotted offset, never the
//! committed one. See [`Writer::release_log`].

use crate::source::EventSource;
use parking_lot::{Condvar, Mutex, MutexGuard};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wagon_core::event::{Checkpoint, UpdateOp};
use wagon_core::store::{CounterStore, DocStore};
use wagon_core::{
    DocId, Document, Epoch, LogOffset, Query, Result, Version, WagonError, WriteEvent, WriteOp,
};

/// Epoch milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The index operations the writer needs.
///
/// `wagon-index` exposes `WagonIndex` as a concrete type; this trait is the seam
/// that lets the writer and the snapshotter be tested without a Tantivy
/// directory, and lets a future index implementation be dropped in. Wrap the
/// real one with [`WagonIndexSink`].
pub trait IndexSink: Send + Sync {
    /// `if_version` is a compare-and-set precondition on the document-store
    /// record. A sink that owns no document store must reject it rather than
    /// ignore it: silently dropping a precondition turns a failed CAS into a
    /// successful overwrite.
    fn index_doc(&self, doc: &Document, if_version: Option<Version>) -> Result<()>;
    /// `if_version` is the same precondition as on `index_doc`, and carries
    /// the same obligation: a sink that cannot honour it must refuse.
    fn update_doc(
        &self,
        id: &DocId,
        ops: &[UpdateOp],
        upsert: Option<&Document>,
        if_version: Option<Version>,
    ) -> Result<()>;
    fn delete_doc(&self, id: &DocId, if_version: Option<Version>) -> Result<()>;

    /// Delete what `query` matches, and say which documents those were.
    ///
    /// `now_ms` is when the delete was asked for, not when this runs. A
    /// retention query says "older than a week", and the log is replayed at
    /// some later time, when more documents are.
    fn delete_by_query(&self, query: &Query, now_ms: i64) -> Result<Vec<DocId>>;
    /// Make everything written so far visible to new readers.
    fn commit(&self) -> Result<()>;
    /// Write the committed state into `dir`, for a snapshot. Implementations
    /// must commit first: a snapshot of uncommitted index state is a snapshot of
    /// the past, and it would disagree with the checkpoint recorded alongside it.
    fn persist(&self, dir: &Path) -> Result<()>;
}

/// Adapter from the trait above onto `wagon_index::WagonIndex`.
///
/// `dir` is the directory the index was opened on; `persist` copies it, which is
/// safe only after a commit because Tantivy's segment files are immutable once
/// written and `meta.json` is replaced atomically.
pub struct WagonIndexSink {
    index: Arc<wagon_index::WagonIndex>,
    dir: std::path::PathBuf,
}

impl WagonIndexSink {
    pub fn new(index: Arc<wagon_index::WagonIndex>, dir: impl Into<std::path::PathBuf>) -> Self {
        WagonIndexSink {
            index,
            dir: dir.into(),
        }
    }

    pub fn index(&self) -> &Arc<wagon_index::WagonIndex> {
        &self.index
    }
}

impl IndexSink for WagonIndexSink {
    fn index_doc(&self, doc: &Document, if_version: Option<Version>) -> Result<()> {
        if if_version.is_some() {
            return Err(WagonError::BadRequest(
                "this sink has no document store, so it cannot honour if_version".into(),
            ));
        }
        self.index.index_doc(doc)
    }

    fn update_doc(
        &self,
        id: &DocId,
        ops: &[UpdateOp],
        upsert: Option<&Document>,
        if_version: Option<Version>,
    ) -> Result<()> {
        if if_version.is_some() {
            return Err(WagonError::BadRequest(
                "this sink has no document store, so it cannot honour if_version".into(),
            ));
        }
        self.index.update_doc(id, ops, upsert)
    }

    fn delete_doc(&self, id: &DocId, if_version: Option<Version>) -> Result<()> {
        if if_version.is_some() {
            return Err(WagonError::BadRequest(
                "this sink has no document store, so it cannot honour if_version".into(),
            ));
        }
        self.index.delete_doc(id)
    }

    /// Compile the query against the index's own schema and field map, then hand
    /// it to Tantivy.
    ///
    /// Two things are deliberately absent from the compilation context, and both
    /// matter when a retention policy is written:
    ///
    /// * **No counters.** `counter(...)` inside a `script_filter` evaluates to
    ///   null. A delete that depended on a counter would not be reproducible on
    ///   replay anyway — counters move, the log does not — so the honest
    ///   behaviour is for it to match nothing rather than to match whatever the
    ///   counters happened to hold at replay time.
    /// * **No request params.** A `DeleteByQuery` event carries only the query;
    ///   there is no request behind it when it is replayed from the log.
    fn delete_by_query(&self, query: &Query, now_ms: i64) -> Result<Vec<DocId>> {
        // A reader sees committed documents only, and a document written just
        // before the delete is one the delete was meant for.
        self.index.wait_for_commit()?;
        let reader = self.index.reader();
        let ctx = wagon_query::QueryCtx::from_reader(&reader).with_now_ms(now_ms);
        let compiled = wagon_query::compile(query, &ctx)?;
        let ids = reader.matching_ids(compiled.as_ref())?;
        // By id, not by handing Tantivy the query to run again: the caller
        // drops these documents from the other stores, and has to drop the
        // same ones.
        for id in &ids {
            self.index.delete_doc(id)?;
        }
        Ok(ids)
    }

    fn commit(&self) -> Result<()> {
        self.index.commit()
    }

    fn persist(&self, dir: &Path) -> Result<()> {
        self.index.commit()?;
        std::fs::create_dir_all(dir)?;
        crate::fsutil::link_or_copy_dir_all(&self.dir, dir)
    }
}

/// Mutual exclusion between the writer applying events and anything that needs
/// the three stores to hold still — in practice, the snapshotter.
///
/// The gate owns the authoritative `next_offset`. That is not an accident of
/// layout: it is what makes a snapshot's checkpoint *provably* match the files
/// in it. A snapshotter that read the offset from somewhere else and then took a
/// lock could have an event applied in between, producing a snapshot whose
/// contents are newer than the offset it claims — and replay from that offset
/// would re-apply events, double-counting every `Incr` in the window.
pub struct ApplyGate {
    source: String,
    state: Mutex<GateState>,
}

struct GateState {
    next_offset: LogOffset,
    durable_next: LogOffset,
}

impl ApplyGate {
    pub fn new(source: impl Into<String>, next_offset: LogOffset) -> Self {
        ApplyGate {
            source: source.into(),
            state: Mutex::new(GateState {
                next_offset,
                // Resuming from a checkpoint means a snapshot covers everything
                // below `next_offset`; a cold start means nothing is durable
                // anywhere but the log itself.
                durable_next: next_offset,
            }),
        }
    }

    /// Block until no event is being applied, and keep it that way until the
    /// guard is dropped.
    pub fn lock(&self) -> ApplyGuard<'_> {
        ApplyGuard {
            source: &self.source,
            state: self.state.lock(),
        }
    }

    /// The name this source contributes to [`Checkpoint::offsets`].
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn next_offset(&self) -> LogOffset {
        self.state.lock().next_offset
    }

    /// First offset not covered by a published snapshot.
    ///
    /// This, not the committed offset, is what bounds log retention: a crash
    /// restores the newest snapshot and replays from *its* offset, so every
    /// record at or above this point is still needed. Committing the index does
    /// not make the log disposable, because an index commit is thrown away by
    /// the next restore.
    pub fn durable_next(&self) -> LogOffset {
        self.state.lock().durable_next
    }

    /// Record that a snapshot covering everything below `next` has been
    /// published. Monotonic: a stale call can never shrink the durable point.
    pub fn set_durable(&self, next: LogOffset) {
        let mut state = self.state.lock();
        if next > state.durable_next {
            state.durable_next = next;
        }
    }

    /// Checkpoint for the current instant. Prefer `lock().checkpoint()` when the
    /// caller also needs the stores to be still.
    pub fn checkpoint(&self) -> Checkpoint {
        self.lock().checkpoint()
    }
}

pub struct ApplyGuard<'a> {
    source: &'a str,
    state: MutexGuard<'a, GateState>,
}

impl ApplyGuard<'_> {
    pub fn next_offset(&self) -> LogOffset {
        self.state.next_offset
    }

    /// Move the fence past an applied event.
    pub fn set_next_offset(&mut self, offset: LogOffset) {
        self.state.next_offset = offset;
    }

    /// Reposition after a snapshot restore: the fence moves to the restored
    /// offset, and so does the durable point, because after a restore the
    /// snapshot that covers the log is exactly the one just restored.
    pub fn restore_to(&mut self, offset: LogOffset) {
        self.state.next_offset = offset;
        self.state.durable_next = offset;
    }

    /// First offset not covered by a published snapshot. See
    /// [`ApplyGate::durable_next`].
    pub fn durable_next(&self) -> LogOffset {
        self.state.durable_next
    }

    /// The checkpoint describing exactly the state this guard is holding still.
    pub fn checkpoint(&self) -> Checkpoint {
        let mut offsets = std::collections::BTreeMap::new();
        offsets.insert(self.source.to_string(), self.state.next_offset);
        Checkpoint {
            offsets,
            taken_at: now_ms(),
        }
    }
}

/// What the writer has applied, and what readers can see.
struct Visibility {
    state: Mutex<VisState>,
    changed: Condvar,
}

#[derive(Clone, Copy)]
struct VisState {
    /// First offset not yet applied to the stores.
    applied_next: LogOffset,
    /// First offset not yet made visible to index readers by a commit.
    committed_next: LogOffset,
}

impl Visibility {
    fn new(start: LogOffset) -> Self {
        Visibility {
            state: Mutex::new(VisState {
                applied_next: start,
                committed_next: start,
            }),
            changed: Condvar::new(),
        }
    }

    fn set_applied(&self, next: LogOffset) {
        let mut s = self.state.lock();
        if next > s.applied_next {
            s.applied_next = next;
            self.changed.notify_all();
        }
    }

    fn publish(&self, next: LogOffset) {
        let mut s = self.state.lock();
        if next > s.committed_next {
            s.committed_next = next;
            self.changed.notify_all();
        }
    }

    fn wait(&self, want_next: LogOffset, timeout: Duration, committed: bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut s = self.state.lock();
        loop {
            let have = if committed {
                s.committed_next
            } else {
                s.applied_next
            };
            if have >= want_next {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            self.changed.wait_for(&mut s, deadline - now);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriterStats {
    /// Events applied to a store.
    pub applied: u64,
    /// Events dropped by the offset fence as already applied.
    pub skipped: u64,
    /// Events for a different index, which this writer does not own.
    pub foreign: u64,
    /// Events written under a leadership that has since been superseded.
    ///
    /// Zero everywhere except for a stretch after a handover, and a number
    /// that keeps climbing means a deposed leader is still writing and has not
    /// noticed. Worth an alert: it is harmless to the data and nothing at all
    /// to the node that thinks it is in charge.
    pub fenced: u64,
    /// Events whose store operation returned an error.
    pub failed: u64,
    /// Index commits performed.
    pub commits: u64,
}

#[derive(Debug, Clone)]
pub struct WriterConfig {
    /// Only events whose `index` matches are applied.
    pub index_name: String,
    /// Checkpoint key for the log this writer consumes.
    pub source_name: String,
    /// From `IndexSchema::commit_interval_ms`. Readers see index writes after
    /// the next commit; counter and doc-store writes are visible immediately.
    pub commit_interval: Duration,
    /// Offset to resume at: `Checkpoint::offsets[source_name]` from the restored
    /// snapshot, or 0 for a cold start.
    pub resume_from: LogOffset,
}

impl Default for WriterConfig {
    fn default() -> Self {
        WriterConfig {
            index_name: String::new(),
            source_name: "wal".into(),
            commit_interval: Duration::from_millis(1000),
            resume_from: 0,
        }
    }
}

/// How the blocking [`Writer::run`] loop behaves.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub batch_size: usize,
    /// How long to sleep when the source is caught up.
    pub idle: Duration,
}

impl Default for RunConfig {
    fn default() -> Self {
        RunConfig {
            batch_size: 512,
            idle: Duration::from_millis(5),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Applied to a store for the first time.
    Applied(LogOffset),
    /// Below the offset fence: already applied, dropped.
    Skipped(LogOffset),
    /// Belongs to a different index.
    Foreign(LogOffset),
    /// Written under a leadership that has since been superseded.
    ///
    /// The event is in the log and cannot be taken out of it. It is simply not
    /// applied, by this node or any other, because they all read the same
    /// order and reach the same conclusion.
    Fenced(LogOffset),
}

/// The one writer for one index. See the module docs.
/// How much of the clock a commit may take.
///
/// A commit is due when the configured interval has passed *and* at least
/// this many times the smoothed commit cost has passed with it. One part
/// committing to four parts not committing bounds the commit's share of the
/// time at a fifth, and leaves the rest for ingestion. While commits stay
/// cheap next to the interval -- the ordinary case, and every case below a
/// few million documents -- the term is smaller than the interval and this
/// changes nothing.
const COMMIT_DUTY_DIVISOR: u32 = 4;

/// The most the rule may stretch the configured cadence.
///
/// Without a ceiling, one commit that was slow for reasons of its own -- a
/// loaded machine, a cold cache, a neighbour's fsync -- would push the next
/// one out proportionally, and a slow minute would become a slow hour. The
/// cap keeps the worst case a bounded multiple of what was configured, so
/// visibility stays predictable.
const COMMIT_DUTY_CEILING: u32 = 32;

/// Weight of a new sample in the smoothed commit cost, as a divisor: a
/// quarter. The rule should answer to how expensive commits *have become*,
/// not to whichever one happened last, so a single outlier moves the estimate
/// by a quarter of its excess rather than all of it.
const COMMIT_COST_SMOOTHING: u32 = 4;

/// Fold a fresh commit cost into the smoothed estimate.
fn smooth_commit_cost(previous: Duration, sample: Duration) -> Duration {
    if previous.is_zero() {
        return sample;
    }
    let keep = previous.saturating_mul(COMMIT_COST_SMOOTHING - 1) / COMMIT_COST_SMOOTHING;
    let add = sample / COMMIT_COST_SMOOTHING;
    keep.saturating_add(add)
}

/// The interval this writer is actually due on: its configured cadence, the
/// smoothed commit cost times [`COMMIT_DUTY_DIVISOR`], whichever is longer,
/// and never more than [`COMMIT_DUTY_CEILING`] times the cadence.
fn due_after(configured: Duration, smoothed_cost: Duration) -> Duration {
    let ceiling = configured.saturating_mul(COMMIT_DUTY_CEILING);
    configured
        .max(smoothed_cost.saturating_mul(COMMIT_DUTY_DIVISOR))
        .min(ceiling)
}

pub struct Writer {
    cfg: WriterConfig,
    index: Arc<dyn IndexSink>,
    counters: Arc<dyn CounterStore>,
    docs: Arc<dyn DocStore>,
    gate: Arc<ApplyGate>,
    vis: Arc<Visibility>,
    index_dirty: AtomicBool,
    /// Newest leadership seen in the log, which is what the fence compares to.
    max_epoch: Mutex<Epoch>,
    last_commit: Mutex<Instant>,
    /// How long the last commit took. The commit cadence is a floor, not a
    /// promise: a commit's cost grows with the index while the configured
    /// interval does not, and past some size a fixed cadence asks for more
    /// commits per second than the index can finish. Then ingestion gets
    /// whatever is left, which is close to nothing -- measured at forty
    /// million documents, where writes fell from 19,200 a second to about 66
    /// while the server committed four times a second on an otherwise idle
    /// machine. Holding the last cost lets the next due-check keep commits to
    /// a bounded share of the time. See docs/scale-testing.md.
    last_commit_cost: Mutex<Duration>,
    stats: Mutex<WriterStats>,
}

impl Writer {
    pub fn new(
        cfg: WriterConfig,
        index: Arc<dyn IndexSink>,
        counters: Arc<dyn CounterStore>,
        docs: Arc<dyn DocStore>,
    ) -> Self {
        let gate = Arc::new(ApplyGate::new(cfg.source_name.clone(), cfg.resume_from));
        Writer {
            index,
            counters,
            docs,
            vis: Arc::new(Visibility::new(cfg.resume_from)),
            gate,
            index_dirty: AtomicBool::new(false),
            max_epoch: Mutex::new(Epoch::none()),
            last_commit: Mutex::new(Instant::now()),
            last_commit_cost: Mutex::new(Duration::ZERO),
            stats: Mutex::new(WriterStats::default()),
            cfg,
        }
    }

    /// Share this writer's gate with the snapshotter, so snapshots are taken
    /// between events rather than in the middle of one.
    /// The checkpoint key this writer resumes against. A replica's is
    /// named for the node it follows, so it is also how to tell one apart
    /// from a writer consuming this node's own log.
    pub fn source_name(&self) -> &str {
        &self.cfg.source_name
    }

    pub fn gate(&self) -> Arc<ApplyGate> {
        Arc::clone(&self.gate)
    }

    /// The checkpoint to store alongside a snapshot. Taken under the gate.
    pub fn checkpoint(&self) -> Checkpoint {
        self.gate.checkpoint()
    }

    /// Offset of the first event not yet applied.
    pub fn next_offset(&self) -> LogOffset {
        self.gate.next_offset()
    }

    pub fn stats(&self) -> WriterStats {
        *self.stats.lock()
    }

    /// The newest leadership this writer has seen in the log, which is what
    /// the fence compares against.
    ///
    /// A caller that has just been handed [`ApplyOutcome::Fenced`] needs this
    /// to say *who* superseded it. The outcome cannot carry the epoch itself:
    /// it is `Copy` and an `Epoch` owns a `String`.
    pub fn current_epoch(&self) -> Epoch {
        self.max_epoch.lock().clone()
    }

    /// The index this writer owns. For a sharded index this is the shard's
    /// name, not the index's, because a shard is what has a writer.
    pub fn index_name(&self) -> &str {
        &self.cfg.index_name
    }

    /// Apply one event. Idempotent with respect to the offset fence: an event
    /// at or below the fence is dropped.
    pub fn apply(&self, event: &WriteEvent) -> Result<ApplyOutcome> {
        self.apply_inner(event, None)
    }

    /// Apply an event, treating any gap before it as records that belonged
    /// to other writers sharing this log.
    ///
    /// The shards of one index share a log, so a shard's own events are
    /// scattered through it. The obvious way to keep every shard's fence
    /// moving is to hand every event to every shard's writer and let each
    /// skip what is not its own -- which is what this did, and it cost a
    /// lock per shard per document: at sixteen shards, 44% of the indexing
    /// throughput went on fifteen writers each taking a mutex to say "not
    /// mine".
    ///
    /// So the caller now hands an event only to the writer that owns it,
    /// and tells the rest where the log got to once, at the end of the
    /// batch, with [`Writer::skip_to`]. This is the method that makes that
    /// safe: the owner's fence may legitimately be behind the event it is
    /// being given, because the offsets in between were other shards'.
    ///
    /// The gap check is not weakened for anyone else. [`Writer::apply`]
    /// still refuses a gap, because for a writer reading a log of its own
    /// a gap means events are missing, and applying across one would
    /// silently lose them.
    /// `batch_start` is the first offset the current batch appended. A gap
    /// is tolerated only when it lies inside that batch -- those are the
    /// records this very call wrote for the index's other shards. A gap
    /// reaching back before the batch means records this writer never saw,
    /// which is the thing the fence exists to refuse.
    ///
    /// That distinction is not a detail. Without it this method also
    /// forgives the gap a *deposed leader* sees: a node that missed the new
    /// leader's write finds the log one record ahead of its fence, and
    /// jumping over it would let a stale leader apply to its own index. The
    /// epoch stops that everywhere else, but not on the stale leader
    /// itself, which has not heard of the new epoch -- there the offset
    /// fence is the only thing in the way, and
    /// `the_old_leader_stops_counting_without_being_told` is the test that
    /// says so. The first version of this method had no bound and that test
    /// caught it.
    pub fn apply_after_foreign(
        &self,
        event: &WriteEvent,
        batch_start: LogOffset,
    ) -> Result<ApplyOutcome> {
        self.apply_inner(event, Some(batch_start))
    }

    /// Move the fence to `next_offset` without applying anything, for a
    /// writer none of the records up to there belonged to.
    ///
    /// Idempotent and monotonic: a fence never goes backwards, so calling
    /// this with an offset already passed does nothing. That matters
    /// because it is called once per writer at the end of every batch,
    /// including for the writer that owns the last event in it.
    pub fn skip_to(&self, next_offset: LogOffset) {
        let mut guard = self.gate.lock();
        if guard.next_offset() >= next_offset {
            return;
        }
        guard.set_next_offset(next_offset);
        self.vis.set_applied(next_offset);
        drop(guard);
        self.stats.lock().foreign += 1;
    }

    fn apply_inner(
        &self,
        event: &WriteEvent,
        foreign_gap_within: Option<LogOffset>,
    ) -> Result<ApplyOutcome> {
        let mut guard = self.gate.lock();
        let fence = guard.next_offset();

        if event.offset < fence {
            drop(guard);
            self.stats.lock().skipped += 1;
            tracing::trace!(
                offset = event.offset,
                fence,
                "writer: already applied, dropping"
            );
            return Ok(ApplyOutcome::Skipped(event.offset));
        }
        if event.offset > fence {
            // Only a gap wholly inside the current batch is explained by
            // the other shards sharing this log. Anything older is a
            // record this writer never saw.
            let explained = matches!(foreign_gap_within, Some(start) if fence >= start);
            if !explained {
                drop(guard);
                return Err(WagonError::Internal(format!(
                    "gap in the write log: expected offset {fence}, got {}. Events are \
                     missing; refusing to apply out of order",
                    event.offset
                )));
            }
            guard.set_next_offset(event.offset);
        }

        if event.index != self.cfg.index_name {
            guard.set_next_offset(event.offset + 1);
            self.vis.set_applied(event.offset + 1);
            drop(guard);
            self.stats.lock().foreign += 1;
            return Ok(ApplyOutcome::Foreign(event.offset));
        }

        // Fencing. A deposed leader's events still reach the log -- nothing
        // can stop that, because the broker offers no fencing of its own --
        // so they are stopped here instead, on the way in, by every node that
        // reads them.
        //
        // The fence advances like any other: the event is accounted for and
        // never applied. Skipping the fence instead would turn a stale write
        // into a gap, and the next good event would be refused as one.
        {
            let mut seen = self.max_epoch.lock();
            if event.epoch < *seen {
                let fenced = event.epoch.clone();
                let current = seen.clone();
                drop(seen);
                guard.set_next_offset(event.offset + 1);
                self.vis.set_applied(event.offset + 1);
                drop(guard);
                self.stats.lock().fenced += 1;
                tracing::warn!(
                    index = self.cfg.index_name,
                    offset = event.offset,
                    fenced_at = fenced.at,
                    fenced_by = %fenced.by,
                    current_at = current.at,
                    current_by = %current.by,
                    "writer: event from a superseded leader, dropping"
                );
                return Ok(ApplyOutcome::Fenced(event.offset));
            }
            if event.epoch > *seen {
                tracing::info!(
                    offset = event.offset,
                    at = event.epoch.at,
                    by = %event.epoch.by,
                    "writer: a newer leadership is writing to this log"
                );
                *seen = event.epoch.clone();
            }
        }

        let routed = self.route(&event.op, event.ts);

        // The fence advances whatever the outcome; see "What happens when an
        // event fails" in the module docs.
        guard.set_next_offset(event.offset + 1);
        self.vis.set_applied(event.offset + 1);
        drop(guard);

        match routed {
            Ok(touched_index) => {
                if touched_index {
                    self.index_dirty.store(true, Ordering::Release);
                }
                self.stats.lock().applied += 1;
                Ok(ApplyOutcome::Applied(event.offset))
            }
            Err(e) => {
                self.stats.lock().failed += 1;
                tracing::warn!(offset = event.offset, error = %e, "writer: event failed");
                Err(e)
            }
        }
    }

    /// Route one op to exactly one store. Returns whether the index was touched.
    fn route(&self, op: &WriteOp, ts: i64) -> Result<bool> {
        match op {
            WriteOp::Index { doc, if_version } => {
                self.index.index_doc(doc, *if_version)?;
                Ok(true)
            }
            WriteOp::Update {
                id,
                ops,
                upsert,
                if_version,
            } => {
                self.index
                    .update_doc(id, ops, upsert.as_ref(), *if_version)?;
                Ok(true)
            }
            WriteOp::Delete { id, if_version } => {
                self.index.delete_doc(id, *if_version)?;

                // Drop the counters too: otherwise a document indexed later
                // under the same id silently inherits the old counts.
                self.counters.remove(id)?;
                Ok(true)
            }
            WriteOp::DeleteByQuery { query } => {
                // The counters go too, as they do for a delete by id.
                for id in self.index.delete_by_query(query, ts)? {
                    self.counters.remove(&id)?;
                }
                Ok(true)
            }
            // The hot path. Never marks the index dirty, so a burst of likes
            // cannot even provoke a commit, let alone a reindex.
            WriteOp::Counters { id, ops } => {
                self.counters.apply(id, ops)?;
                Ok(false)
            }
            WriteOp::DocPut {
                id,
                value,
                if_version,
            } => {
                self.docs.put(id, value.clone(), *if_version)?;
                Ok(false)
            }
            WriteOp::DocDelete { id } => {
                self.docs.delete(id)?;
                Ok(false)
            }
        }
    }

    /// Apply a batch, stopping at the first gap. Individual event failures are
    /// logged and counted; they do not abort the batch, because one bad document
    /// must not stall the log. Returns how many were applied for the first time.
    pub fn apply_batch(&self, events: &[WriteEvent]) -> Result<usize> {
        let mut applied = 0;
        for event in events {
            match self.apply(event) {
                Ok(ApplyOutcome::Applied(_)) => applied += 1,
                Ok(_) => {}
                Err(e @ WagonError::Internal(_)) => return Err(e),
                Err(_) => {}
            }
        }
        Ok(applied)
    }

    /// Commit if the schema's cadence has elapsed. Returns whether it committed.
    /// Commit the index once on behalf of a group of writers that share it.
    ///
    /// A commit covers the whole index whichever writer calls it. Several
    /// writers feeding one index must therefore commit *together*: let each
    /// keep its own clock and every one of them re-seals and re-merges all the
    /// others' segments, so the work multiplies by the number of writers while
    /// the result stays identical. Measured with sixteen writers on one index
    /// and a one-second cadence, that was 176 GB written to index 250,000
    /// documents, and throughput fell to a eightieth of a single writer's.
    ///
    /// Every gate is held across the commit -- in the order given, which is the
    /// order the snapshot takes them, so the two cannot deadlock -- because the
    /// offsets published afterwards have to describe exactly the set of events
    /// the commit included, for every writer and not just the one that called.
    pub fn maybe_commit_group(writers: &[Arc<Writer>]) -> Result<bool> {
        let Some(first) = writers.first() else {
            return Ok(false);
        };
        if writers.len() == 1 {
            return first.maybe_commit();
        }
        // The first writer's clock is the group's clock.
        let mut last = first.last_commit.lock();
        let due = due_after(first.cfg.commit_interval, *first.last_commit_cost.lock());
        if last.elapsed() < due {
            return Ok(false);
        }
        Self::commit_group_locked(writers, &mut last)?;
        Ok(true)
    }

    /// [`maybe_commit_group`](Self::maybe_commit_group) whatever the cadence
    /// says -- what an explicit refresh needs.
    pub fn commit_group_now(writers: &[Arc<Writer>]) -> Result<()> {
        let Some(first) = writers.first() else {
            return Ok(());
        };
        if writers.len() == 1 {
            return first.commit_now();
        }
        let mut last = first.last_commit.lock();
        Self::commit_group_locked(writers, &mut last)
    }

    fn commit_group_locked(
        writers: &[Arc<Writer>],
        last: &mut MutexGuard<'_, Instant>,
    ) -> Result<()> {
        let first = &writers[0];
        let guards: Vec<_> = writers.iter().map(|w| w.gate.lock()).collect();
        let applied: Vec<LogOffset> = guards.iter().map(|g| g.next_offset()).collect();

        let dirty = writers
            .iter()
            .any(|w| w.index_dirty.swap(false, Ordering::AcqRel));
        if dirty {
            let started = Instant::now();
            if let Err(e) = first.index.commit() {
                // Put the flags back: those writes are still uncommitted.
                for w in writers {
                    w.index_dirty.store(true, Ordering::Release);
                }
                return Err(e);
            }
            // The clock is the first writer's, so the cost belongs beside it.
            let mut cost = first.last_commit_cost.lock();
            *cost = smooth_commit_cost(*cost, started.elapsed());
            drop(cost);
            first.stats.lock().commits += 1;
        }
        drop(guards);

        **last = Instant::now();
        for (w, next) in writers.iter().zip(applied) {
            w.vis.publish(next);
        }
        Ok(())
    }

    pub fn maybe_commit(&self) -> Result<bool> {
        let mut last = self.last_commit.lock();
        let due = due_after(self.cfg.commit_interval, *self.last_commit_cost.lock());
        if last.elapsed() < due {
            return Ok(false);
        }
        self.commit_locked(&mut last)?;
        Ok(true)
    }

    /// Commit now, whatever the cadence says.
    pub fn commit_now(&self) -> Result<()> {
        let mut last = self.last_commit.lock();
        self.commit_locked(&mut last)
    }

    fn commit_locked(&self, last: &mut MutexGuard<'_, Instant>) -> Result<()> {
        // Hold the gate across the commit so `committed_next` describes exactly
        // the set of events the commit included, with no event slipping in.
        let guard = self.gate.lock();
        let applied_next = guard.next_offset();
        if self.index_dirty.swap(false, Ordering::AcqRel) {
            let started = Instant::now();
            if let Err(e) = self.index.commit() {
                // Put the flag back: those writes are still uncommitted.
                self.index_dirty.store(true, Ordering::Release);
                return Err(e);
            }
            let mut cost = self.last_commit_cost.lock();
            *cost = smooth_commit_cost(*cost, started.elapsed());
            drop(cost);
            self.stats.lock().commits += 1;
        }
        drop(guard);
        **last = Instant::now();
        // Counter and doc-store writes are visible the moment they are applied,
        // so publishing the full applied offset is correct even when the index
        // had nothing to commit.
        self.vis.publish(applied_next);
        Ok(())
    }

    /// Wait until the event at `offset` is applied **and** visible to index
    /// readers. This is what read-your-writes is built on: the API appends to
    /// the WAL, gets an offset back, and waits here before answering.
    ///
    /// Requires a writer loop (or another thread calling [`Writer::maybe_commit`])
    /// to be running; this call does not force a commit of its own, so that a
    /// thousand concurrent waiters cannot turn into a thousand commits.
    ///
    /// Returns [`WagonError::Timeout`] if the offset is not visible in time.
    pub fn wait_for_offset(&self, offset: LogOffset, timeout: Duration) -> Result<()> {
        if self.vis.wait(offset + 1, timeout, true) {
            Ok(())
        } else {
            Err(WagonError::Timeout(timeout.as_millis() as u64))
        }
    }

    /// Wait only until the event is applied to its store. Enough for a counter
    /// or doc-store write, neither of which waits on an index commit.
    pub fn wait_for_applied(&self, offset: LogOffset, timeout: Duration) -> Result<()> {
        if self.vis.wait(offset + 1, timeout, false) {
            Ok(())
        } else {
            Err(WagonError::Timeout(timeout.as_millis() as u64))
        }
    }

    /// Offset after the last event made visible by a commit.
    pub fn committed_next(&self) -> LogOffset {
        self.vis.state.lock().committed_next
    }

    /// Consume everything the source has right now, commit, and tell the source
    /// how far it is safe to truncate. Returns the number of events applied for
    /// the first time.
    pub fn drain(&self, source: &mut dyn EventSource) -> Result<usize> {
        let mut total = 0;
        loop {
            let batch = source.next_batch(1024)?;
            if batch.is_empty() {
                break;
            }
            total += self.apply_batch(&batch)?;
        }
        self.commit_now()?;
        self.release_log(source)?;
        Ok(total)
    }

    /// Blocking consume loop. Returns when `stop` is set.
    pub fn run(
        &self,
        source: &mut dyn EventSource,
        stop: &AtomicBool,
        cfg: &RunConfig,
    ) -> Result<()> {
        while !stop.load(Ordering::Relaxed) {
            let batch = source.next_batch(cfg.batch_size)?;
            let empty = batch.is_empty();
            if !empty {
                self.apply_batch(&batch)?;
            }
            if self.maybe_commit()? {
                self.release_log(source)?;
            }
            if empty {
                std::thread::sleep(cfg.idle);
            }
        }
        self.commit_now()?;
        self.release_log(source)
    }

    /// Tell the source the last offset that is safe to release.
    ///
    /// This is the **snapshotted** offset, not the committed one, and the
    /// distinction is load-bearing. Committing the index makes writes visible to
    /// readers; it does not make them recoverable, because a restore replaces
    /// the index directory wholesale from the newest snapshot. Releasing log at
    /// the committed offset would therefore delete exactly the records needed to
    /// replay from the snapshot back up to the present — a crash would then lose
    /// every write in between.
    ///
    /// Consequence worth knowing in operations: an index that never snapshots
    /// never releases log, and its WAL grows without bound. That is the correct
    /// behaviour — you cannot discard a log you have no other way to recover
    /// from — but it means the snapshot scheduler is not optional in a
    /// long-running deployment.
    ///
    /// One further step of conservatism: the source is told `durable_next - 1`
    /// and keeps the record at that offset, so an off-by-one in a backend costs
    /// one extra record rather than the ability to recover.
    pub fn release_log(&self, source: &mut dyn EventSource) -> Result<()> {
        let durable = self.gate.durable_next();
        if durable > 0 {
            source.commit_offset(durable - 1)?;
        }
        Ok(())
    }

    /// First offset not covered by a published snapshot.
    pub fn durable_next(&self) -> LogOffset {
        self.gate.durable_next()
    }
}

#[cfg(test)]
mod tests {

    // ---- the commit cadence under a commit that has grown expensive ----

    #[test]
    fn a_cheap_commit_leaves_the_configured_cadence_alone() {
        // Every ordinary index: the commit costs far less than the interval,
        // so the duty term is smaller and the configured cadence governs.
        let interval = Duration::from_millis(1000);
        for cost in [
            Duration::ZERO,
            Duration::from_millis(1),
            Duration::from_millis(249),
        ] {
            assert_eq!(
                due_after(interval, cost),
                interval,
                "a {cost:?} commit should not move a {interval:?} cadence"
            );
        }
    }

    #[test]
    fn an_expensive_commit_pushes_the_next_one_out() {
        // At forty million documents a commit cost about a quarter second
        // against a one-second cadence. Four times that is a second, so the
        // cadence is unchanged right up to the point where commits would
        // start eating more than their share.
        let interval = Duration::from_millis(1000);
        assert_eq!(due_after(interval, Duration::from_millis(250)), interval);
        // Past it, the interval follows the cost rather than the config.
        assert_eq!(
            due_after(interval, Duration::from_millis(400)),
            Duration::from_millis(1600)
        );
        assert_eq!(
            due_after(interval, Duration::from_secs(3)),
            Duration::from_secs(12)
        );
    }

    #[test]
    fn the_rule_never_stretches_the_cadence_without_bound() {
        // A commit that was slow for reasons of its own should not turn a
        // slow minute into a slow hour: the stretch is capped at a multiple
        // of what was configured, so visibility stays predictable.
        let interval = Duration::from_millis(1000);
        let ceiling = interval * COMMIT_DUTY_CEILING;
        for cost in [
            Duration::from_secs(10),
            Duration::from_secs(600),
            Duration::MAX,
        ] {
            assert_eq!(due_after(interval, cost), ceiling, "cost {cost:?}");
        }
    }

    #[test]
    fn one_slow_commit_moves_the_estimate_only_part_of_the_way() {
        // The rule answers to how expensive commits have become, not to
        // whichever one happened last. A single outlier on a cheap baseline
        // must not push the cadence out by its full size -- that was what
        // made a restart test flake under parallel load.
        let baseline = Duration::from_millis(4);
        let outlier = Duration::from_millis(400);
        let after = smooth_commit_cost(baseline, outlier);
        assert!(
            after < outlier / 3,
            "one 400ms commit took the estimate to {after:?}"
        );
        assert!(after > baseline, "the outlier should still count");
    }

    #[test]
    fn a_sustained_cost_is_converged_on() {
        // Smoothing delays the response; it must not prevent it. Commits that
        // really have become expensive should be reflected before long.
        let mut cost = Duration::from_millis(1);
        let sustained = Duration::from_millis(500);
        for _ in 0..40 {
            cost = smooth_commit_cost(cost, sustained);
        }
        let drift = sustained.abs_diff(cost);
        assert!(
            drift < sustained / 10,
            "settled at {cost:?}, wanted ~{sustained:?}"
        );
    }

    #[test]
    fn the_first_commit_sets_the_estimate_outright() {
        // There is nothing to smooth against yet; averaging against zero
        // would halve the first real reading for no reason.
        let first = Duration::from_millis(37);
        assert_eq!(smooth_commit_cost(Duration::ZERO, first), first);
    }

    #[test]
    fn a_commit_takes_a_fifth_of_the_clock_until_the_ceiling_takes_over() {
        // Two bounds that cannot both hold, and the order they give way in.
        //
        // Up to the ceiling the divisor governs and a commit's share of the
        // time is at most a fifth, so ingestion always has the rest. Past it
        // the ceiling governs instead: the cadence stops stretching, so the
        // share climbs, and what is bounded is how long a write waits to
        // become visible rather than how much of the clock committing takes.
        // Bounding latency is the right thing to keep at that extreme -- a
        // commit costing eight times the configured interval is a broken
        // index either way, and we would rather it be a slow one than one
        // nobody can read.
        let interval = Duration::from_millis(1000);
        let binds_at = interval * COMMIT_DUTY_CEILING / COMMIT_DUTY_DIVISOR;

        for ms in [1u64, 50, 250, 1_000, 8_000] {
            let cost = Duration::from_millis(ms);
            assert!(cost <= binds_at, "{cost:?} should be below the ceiling");
            let cycle = due_after(interval, cost) + cost;
            let share = cost.as_secs_f64() / cycle.as_secs_f64();
            assert!(
                share <= 0.2 + f64::EPSILON,
                "a {cost:?} commit took {:.1}% of the cycle",
                share * 100.0
            );
        }

        // And past it, the cadence is pinned and the share is allowed to rise.
        let cost = Duration::from_secs(10);
        assert!(cost > binds_at);
        assert_eq!(due_after(interval, cost), interval * COMMIT_DUTY_CEILING);
    }

    #[test]
    fn the_duty_term_cannot_overflow_on_a_pathological_commit() {
        // saturating_mul, because a commit that somehow took centuries
        // should stall the cadence, not panic the process.
        let huge = Duration::new(u64::MAX, 0);
        let interval = Duration::from_millis(1000);
        assert_eq!(due_after(interval, huge), interval * COMMIT_DUTY_CEILING);
    }

    use super::*;
    use crate::source::VecSource;
    use crate::testing::{RecordingIndex, TestDocs};
    use wagon_core::schema::{CounterDef, CounterType};
    use wagon_core::{CounterOp, Value};
    use wagon_counters::MemCounterStore;

    fn counter_defs() -> Vec<CounterDef> {
        vec![
            CounterDef {
                name: "likes".into(),
                ctype: CounterType::I64,
                default: Some(0.0),
            },
            CounterDef {
                name: "views".into(),
                ctype: CounterType::I64,
                default: Some(0.0),
            },
        ]
    }

    struct Harness {
        writer: Writer,
        index: Arc<RecordingIndex>,
        counters: Arc<MemCounterStore>,
        docs: Arc<TestDocs>,
    }

    fn harness() -> Harness {
        harness_from(0)
    }

    fn harness_from(resume: LogOffset) -> Harness {
        let index = Arc::new(RecordingIndex::default());
        let counters = Arc::new(MemCounterStore::new(counter_defs()).unwrap());
        let docs = Arc::new(TestDocs::default());
        let writer = Writer::new(
            WriterConfig {
                index_name: "posts".into(),
                source_name: "wal".into(),
                commit_interval: Duration::from_millis(0),
                resume_from: resume,
            },
            Arc::clone(&index) as Arc<dyn IndexSink>,
            Arc::clone(&counters) as Arc<dyn CounterStore>,
            Arc::clone(&docs) as Arc<dyn DocStore>,
        );
        Harness {
            writer,
            index,
            counters,
            docs,
        }
    }

    /// Several writers sharing one index, as an index with several write
    /// streams has.
    fn group(n: usize) -> (Vec<Arc<Writer>>, Arc<RecordingIndex>) {
        let index = Arc::new(RecordingIndex::default());
        let counters = Arc::new(MemCounterStore::new(counter_defs()).unwrap());
        let docs = Arc::new(TestDocs::default());
        let writers = (0..n)
            .map(|i| {
                Arc::new(Writer::new(
                    WriterConfig {
                        index_name: "posts".into(),
                        source_name: format!("wal#{i}"),
                        commit_interval: Duration::from_millis(0),
                        resume_from: 0,
                    },
                    Arc::clone(&index) as Arc<dyn IndexSink>,
                    Arc::clone(&counters) as Arc<dyn CounterStore>,
                    Arc::clone(&docs) as Arc<dyn DocStore>,
                ))
            })
            .collect();
        (writers, index)
    }

    #[test]
    fn a_group_of_writers_commits_the_index_once() {
        // A commit covers the whole index whichever writer runs it. Let each
        // keep its own clock and sixteen writers mean sixteen commits a
        // cadence, every one re-sealing and re-merging the others' segments.
        // Measured, that cost 176 GB of writes for 250,000 documents and ran
        // at a eightieth of one writer's speed.
        let (writers, index) = group(16);
        for (i, w) in writers.iter().enumerate() {
            w.apply(&ev(
                0,
                WriteOp::Index {
                    doc: Document::new(format!("d{i}")),
                    if_version: None,
                },
            ))
            .unwrap();
        }
        assert_eq!(index.commits(), 0, "nothing should have committed yet");

        assert!(Writer::maybe_commit_group(&writers).unwrap());
        assert_eq!(
            index.commits(),
            1,
            "sixteen writers on one index must commit it once, not once each"
        );
        assert_eq!(
            index.num_docs(),
            16,
            "every writer's document must be in it"
        );

        // And every writer's visibility point moved, not just the first one's:
        // a caller waiting on any stream has to be released by the commit that
        // actually included its write.
        for w in &writers {
            assert_eq!(
                w.committed_next(),
                1,
                "a writer the group committed for still reports nothing committed"
            );
        }
    }

    #[test]
    fn a_group_of_one_commits_exactly_as_a_lone_writer_does() {
        let (writers, index) = group(1);
        writers[0]
            .apply(&ev(
                0,
                WriteOp::Index {
                    doc: Document::new("d0"),
                    if_version: None,
                },
            ))
            .unwrap();
        assert!(Writer::maybe_commit_group(&writers).unwrap());
        assert_eq!(index.commits(), 1);
        assert_eq!(index.num_docs(), 1);
    }

    fn ev(offset: LogOffset, op: WriteOp) -> WriteEvent {
        WriteEvent {
            offset,
            index: "posts".into(),
            ts: 0,
            op,
            epoch: Default::default(),
        }
    }

    #[test]
    fn each_op_routes_to_exactly_one_store() {
        let h = harness();
        let events = vec![
            ev(
                0,
                WriteOp::Index {
                    doc: Document::new("a").with("title", Value::Str("A".into())),
                    if_version: None,
                },
            ),
            ev(
                1,
                WriteOp::Update {
                    id: "a".into(),
                    ops: vec![UpdateOp::Set {
                        field: "title".into(),
                        value: Value::Str("A2".into()),
                    }],
                    upsert: None,
                    if_version: None,
                },
            ),
            ev(
                2,
                WriteOp::Counters {
                    id: "a".into(),
                    ops: vec![CounterOp::Incr {
                        name: "likes".into(),
                        by: 3.0,
                    }],
                },
            ),
            ev(
                3,
                WriteOp::DocPut {
                    id: "k1".into(),
                    value: serde_json::json!({"v": 1}),
                    if_version: None,
                },
            ),
            ev(4, WriteOp::DocDelete { id: "k1".into() }),
        ];
        for e in &events {
            h.writer.apply(e).unwrap();
        }

        assert_eq!(h.index.indexed(), vec!["a"]);
        assert_eq!(h.index.updated(), vec!["a"]);
        assert_eq!(h.docs.puts(), 1);
        assert_eq!(h.docs.deletes(), 1);
        // The counter op reached the counter store...
        assert_eq!(h.counters.get(&"a".to_string(), "likes"), Value::I64(3));
        // ...and never reached the index: five events, but only the two
        // index-shaped ones hit it.
        assert_eq!(
            h.index.calls(),
            2,
            "Counters and Doc* ops must not touch the index"
        );

        h.writer
            .apply(&ev(
                5,
                WriteOp::Delete {
                    id: "a".into(),
                    if_version: None,
                },
            ))
            .unwrap();
        assert_eq!(h.index.deleted(), vec!["a"]);
        assert_eq!(h.index.calls(), 3);
        assert_eq!(h.writer.stats().applied, 6);
    }

    #[test]
    fn counter_ops_do_not_dirty_the_index() {
        let h = harness();
        h.writer
            .apply(&ev(
                0,
                WriteOp::Counters {
                    id: "a".into(),
                    ops: vec![CounterOp::Incr {
                        name: "likes".into(),
                        by: 1.0,
                    }],
                },
            ))
            .unwrap();
        h.writer.commit_now().unwrap();
        assert_eq!(
            h.index.commits(),
            0,
            "a like must not provoke an index commit"
        );
        // But the offset is still published, so read-your-writes works on the
        // counter path without an index commit.
        assert_eq!(h.writer.committed_next(), 1);
    }

    #[test]
    fn delete_drops_counters_so_a_reused_id_starts_clean() {
        let h = harness();
        h.writer
            .apply(&ev(
                0,
                WriteOp::Counters {
                    id: "a".into(),
                    ops: vec![CounterOp::Incr {
                        name: "likes".into(),
                        by: 7.0,
                    }],
                },
            ))
            .unwrap();
        assert_eq!(h.counters.get(&"a".to_string(), "likes"), Value::I64(7));
        h.writer
            .apply(&ev(
                1,
                WriteOp::Delete {
                    id: "a".into(),
                    if_version: None,
                },
            ))
            .unwrap();
        // The row is dropped, so the id reads its declared default again
        // rather than the 7 it accumulated. A reused id starts clean, which is
        // the property that matters; whether a row physically exists is
        // internal to the counter store and deliberately not observable here.
        assert_eq!(
            h.counters.get(&"a".to_string(), "likes"),
            Value::I64(0),
            "a reused id must not inherit the deleted document's counters"
        );
        assert!(
            h.counters.is_empty(),
            "the row itself should have been dropped, not zeroed in place"
        );
    }

    #[test]
    fn foreign_index_events_advance_the_fence_but_touch_nothing() {
        let h = harness();
        let mut e = ev(
            0,
            WriteOp::Index {
                doc: Document::new("x"),
                if_version: None,
            },
        );
        e.index = "other".into();
        assert_eq!(h.writer.apply(&e).unwrap(), ApplyOutcome::Foreign(0));
        assert_eq!(h.index.calls(), 0);
        assert_eq!(
            h.writer.next_offset(),
            1,
            "the shared log position still moves"
        );
        assert_eq!(h.writer.stats().foreign, 1);
    }

    #[test]
    fn gaps_are_refused() {
        let h = harness();
        h.writer
            .apply(&ev(
                0,
                WriteOp::Index {
                    doc: Document::new("a"),
                    if_version: None,
                },
            ))
            .unwrap();
        let err = h
            .writer
            .apply(&ev(
                5,
                WriteOp::Index {
                    doc: Document::new("b"),
                    if_version: None,
                },
            ))
            .unwrap_err();
        assert!(format!("{err}").contains("gap in the write log"), "{err}");
        assert_eq!(
            h.writer.next_offset(),
            1,
            "the fence does not jump over missing events"
        );
    }

    /// A writer may step over another shard's records, and only those.
    ///
    /// The shards of an index share a log, so a shard's own records are
    /// scattered through it and its fence has to cross the gaps between
    /// them. `apply_after_foreign` allows that -- bounded to the current
    /// batch, because a gap reaching further back is not another shard's
    /// record but one this writer never saw.
    #[test]
    fn a_gap_inside_the_batch_is_another_shard_and_a_gap_before_it_is_not() {
        let h = harness();
        h.writer
            .apply(&ev(
                0,
                WriteOp::Index {
                    doc: Document::new("a"),
                    if_version: None,
                },
            ))
            .unwrap();

        // Offsets 1 and 2 went to other shards of this index in a batch
        // that began at 1. This writer's record is offset 3, so it steps
        // over them.
        h.writer
            .apply_after_foreign(
                &ev(
                    3,
                    WriteOp::Index {
                        doc: Document::new("b"),
                        if_version: None,
                    },
                ),
                1,
            )
            .unwrap();
        assert_eq!(h.writer.next_offset(), 4);
    }

    /// The reason the bound exists.
    ///
    /// A leader that has been replaced carries on writing. Its records
    /// still reach the log, and its own fence is the only thing refusing
    /// them, because it never read the new leader's record and so never
    /// learned the new epoch. Without the bound, the stale leader's gap
    /// looks exactly like a sibling shard's and it applies to its own
    /// index.
    ///
    /// This is not hypothetical: the first version of
    /// `apply_after_foreign` had no bound, and
    /// `the_old_leader_stops_counting_without_being_told` caught it -- but
    /// only in CI, which is the one place a real broker exists. Hence this
    /// one, which runs everywhere.
    #[test]
    fn a_gap_from_before_the_batch_is_still_refused() {
        let h = harness();
        h.writer
            .apply(&ev(
                0,
                WriteOp::Index {
                    doc: Document::new("a"),
                    if_version: None,
                },
            ))
            .unwrap();

        // The fence is at 1. This record is offset 2, and the batch it
        // belongs to also begins at 2 -- so offset 1 was written by
        // somebody else entirely, and was never seen here.
        let err = h
            .writer
            .apply_after_foreign(
                &ev(
                    2,
                    WriteOp::Index {
                        doc: Document::new("b"),
                        if_version: None,
                    },
                ),
                2,
            )
            .unwrap_err();
        assert!(format!("{err}").contains("gap in the write log"), "{err}");
        assert_eq!(
            h.writer.next_offset(),
            1,
            "a refused event leaves the fence where it was"
        );
    }

    /// The key test: replaying the same log twice must leave counters identical.
    #[test]
    fn replaying_the_same_events_does_not_double_count() {
        let h = harness();
        let mut events = vec![ev(
            0,
            WriteOp::Index {
                doc: Document::new("a").with("title", Value::Str("A".into())),
                if_version: None,
            },
        )];
        for i in 0..10u64 {
            events.push(ev(
                i + 1,
                WriteOp::Counters {
                    id: "a".into(),
                    ops: vec![
                        CounterOp::Incr {
                            name: "likes".into(),
                            by: 1.0,
                        },
                        CounterOp::Incr {
                            name: "views".into(),
                            by: 10.0,
                        },
                    ],
                },
            ));
        }

        let mut source = VecSource::new("wal", events.clone());
        h.writer.drain(&mut source).unwrap();

        let likes = h.counters.get(&"a".to_string(), "likes");
        let views = h.counters.get(&"a".to_string(), "views");
        assert_eq!(likes, Value::I64(10));
        assert_eq!(views, Value::I64(100));

        // Now replay the whole log from the beginning, exactly as an
        // at-least-once source would after a reconnect.
        source.seek(0).unwrap();
        h.writer.drain(&mut source).unwrap();
        assert_eq!(
            h.counters.get(&"a".to_string(), "likes"),
            likes,
            "replay double-counted likes"
        );
        assert_eq!(
            h.counters.get(&"a".to_string(), "views"),
            views,
            "replay double-counted views"
        );

        // And a third time, in overlapping batches.
        for start in [0u64, 3, 7, 11] {
            source.seek(start).unwrap();
            h.writer.drain(&mut source).unwrap();
        }
        assert_eq!(h.counters.get(&"a".to_string(), "likes"), Value::I64(10));
        assert_eq!(h.counters.get(&"a".to_string(), "views"), Value::I64(100));

        let stats = h.writer.stats();
        assert_eq!(stats.applied, 11, "each event is applied exactly once");
        assert!(stats.skipped >= 11, "the rest were dropped by the fence");
    }

    #[test]
    fn resuming_from_a_checkpoint_skips_already_applied_events() {
        // The writer comes back at offset 6, as it would after restoring a
        // snapshot taken at that point. Replaying from 0 must apply only 6..
        let h = harness_from(6);
        let mut events = Vec::new();
        for i in 0..10u64 {
            events.push(ev(
                i,
                WriteOp::Counters {
                    id: "a".into(),
                    ops: vec![CounterOp::Incr {
                        name: "likes".into(),
                        by: 1.0,
                    }],
                },
            ));
        }
        let mut source = VecSource::new("wal", events);
        h.writer.drain(&mut source).unwrap();
        assert_eq!(
            h.counters.get(&"a".to_string(), "likes"),
            Value::I64(4),
            "only offsets 6..=9 should have been applied"
        );
        assert_eq!(h.writer.stats().skipped, 6);
    }

    #[test]
    fn doc_put_honours_compare_and_set() {
        let h = harness();
        h.writer
            .apply(&ev(
                0,
                WriteOp::DocPut {
                    id: "k".into(),
                    value: serde_json::json!({"n": 1}),
                    if_version: Some(0),
                },
            ))
            .unwrap();
        assert_eq!(h.docs.get(&"k".to_string()).unwrap().unwrap().0, 1);

        // create-if-absent on an existing id must fail
        let err = h
            .writer
            .apply(&ev(
                1,
                WriteOp::DocPut {
                    id: "k".into(),
                    value: serde_json::json!({"n": 2}),
                    if_version: Some(0),
                },
            ))
            .unwrap_err();
        assert_eq!(err.status_code(), 409);
        assert_eq!(h.writer.stats().failed, 1);
        assert_eq!(
            h.writer.next_offset(),
            2,
            "a failed event still advances the fence"
        );

        // CAS against the right version succeeds
        h.writer
            .apply(&ev(
                2,
                WriteOp::DocPut {
                    id: "k".into(),
                    value: serde_json::json!({"n": 3}),
                    if_version: Some(1),
                },
            ))
            .unwrap();
        assert_eq!(h.docs.get(&"k".to_string()).unwrap().unwrap().0, 2);

        // CAS against a stale version fails
        let err = h
            .writer
            .apply(&ev(
                3,
                WriteOp::DocPut {
                    id: "k".into(),
                    value: serde_json::json!({"n": 4}),
                    if_version: Some(1),
                },
            ))
            .unwrap_err();
        assert_eq!(err.status_code(), 409);
    }

    #[test]
    fn failed_events_are_deterministic_on_replay() {
        let h = harness();
        let events = vec![
            ev(
                0,
                WriteOp::DocPut {
                    id: "k".into(),
                    value: serde_json::json!({"n": 1}),
                    if_version: Some(0),
                },
            ),
            ev(
                1,
                WriteOp::DocPut {
                    id: "k".into(),
                    value: serde_json::json!({"n": 2}),
                    if_version: Some(0),
                },
            ),
        ];
        let mut source = VecSource::new("wal", events);
        h.writer.drain(&mut source).unwrap();
        let after = h.docs.get(&"k".to_string()).unwrap();
        source.seek(0).unwrap();
        h.writer.drain(&mut source).unwrap();
        assert_eq!(h.docs.get(&"k".to_string()).unwrap(), after);
        assert_eq!(
            h.writer.stats().failed,
            1,
            "the conflict is not re-run on replay"
        );
    }

    #[test]
    fn wait_for_offset_unblocks_on_commit_and_times_out_otherwise() {
        let index = Arc::new(RecordingIndex::default());
        let counters = Arc::new(MemCounterStore::new(counter_defs()).unwrap());
        let docs = Arc::new(TestDocs::default());
        let writer = Arc::new(Writer::new(
            WriterConfig {
                index_name: "posts".into(),
                source_name: "wal".into(),
                commit_interval: Duration::from_secs(3600),
                resume_from: 0,
            },
            index as Arc<dyn IndexSink>,
            counters as Arc<dyn CounterStore>,
            docs as Arc<dyn DocStore>,
        ));
        writer
            .apply(&ev(
                0,
                WriteOp::Index {
                    doc: Document::new("a"),
                    if_version: None,
                },
            ))
            .unwrap();

        // Not committed yet: the write is applied but not visible.
        assert!(writer
            .wait_for_offset(0, Duration::from_millis(20))
            .is_err());
        // It is, however, applied.
        writer
            .wait_for_applied(0, Duration::from_millis(20))
            .unwrap();

        let w = Arc::clone(&writer);
        let waiter = std::thread::spawn(move || w.wait_for_offset(0, Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(20));
        writer.commit_now().unwrap();
        waiter.join().unwrap().unwrap();
    }

    #[test]
    fn run_loop_stops_cleanly_and_commits_the_source_offset() {
        let h = harness();
        let events: Vec<WriteEvent> = (0..5)
            .map(|i| {
                ev(
                    i,
                    WriteOp::Index {
                        doc: Document::new(format!("d{i}")),
                        if_version: None,
                    },
                )
            })
            .collect();
        let mut source = VecSource::new("wal", events);
        let stop = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&stop);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(60));
                s.store(true, Ordering::Relaxed);
            });
            h.writer
                .run(&mut source, &stop, &RunConfig::default())
                .unwrap();
        });
        assert_eq!(h.writer.stats().applied, 5);
        assert_eq!(
            source.committed(),
            None,
            "nothing is snapshotted, so nothing may be released from the log"
        );

        // Once a snapshot covers the applied events, the log can be released.
        h.writer.gate().set_durable(h.writer.next_offset());
        h.writer.release_log(&mut source).unwrap();
        assert_eq!(source.committed(), Some(4));
    }

    // --- Fencing -------------------------------------------------------
    //
    // A deposed leader's events still reach the log: the broker offers no
    // fencing of its own, and nothing in this process can reach across and
    // stop another node from producing. They are stopped on the way in
    // instead, by every node that reads them, which is why these tests are
    // about what the applier does rather than about what a leader does.

    fn ev_at(offset: LogOffset, at: LogOffset, by: &str, op: WriteOp) -> WriteEvent {
        WriteEvent {
            offset,
            index: "posts".into(),
            ts: 0,
            op,
            epoch: Epoch { at, by: by.into() },
        }
    }

    fn put(id: &str) -> WriteOp {
        WriteOp::Index {
            doc: Document::new(id).with("title", Value::Str(id.into())),
            if_version: None,
        }
    }

    #[test]
    fn an_event_from_a_superseded_leader_is_dropped() {
        let h = harness();
        // Node a was the leader and wrote one document.
        h.writer.apply(&ev_at(0, 10, "a", put("first"))).unwrap();
        // Node b was promoted later, against a larger offset.
        h.writer.apply(&ev_at(1, 20, "b", put("second"))).unwrap();
        // Node a has not noticed, and writes again.
        let out = h.writer.apply(&ev_at(2, 10, "a", put("stale"))).unwrap();

        assert_eq!(out, ApplyOutcome::Fenced(2));
        assert_eq!(
            h.index.indexed(),
            vec!["first", "second"],
            "a deposed leader's write was applied"
        );
        assert_eq!(h.writer.stats().fenced, 1);
    }

    #[test]
    fn a_fenced_event_still_advances_the_offset_fence() {
        // The event is accounted for and never applied. Skipping the fence
        // instead would turn a stale write into a gap, and the writer would
        // refuse every good event after it.
        let h = harness();
        h.writer.apply(&ev_at(0, 20, "b", put("a"))).unwrap();
        h.writer.apply(&ev_at(1, 10, "a", put("stale"))).unwrap();

        let out = h.writer.apply(&ev_at(2, 20, "b", put("c"))).unwrap();
        assert!(
            matches!(out, ApplyOutcome::Applied(2)),
            "the event after a fenced one was refused: {out:?}"
        );
        assert_eq!(h.index.indexed(), vec!["a", "c"]);
    }

    #[test]
    fn a_tie_on_offset_is_broken_by_node_and_broken_the_same_way_everywhere() {
        // Two nodes promoted against the same offset. It does not matter
        // which wins; it matters that every node picks the same one. Two
        // writers fed the same events in the same order must agree.
        let order_one = vec![
            ev_at(0, 10, "a", put("from-a")),
            ev_at(1, 10, "b", put("from-b")),
        ];
        let h1 = harness();
        for e in &order_one {
            h1.writer.apply(e).unwrap();
        }
        let h2 = harness();
        for e in &order_one {
            h2.writer.apply(e).unwrap();
        }

        assert_eq!(h1.index.indexed(), h2.index.indexed());
        // b sorts after a, so b wins and a's earlier write stands.
        assert_eq!(h1.index.indexed(), vec!["from-a", "from-b"]);

        // Now the loser writes again, and is fenced on both.
        let late = ev_at(2, 10, "a", put("late-from-a"));
        assert_eq!(h1.writer.apply(&late).unwrap(), ApplyOutcome::Fenced(2));
        assert_eq!(h2.writer.apply(&late).unwrap(), ApplyOutcome::Fenced(2));
    }

    #[test]
    fn an_unclaimed_log_fences_nothing() {
        // A single-writer deployment never claims an epoch, so every event
        // carries the default and nothing is ever dropped. This is the case
        // that must not regress: it is every existing deployment.
        let h = harness();
        for i in 0..5u64 {
            let out = h.writer.apply(&ev(i, put(&i.to_string()))).unwrap();
            assert!(matches!(out, ApplyOutcome::Applied(_)), "{out:?}");
        }
        assert_eq!(h.writer.stats().fenced, 0);
    }

    #[test]
    fn a_newer_leadership_fences_an_unclaimed_one() {
        // The upgrade path: a log that starts unclaimed and then has a leader
        // promoted into it. Events written before the promotion stand;
        // anything still unclaimed afterwards does not.
        let h = harness();
        h.writer.apply(&ev(0, put("before"))).unwrap();
        h.writer.apply(&ev_at(1, 5, "a", put("after"))).unwrap();
        let out = h.writer.apply(&ev(2, put("straggler"))).unwrap();

        assert_eq!(out, ApplyOutcome::Fenced(2));
        assert_eq!(h.index.indexed(), vec!["before", "after"]);
    }

    #[test]
    fn replaying_a_log_holding_fenced_records_is_not_an_error() {
        // This is the half of fencing that must stay quiet. A replay at
        // startup and a follower keeping up both come through here, and for
        // them a superseded leader's record is the ordinary thing that
        // happens, not a failure: a node that errored on one could never
        // start again over a log that had ever been written by a deposed
        // leader. Only the path that answers a client refuses -- see
        // `stamp_and_apply` in wagon-api.
        let h = harness();
        let batch = vec![
            ev_at(0, 10, "a", put("first")),
            ev_at(1, 20, "b", put("second")),
            // The deposed leader's record, in the log and unremovable.
            ev_at(2, 10, "a", put("stale")),
            ev_at(3, 20, "b", put("third")),
        ];

        let applied = h
            .writer
            .apply_batch(&batch)
            .expect("a fenced record must not fail the batch");

        assert_eq!(applied, 3, "the fenced record must not be counted applied");
        assert_eq!(h.index.indexed(), vec!["first", "second", "third"]);
        assert_eq!(h.writer.stats().fenced, 1);
        assert_eq!(
            h.writer.next_offset(),
            4,
            "the fence has to end up past the fenced record, or the next \
             good event is refused as a gap"
        );
    }

    #[test]
    fn a_fenced_writer_can_say_who_superseded_it() {
        // The caller that has to turn a fenced outcome into an error needs
        // the other epoch, and the outcome cannot carry it.
        let h = harness();
        h.writer.apply(&ev_at(0, 20, "b", put("theirs"))).unwrap();
        let out = h.writer.apply(&ev_at(1, 10, "a", put("mine"))).unwrap();

        assert_eq!(out, ApplyOutcome::Fenced(1));
        assert_eq!(
            h.writer.current_epoch(),
            Epoch {
                at: 20,
                by: "b".into()
            }
        );
        assert_eq!(h.writer.index_name(), "posts");
    }

    #[test]
    fn the_same_leader_writing_twice_is_not_fenced() {
        // The obvious way to get this wrong is a strict comparison that
        // fences a leader's own second write.
        let h = harness();
        for i in 0..10u64 {
            let out = h
                .writer
                .apply(&ev_at(i, 7, "a", put(&i.to_string())))
                .unwrap();
            assert!(
                matches!(out, ApplyOutcome::Applied(_)),
                "event {i}: {out:?}"
            );
        }
        assert_eq!(h.writer.stats().fenced, 0);
    }
}
