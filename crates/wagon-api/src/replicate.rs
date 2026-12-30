//! Getting a shard's writes onto the nodes holding its other copies.
//!
//! A replica is only worth having if it has the data, and the moment at
//! which it gets it decides what the cluster promises. Wagon ships a write to
//! every copy *before* answering the client, so a write that has been
//! acknowledged is on every copy that was reachable, and losing the primary
//! immediately afterwards does not lose the write. Elasticsearch makes the
//! same promise and pays the same latency for it; what it does differently
//! is read from replicas by preference, which is why a read there can
//! precede a write it followed.
//!
//! The protocol is deliberately not "send the write". It is "send the log
//! from where you are", and the replica answers with where it is now. That
//! single shape covers three cases that would otherwise be three mechanisms:
//!
//!   * the steady state, where the replica is one event behind;
//!   * a replica that missed a push while unreachable, which asks for the
//!     offset it is actually at and is sent everything since;
//!   * a replica that has just started, whose checkpoint says where it got
//!     to before it stopped.
//!
//! The sender never has to be right about where a replica is. It guesses,
//! the replica corrects it, and the correction is the same message as the
//! acknowledgement. Nothing is persisted about a peer, so nothing about a
//! peer can be stale.
//!
//! Two things the log cannot do. It cannot bring back a copy that wants
//! records it no longer has, or one whose contents belong to an earlier
//! history of the shard (see [`Lineage`]); that copy is sent the whole shard,
//! in the background. And it cannot settle who leads. A node that was down
//! while another took over comes back believing it leads, so every push says
//! which placement it was sent under, and the receiver answers with its own
//! when that is newer.
//!
//! What this does not do is decide *when* a replica should take over.
//! Reads fail over on their own -- any copy can answer one -- but a
//! replica that started accepting writes while the primary was merely
//! unreachable would be a second primary, and the two would diverge.
//! Choosing between them safely needs agreement among a majority, and
//! nothing in this file has it.
//!
//! Taking over is therefore asked for from outside, through
//! `POST /v1/_cluster/promote` (see [`crate::routes`]), which rotates the
//! new leader to the front of the shard's copy list and refuses while the
//! old one still answers. Under Kubernetes the operator makes that call
//! automatically, which is safe because it is leader-elected through a
//! Lease and so is borrowing etcd's agreement rather than inventing one.

use crate::engine::{CopyAt, Lineage, SenderFields};
use crate::error::{ApiError, ApiResult};
use crate::relocate::{self, Manifest};
use crate::routes::{blocking, AppState};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wagon_core::schema::{FieldDef, ShardNodes};
use wagon_core::{IndexSchema, LogOffset, WagonError, WriteEvent};

/// How many events one push carries. A catch-up after an outage walks the
/// log in chunks of this rather than trying to send it all at once.
const BATCH: usize = 512;

/// And how many bytes of them, give or take the last event.
const BATCH_BYTES: usize = 8 * 1024 * 1024;

/// How many chunks one write may spend catching a replica up before giving
/// up and leaving the rest to the background.
///
/// A replica that is far behind must not make an unrelated client's write
/// wait for the whole backlog.
const MAX_CHUNKS: usize = 8;

/// How long a peer that did not answer is left out of writes.
///
/// A process that is gone refuses the connection at once, and trying again
/// costs nothing. A machine that is gone says nothing at all, and every write
/// would wait out the attempt.
const REST: Duration = Duration::from_secs(5);

/// How long it takes to fail for a peer to be one of those.
const SILENCE: Duration = Duration::from_secs(1);

/// How often the background pass looks at every replicated index.
const PASS_EVERY: Duration = Duration::from_secs(5);

/// How many times one background attempt sends whole shards to a peer before
/// leaving it to the next.
const MAX_COPIES: usize = 3;

/// A placement and which one it is. See [`IndexSchema::placement_supersedes`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Placement {
    pub version: u64,
    pub nodes: Option<ShardNodes>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Push {
    /// The node these events came from, which is the one whose shards the
    /// receiver holds replicas of.
    pub from_node: String,
    /// The sender's name for the log they came out of.
    pub stream: String,
    /// May be empty: an empty push is how a sender asks where a replica is
    /// without assuming anything.
    pub events: Vec<WriteEvent>,
    /// Whether the client asked for the write to be visible immediately.
    ///
    /// Carried through rather than left to the replica's own commit
    /// cadence, because `refresh=true` means "I will look for this next",
    /// and a copy that has the document but has not committed it answers
    /// exactly as though it never got it. The cost is a commit per
    /// refreshed write on every copy, which is what the caller asked for by
    /// asking for a refresh.
    #[serde(default)]
    pub refresh: bool,
    /// The placement the sender goes by. Absent from a node older than this.
    #[serde(default)]
    pub placement: Option<Placement>,
    /// The shards the events are for, and for a copy that starts here the
    /// history it is to be a copy of. Absent means every shard the receiver
    /// follows the sender for.
    #[serde(default)]
    pub shards: Option<BTreeMap<usize, Option<Lineage>>>,
    /// [`IndexSchema::fields_digest`] of the sender's schema.
    #[serde(default)]
    pub fields_digest: Option<String>,
    /// The fields themselves, once the receiver has said it needs them.
    #[serde(default)]
    pub fields: Option<Vec<FieldDef>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pushed {
    /// The offset the replica wants next. Authoritative.
    pub next: LogOffset,
    /// The same for each shard. Absent from a node older than this.
    #[serde(default)]
    pub shards: Option<BTreeMap<usize, CopyAt>>,
    /// The receiver's schema, when its placement is newer than the sender's.
    /// Nothing was applied.
    #[serde(default)]
    pub newer: Option<Box<IndexSchema>>,
    /// The sender's index has other fields than the receiver's copy of it.
    /// Nothing was applied: a document with a field the copy does not know is
    /// one it would drop.
    #[serde(default)]
    pub wants_fields: bool,
}

/// Why a peer is not up to date.
#[derive(Debug)]
enum Trouble {
    /// It could not be reached, or refused.
    Peer(String),
    /// It knows a newer placement, which this node now has too.
    Superseded,
}

impl From<String> for Trouble {
    fn from(e: String) -> Self {
        Trouble::Peer(e)
    }
}

/// What a catch-up left to be done.
#[derive(Debug, Default)]
struct Rest {
    /// Shards the log cannot bring up to date.
    copies: Vec<usize>,
    /// Whether the log has more to send.
    behind: bool,
}

/// What this node knows about the nodes it replicates to.
#[derive(Default)]
pub struct Replicas {
    /// The placement every other node was last known to go by, by index.
    agreed: Mutex<HashMap<String, u64>>,
    /// Peers left out of writes until then.
    resting: Mutex<HashMap<String, Instant>>,
    /// The index and peer of every background catch-up under way.
    busy: Mutex<HashSet<(String, String)>>,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
}

impl Replicas {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Stop what runs in the background. It holds the engine, and the engine
    /// holds the data directory.
    pub fn stop(&self) {
        for task in self.tasks.lock().drain(..) {
            task.abort();
        }
    }

    fn rests(&self, url: &str) -> bool {
        let resting = self.resting.lock();
        resting
            .get(url)
            .is_some_and(|until| Instant::now() < *until)
    }

    fn agreed_on(&self, index: &str, version: u64) -> bool {
        self.agreed.lock().get(index) == Some(&version)
    }

    /// Ask the other nodes again before the next write to this index.
    pub(crate) fn ask_again(&self, index: &str) {
        self.agreed.lock().remove(index);
    }

    pub(crate) fn track(&self, task: tokio::task::AbortHandle) {
        let mut tasks = self.tasks.lock();
        tasks.retain(|t| !t.is_finished());
        tasks.push(task);
    }
}

/// Ship everything the replicas of this index's shards have not got.
///
/// A peer that could not be reached is logged and skipped: the write is
/// already durable here, and failing it would throw away work the client has
/// been told nothing about yet. A peer that knows better who leads is another
/// matter, and is the one error this returns.
pub async fn after_write(
    state: &AppState,
    index: &str,
    authorization: Option<&str>,
    refresh: bool,
) -> Result<(), WagonError> {
    let peers = match state.engine.replication_peers(index) {
        Ok(peers) if peers.is_empty() => return Ok(()),
        Ok(peers) => peers,
        Err(e) => {
            // The index is gone, or was never there. The write path has
            // already said so to the client; there is nothing to replicate.
            tracing::debug!(index, error = %e, "no replication for this index");
            return Ok(());
        }
    };
    let sends = peers
        .iter()
        .filter(|url| !resting(state, index, url))
        .map(|url| async move {
            let sent = catch_up_all(state, index, url, authorization, refresh, MAX_CHUNKS).await;
            match sent {
                Ok(rest) if rest.copies.is_empty() && !rest.behind => Ok(()),
                Ok(_) => {
                    bring_back_later(state, index, url, authorization);
                    Ok(())
                }
                Err(Trouble::Superseded) => Err(()),
                Err(Trouble::Peer(e)) => {
                    tracing::warn!(index, peer = %url, error = %e,
                        "a replica did not take this write; it stays behind until it can");
                    keep_nothing_for(state, index, url);
                    Ok(())
                }
            }
        });
    let results = futures::future::join_all(sends).await;
    if results.iter().any(Result::is_err) {
        return Err(WagonError::NotLeader(format!(
            "another node has taken over shards of index `{index}` that this node wrote to \
             just now, and does not have the write. This node has the new placement; send the \
             request again"
        )));
    }
    Ok(())
}

/// Whether a peer is left out for now, and then nothing is kept for it either.
fn resting(state: &AppState, index: &str, url: &str) -> bool {
    let rests = state.replicas.rests(url);
    if rests {
        keep_nothing_for(state, index, url);
    }
    rests
}

/// Let go of the log that was kept for a peer. A node that is gone would
/// otherwise fill this one's disk.
fn keep_nothing_for(state: &AppState, index: &str, url: &str) {
    for stream in state.engine.log_streams(index).unwrap_or_default() {
        state.engine.copy_wants(index, url, &stream, None);
    }
}

/// Send one peer everything it is missing on every stream.
async fn catch_up_all(
    state: &AppState,
    index: &str,
    url: &str,
    authorization: Option<&str>,
    refresh: bool,
    chunks: usize,
) -> Result<Rest, Trouble> {
    let streams = state.engine.log_streams(index).map_err(|e| e.to_string())?;
    let mut rest = Rest::default();
    for stream in &streams {
        let left = catch_up(state, index, url, stream, authorization, refresh, chunks).await?;
        rest.copies.extend(left.copies);
        rest.behind |= left.behind;
    }
    rest.copies.sort_unstable();
    rest.copies.dedup();
    Ok(rest)
}

/// Send one peer everything it is missing on one stream.
async fn catch_up(
    state: &AppState,
    index: &str,
    url: &str,
    stream: &str,
    authorization: Option<&str>,
    refresh: bool,
    chunks: usize,
) -> Result<Rest, Trouble> {
    // Ask rather than assume. An empty push costs one round trip and makes
    // every other case the same case.
    let asked = tell(
        state,
        index,
        url,
        stream,
        Vec::new(),
        None,
        authorization,
        false,
    )
    .await?;
    let mut rest = Rest::default();
    let mut next = asked.next;
    let mut shards = None;
    let wants = |next| state.engine.copy_wants(index, url, stream, next);
    if let Some(at) = asked.shards {
        // Before the log is looked at, so that what is found there stays.
        wants(at.values().map(|at| at.next).min());
        // Read after the answer. What the peer has came out of this log, so
        // it can only be past the end if the log has lost something since.
        let feed = state
            .engine
            .feeds(index, url, stream)
            .map_err(|e| e.to_string())?;
        let mut fed = BTreeMap::new();
        next = LogOffset::MAX;
        for shard in feed.shards.keys() {
            let Some(at) = at.get(shard) else {
                return Err(Trouble::Peer(format!(
                    "it holds no copy of shard {shard}, and the placement says it does"
                )));
            };
            if !feed.reaches(*shard, at) {
                rest.copies.push(*shard);
                continue;
            }
            let start = feed.starts(*shard, at) && at.lineage.is_none();
            let lineage = feed.shards[shard].clone().filter(|_| start);
            fed.insert(*shard, lineage);
            next = next.min(at.next);
        }
        if fed.is_empty() {
            wants(None);
            return Ok(rest);
        }
        shards = Some(fed);
    }
    wants(Some(next));

    for _ in 0..chunks {
        let (engine, name, of) = (state.engine.clone(), index.to_string(), stream.to_string());
        let events = blocking(move || engine.log_batch(&name, &of, next, BATCH).map(by_bytes))
            .await
            .map_err(|e| format!("reading this node's log from {next}: {}", e.0))?;
        if events.is_empty() {
            return Ok(rest);
        }
        let sent = events.len();
        let to = shards.clone();
        let answered = tell(
            state,
            index,
            url,
            stream,
            events,
            to,
            authorization,
            refresh,
        )
        .await?;
        if answered.next <= next {
            // The replica did not move. Sending the same events again would
            // spin, and the reason it did not move is its own to report.
            return Err(Trouble::Peer(format!(
                "sent {sent} event(s) from offset {next} and the replica still wants \
                 {}: it is not applying what it is given",
                answered.next
            )));
        }
        next = answered.next;
        wants(Some(next));
    }
    rest.behind = true;
    Ok(rest)
}

/// As many of these events as one push should carry, and always one.
fn by_bytes(mut events: Vec<WriteEvent>) -> Vec<WriteEvent> {
    let mut bytes = 0;
    let fits = events.iter().take_while(|event| {
        let before = bytes;
        bytes += serde_json::to_vec(event).map_or(0, |b| b.len());
        before < BATCH_BYTES
    });
    let fits = fits.count();
    events.truncate(fits);
    events
}

#[allow(clippy::too_many_arguments)]
async fn tell(
    state: &AppState,
    index: &str,
    url: &str,
    stream: &str,
    events: Vec<WriteEvent>,
    shards: Option<BTreeMap<usize, Option<Lineage>>>,
    authorization: Option<&str>,
    refresh: bool,
) -> Result<Pushed, Trouble> {
    let mine = state.engine.schema_of(index).map_err(|e| e.to_string())?;
    let mut push = Push {
        from_node: state.peers.node_id().to_string(),
        stream: stream.to_string(),
        events,
        refresh,
        placement: Some(Placement {
            version: mine.placement_version,
            nodes: mine.shard_nodes.clone(),
        }),
        shards,
        fields_digest: Some(mine.fields_digest()),
        fields: None,
    };
    let path = format!("/_internal/{index}/_replicate");
    let pushed = loop {
        let body =
            serde_json::to_vec(&push).map_err(|e| format!("encoding a replication push: {e}"))?;
        let bytes = send(state, url, &path, body.into(), authorization).await?;
        let pushed: Pushed = serde_json::from_slice(&bytes)
            .map_err(|e| format!("a replica answered with something unreadable: {e}"))?;
        if !pushed.wants_fields {
            break pushed;
        }
        if push.fields.is_some() {
            return Err(Trouble::Peer(
                "it does not take the fields of this index".into(),
            ));
        }
        push.fields = Some(mine.fields.clone());
    };
    if let Some(newer) = pushed.newer {
        adopt(state, index, *newer)
            .await
            .map_err(|e| e.to_string())?;
        return Err(Trouble::Superseded);
    }
    Ok(pushed)
}

async fn send(
    state: &AppState,
    url: &str,
    path: &str,
    body: Bytes,
    authorization: Option<&str>,
) -> Result<Bytes, String> {
    let started = Instant::now();
    let sent = state
        .peers
        .forward(url, path, None, body, "application/json", authorization)
        .await;
    let mut resting = state.replicas.resting.lock();
    let (status, bytes) = sent.inspect_err(|_| {
        if started.elapsed() >= SILENCE {
            resting.insert(url.to_string(), Instant::now() + REST);
        }
    })?;
    resting.remove(url);
    if !status.is_success() {
        return Err(format!(
            "answered {status}: {}",
            String::from_utf8_lossy(&bytes)
        ));
    }
    Ok(bytes)
}

/// Go by the placement another node has, which is newer than this one's.
async fn adopt(state: &AppState, index: &str, newer: IndexSchema) -> Result<(), WagonError> {
    if let Some(why) = state.relocations.frozen_for(index) {
        // This node is the source of a move that has told the target and not
        // yet the others, who still send their searches here. It is told last.
        return Err(WagonError::NotLeader(why));
    }
    tracing::warn!(
        index,
        version = newer.placement_version,
        "who leads the shards of this index changed while this node was away"
    );
    let nodes = newer.shard_nodes.unwrap_or(ShardNodes::Single(Vec::new()));
    crate::routes::go_by(state, index, newer.placement_version, nodes)
        .await
        .map(|_| ())
        .map_err(|e| {
            tracing::error!(index, error = %e.0, "could not go by the new placement");
            e.0
        })
}

/// Before a write, make sure that no other node has a newer placement.
///
/// Asked until every node the placement names has answered, once per placement.
/// The others are asked with them, because a shard may have moved to one, but
/// not waited for: most of them have never heard of the index.
/// Until then a node that was replaced while it was down cannot tell, and would
/// take writes the rest of the cluster never sees. A node that does not answer
/// does not stop the write: with one of two nodes down there would be none.
async fn agree(state: &AppState, index: &str, authorization: Option<&str>) {
    // Twice, because the answer to the first may be a placement with nodes in
    // it that have not been asked.
    for _ in 0..2 {
        let Ok(peers) = state.engine.placement_peers(index) else {
            return;
        };
        if peers.is_empty() {
            return;
        }
        let version = match state.engine.schema_of(index) {
            Ok(schema) => schema.placement_version,
            Err(_) => return,
        };
        if state.replicas.agreed_on(index, version) {
            return;
        }
        let stream = match state.engine.log_streams(index) {
            Ok(streams) => streams.into_iter().next().unwrap_or_default(),
            Err(_) => return,
        };
        let asked = peers.iter().map(|(url, _)| {
            let stream = &stream;
            async move {
                if state.replicas.rests(url) {
                    return Err(Trouble::Peer("it did not answer just now".into()));
                }
                tell(
                    state,
                    index,
                    url,
                    stream,
                    Vec::new(),
                    None,
                    authorization,
                    false,
                )
                .await
            }
        });
        let answers = futures::future::join_all(asked).await;
        let superseded = answers
            .iter()
            .any(|a| matches!(a, Err(Trouble::Superseded)));
        let named = peers.iter().zip(&answers).filter(|((_, named), _)| *named);
        if !superseded && named.into_iter().all(|(_, answer)| answer.is_ok()) {
            let mut known = state.replicas.agreed.lock();
            known.insert(index.to_string(), version);
            return;
        }
        if !superseded {
            return;
        }
    }
}

// ---------------------------------------------------- in the background ---

/// Keep every copy up to date whether or not anything is written.
///
/// Without credentials of its own a node can only do this where none are asked
/// for. Elsewhere it is done with the credentials of the writes that find a
/// copy behind, and a copy nobody writes to waits.
pub fn start(state: &AppState) {
    if !state.auth.is_open() {
        return;
    }
    let of = state.clone();
    let pass = tokio::spawn(async move {
        loop {
            let indices = of.engine.list_indices().unwrap_or_default();
            for index in indices {
                of.replicas.ask_again(&index);
                agree(&of, &index, None).await;
                for url in of.engine.replication_peers(&index).unwrap_or_default() {
                    if !resting(&of, &index, &url) {
                        bring_back(&of, &index, &url, None).await;
                    }
                }
            }
            tokio::time::sleep(PASS_EVERY).await;
        }
    });
    state.replicas.track(pass.abort_handle());
}

fn bring_back_later(state: &AppState, index: &str, url: &str, authorization: Option<&str>) {
    let (of, index, url) = (state.clone(), index.to_string(), url.to_string());
    let authorization = authorization.map(ToString::to_string);
    let task = tokio::spawn(async move {
        bring_back(&of, &index, &url, authorization.as_deref()).await;
    });
    state.replicas.track(task.abort_handle());
}

/// Whoever holds it is the one that brings this peer's copy back.
struct Busy<'a>(&'a Replicas, (String, String));

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.busy.lock().remove(&self.1);
    }
}

/// The copies staged for a peer, given up when it is done or stopped.
struct Staged<'a>(&'a AppState, &'a str, Vec<String>);

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        for token in &self.2 {
            self.0.engine.end_copy(self.1, token);
        }
    }
}

/// Bring a peer's copies up to date however far behind they are.
async fn bring_back(state: &AppState, index: &str, url: &str, authorization: Option<&str>) {
    let key = (index.to_string(), url.to_string());
    if !state.replicas.busy.lock().insert(key.clone()) {
        return;
    }
    let _busy = Busy(&state.replicas, key);
    let mut staged = Staged(state, index, Vec::new());
    let failed = |e: String| {
        keep_nothing_for(state, index, url);
        tracing::warn!(index, peer = %url, error = %e, "a replica is behind and stays behind");
    };
    for round in 0.. {
        let rest = match catch_up_all(state, index, url, authorization, false, usize::MAX).await {
            Ok(rest) => rest,
            Err(Trouble::Superseded) => return,
            Err(Trouble::Peer(e)) => return failed(e),
        };
        if rest.copies.is_empty() {
            return;
        }
        if round == MAX_COPIES {
            return failed(format!("shards {:?} do not hold after a copy", rest.copies));
        }
        for shard in rest.copies {
            let token = uuid::Uuid::new_v4().to_string();
            staged.2.push(token.clone());
            if let Err(e) = copy_shard(state, index, url, shard, &token, authorization).await {
                return failed(format!("copying shard {shard}: {e}"));
            }
        }
    }
}

/// Send a peer everything a shard holds.
async fn copy_shard(
    state: &AppState,
    index: &str,
    url: &str,
    shard: usize,
    token: &str,
    authorization: Option<&str>,
) -> Result<(), String> {
    let (engine, name, id) = (state.engine.clone(), index.to_string(), token.to_string());
    let copy = blocking(move || engine.stage_copy(&name, shard, &id))
        .await
        .map_err(|e| e.0.to_string())?;
    tracing::info!(index, shard, peer = %url, bytes = copy.manifest.total_bytes,
        "sending a whole shard to a replica the log cannot bring up to date");
    let to = format!("/_internal/{index}/_copy/{shard}/{token}");
    for file in &copy.manifest.files {
        let mut offset = 0;
        // Once for an empty file, which has to be there all the same.
        loop {
            let path = copy.dir.join(&file.path);
            let bytes =
                blocking(move || relocate::read_range(&path, offset, relocate::CHUNK_BYTES))
                    .await
                    .map_err(|e| e.0.to_string())?;
            let mut body = serde_json::to_vec(&Piece {
                path: file.path.clone(),
                offset,
            })
            .map_err(|e| e.to_string())?;
            body.push(b'\n');
            body.extend_from_slice(&bytes);
            send(state, url, &to, body.into(), authorization).await?;
            offset += bytes.len() as u64;
            if offset >= file.len || bytes.is_empty() {
                break;
            }
        }
    }
    let whole = Whole {
        from_node: state.peers.node_id().to_string(),
        lineage: copy.lineage,
        manifest: copy.manifest,
    };
    let body = serde_json::to_vec(&whole).map_err(|e| e.to_string())?;
    let path = format!("{to}/_install");
    send(state, url, &path, body.into(), authorization).await?;
    Ok(())
}

// ------------------------------------------------------- the other side ---

/// Part of a file of a shard, on a line of its own before the bytes.
#[derive(Debug, Serialize, Deserialize)]
struct Piece {
    /// Relative to the shard.
    path: String,
    offset: u64,
}

/// What the pieces add up to.
#[derive(Debug, Serialize, Deserialize)]
pub struct Whole {
    from_node: String,
    lineage: Option<Lineage>,
    manifest: Manifest,
}

/// Where the pieces of one copy are put together.
fn incoming(
    state: &AppState,
    index: &str,
    shard: usize,
    token: &str,
) -> ApiResult<std::path::PathBuf> {
    let plain = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    };
    let dir = state
        .engine
        .data_dir()
        .filter(|_| plain(index) && plain(token));
    let dir = dir.ok_or_else(|| ApiError::bad_request("there is nowhere to put this copy"))?;
    let dir = dir.join(relocate::WORK_DIR).join("in").join(index);
    Ok(dir.join(shard.to_string()).join(token))
}

/// `POST /_internal/{index}/_copy/{shard}/{token}`: part of a shard.
pub async fn receive_piece(
    State(state): State<AppState>,
    Path((index, shard, token)): Path<(String, usize, String)>,
    body: Bytes,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let dir = incoming(&state, &index, shard, &token)?;
    let schema = state.engine.schema_of(&index)?;
    let me = state.peers.node_id();
    let nodes = schema.shard_nodes.as_ref();
    if !nodes.is_some_and(|n| n.copies(shard).iter().skip(1).any(|n| n == me)) {
        return Err(ApiError::bad_request(format!(
            "node `{me}` keeps no copy of shard {shard} of index `{index}`"
        )));
    }
    let line = body.iter().position(|b| *b == b'\n').unwrap_or(body.len());
    let piece: Piece = serde_json::from_slice(&body[..line])
        .map_err(|e| ApiError::bad_request(format!("which part of which file: {e}")))?;
    let bytes = body.slice((line + 1).min(body.len())..);
    blocking(move || {
        use std::io::{Seek, SeekFrom, Write};
        if !dir.is_dir() {
            // One at a time. Any other was given up by its sender.
            if let Some(others) = dir.parent() {
                wagon_core::fsutil::remove_dir_all(others)?;
            }
        }
        let path = relocate::safe_join(&dir, &piece.path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(piece.offset == 0)
            .open(&path)?;
        file.seek(SeekFrom::Start(piece.offset))?;
        file.write_all(&bytes)?;
        Ok(())
    })
    .await?;
    Ok(axum::Json(serde_json::json!({"acknowledged": true})))
}

/// `POST /_internal/{index}/_copy/{shard}/{token}/_install`: that was all.
pub async fn install(
    State(state): State<AppState>,
    Path((index, shard, token)): Path<(String, usize, String)>,
    axum::Json(whole): axum::Json<Whole>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    let dir = incoming(&state, &index, shard, &token)?;
    let engine = state.engine.clone();
    blocking(move || {
        let (from, lineage) = (&whole.from_node, whole.lineage.as_ref());
        let installed = relocate::verify(&dir, &whole.manifest)
            .and_then(|()| engine.install_copy(&index, shard, from, lineage, &dir));
        let _ = std::fs::remove_dir_all(&dir);
        installed?;
        tracing::info!(%index, shard, leader = %from, "replaced this node's copy of a shard");
        Ok(())
    })
    .await?;
    Ok(axum::Json(serde_json::json!({"acknowledged": true})))
}

/// `POST /_internal/{index}/_replicate`: take a primary's events.
pub async fn receive(
    State(state): State<AppState>,
    Path(index): Path<String>,
    headers: axum::http::HeaderMap,
    axum::Json(push): axum::Json<Push>,
) -> ApiResult<axum::Json<Pushed>> {
    if push.from_node == state.peers.node_id() {
        // A node replicating to itself means the placement names it as both
        // the primary and a replica of one shard, which the schema check
        // refuses -- so this is a loop, and answering it would hide one.
        return Err(ApiError::from(WagonError::BadRequest(format!(
            "node `{}` was sent a replication push naming itself as the source",
            state.peers.node_id()
        ))));
    }
    if let Some(theirs) = &push.placement {
        let mine = state.engine.schema_of(&index)?;
        let mut as_theirs = mine.clone();
        as_theirs.placement_version = theirs.version;
        as_theirs.shard_nodes = theirs.nodes.clone();
        if mine.placement_supersedes(&as_theirs) {
            return Ok(axum::Json(Pushed {
                newer: Some(Box::new(mine)),
                ..Pushed::default()
            }));
        }
        if as_theirs.placement_supersedes(&mine) {
            // Asked for rather than taken from the push. Anyone who may write
            // to the index can send one, and who leads it is not theirs to
            // say. The answer comes from the address this node was given for
            // that peer.
            let peers = state.engine.peer_nodes();
            let url = peers.into_iter().find(|(node, _)| *node == push.from_node);
            let Some((_, url)) = url else {
                return Err(ApiError::bad_request(format!(
                    "node `{}` has a newer placement of index `{index}` and is not a peer of \
                     this node, so it cannot be asked for it",
                    push.from_node
                )));
            };
            let auth = crate::forward::Peers::authorization(&headers);
            let (of, stream) = (&push.stream, auth.as_deref());
            if let Err(Trouble::Peer(e)) =
                tell(&state, &index, &url, of, Vec::new(), None, stream, false).await
            {
                return Err(ApiError(WagonError::Internal(format!(
                    "asking node `{}` for its placement: {e}",
                    push.from_node
                ))));
            }
        }
    }
    let engine = state.engine.clone();
    let pushed = blocking(move || {
        let follows = |engine: &Arc<dyn crate::engine::Engine>| {
            engine.copies_at(&index, &push.from_node, &push.stream)
        };
        let under = SenderFields {
            digest: push.fields_digest.as_deref(),
            fields: push.fields.as_deref(),
        };
        let differs = !under.fit(&engine.schema_of(&index)?);
        let wants_fields = || Pushed {
            wants_fields: true,
            ..Pushed::default()
        };
        // Only of a node this one follows. Any other may be the one that is
        // out of date.
        if differs && !follows(&engine)?.is_empty() {
            let Some(fields) = &push.fields else {
                return Ok(wants_fields());
            };
            engine.follow_fields(&index, &push.from_node, fields.clone())?;
        }
        let mut next = 0;
        // Asking only, and there may be nothing here that follows that node.
        if !push.events.is_empty() || push.placement.is_none() {
            for (shard, lineage) in push.shards.iter().flatten() {
                if let Some(lineage) = lineage {
                    engine.start_copy(&index, *shard, lineage)?;
                }
            }
            let only: Option<Vec<usize>> =
                push.shards.as_ref().map(|s| s.keys().copied().collect());
            let applied = engine.apply_replicated(
                &index,
                &push.from_node,
                &push.stream,
                &push.events,
                only.as_deref(),
                &under,
                push.refresh,
            )?;
            match applied {
                Some(at) => next = at,
                None => return Ok(wants_fields()),
            }
        }
        Ok(Pushed {
            next,
            shards: Some(engine.copies_at(&index, &push.from_node, &push.stream)?),
            newer: None,
            wants_fields: false,
        })
    })
    .await?;
    Ok(axum::Json(pushed))
}

/// Add fields to an index, on every node that keeps it.
///
/// They are added where the index is led and the copies are told from there,
/// before any document that uses them. Added on whichever node was asked, they
/// would be on that node alone, and the others would drop what they could not
/// place.
///
/// Returns the fields the index has then. A field that was only `guessed`,
/// from a value in a document, gives way to one of that name that is there
/// already: this node may not have heard of it yet, or another document came
/// first.
pub(crate) async fn add_fields(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    index: &str,
    fields: Vec<FieldDef>,
    guessed: bool,
) -> ApiResult<Vec<FieldDef>> {
    let authorization = crate::forward::Peers::authorization(headers);
    let authorization = authorization.as_deref();
    // This may have come from another node, which the routes do not hold off
    // while a shard moves. One added after the shard was copied would stay
    // behind.
    let _ticket = state
        .relocations
        .admit(index)
        .map_err(|why| ApiError(WagonError::NotLeader(why)))?;
    agree(state, index, authorization).await;
    let schema = state.engine.schema_of(index)?;
    let leader = schema.node_of(0).unwrap_or(state.peers.node_id());
    let forwarded = crate::forward::Peers::already_forwarded(headers).is_some();
    // An index of several shards takes no new fields, wherever it is asked.
    if schema.shards <= 1 && leader != state.peers.node_id() && !forwarded {
        let peers = state.engine.peer_nodes();
        let url = peers.into_iter().find(|(node, _)| node == leader);
        let Some((_, url)) = url else {
            return Err(ApiError(WagonError::Internal(format!(
                "index `{index}` is led by node `{leader}`, which this node has no address for"
            ))));
        };
        let body = serde_json::to_vec(&Fields { fields, guessed })
            .map_err(|e| WagonError::Internal(e.to_string()))?;
        let path = format!("/_internal/{index}/_fields");
        let sent = state.peers.forward(
            &url,
            &path,
            None,
            body.into(),
            "application/json",
            authorization,
        );
        let (status, body) = sent.await.map_err(WagonError::Internal)?;
        if status.is_success() {
            let now: Fields = serde_json::from_slice(&body)
                .map_err(|e| WagonError::Internal(format!("what node `{leader}` answered: {e}")))?;
            return Ok(now.fields);
        }
        let answer: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        let message = answer["error"]["message"]
            .as_str()
            .or(answer["error"]["reason"].as_str())
            .unwrap_or("it gave no reason");
        let message = format!("adding fields on node `{leader}`: {message}");
        return Err(ApiError(if status.is_client_error() {
            WagonError::BadRequest(message)
        } else {
            WagonError::Internal(message)
        }));
    }
    let (engine, name) = (state.engine.clone(), index.to_string());
    blocking(move || loop {
        let known = engine.schema_of(&name)?.fields;
        let mut new = fields.clone();
        if guessed {
            new.retain(|f| known.iter().all(|k| k.name != f.name));
        }
        match engine.add_fields(&name, new) {
            // Another document's guess may have come between the two.
            Err(_) if guessed && engine.schema_of(&name)?.fields != known => {}
            other => return other,
        }
    })
    .await?;
    after_write(state, index, authorization, false).await?;
    Ok(state.engine.schema_of(index)?.fields)
}

/// What `_fields` is sent, and what it answers.
#[derive(Debug, Serialize, Deserialize)]
pub struct Fields {
    fields: Vec<FieldDef>,
    #[serde(default)]
    guessed: bool,
}

/// `POST /_internal/{index}/_fields`: add these, because this node leads it.
pub async fn receive_fields(
    State(state): State<AppState>,
    Path(index): Path<String>,
    headers: axum::http::HeaderMap,
    axum::Json(new): axum::Json<Fields>,
) -> ApiResult<axum::Json<Fields>> {
    let fields = add_fields(&state, &headers, &index, new.fields, new.guessed).await?;
    Ok(axum::Json(Fields {
        fields,
        guessed: false,
    }))
}

/// Wait for a write to reach the other copies before answering the client.
///
/// A layer rather than a call in each write handler, because there are a
/// dozen write handlers across two API surfaces and the one that got missed
/// would be the one that lost data. The route table in `wagon-auth` already
/// says which requests write; this reuses that answer rather than keeping a
/// second list that could disagree with it.
///
/// Only successful writes are shipped. A refused write changed nothing, and
/// a failed one has already told the client so.
pub async fn layer(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let refresh = request
        .uri()
        .query()
        .is_some_and(|q| q.split('&').any(|p| p == "refresh=true" || p == "refresh"));
    let authorization = crate::forward::Peers::authorization(request.headers());
    let authorization = authorization.as_deref();
    // A push from one node to another is already replication, and shipping
    // it on would be a replica replicating its replica. Every other
    // node-to-node request is exempt for the same reason -- it is a part of
    // a request whose own node will replicate it.
    //
    // Deliberately *not* exempt: an ordinary write forwarded here because
    // this node leads the shard. That request arrives with a
    // forwarded-by header and it is exactly the one that must be
    // replicated, since this node is the only one that will apply it.
    let path = request.uri().path();
    let wrote = if path.starts_with("/_internal/") {
        Wrote::Nothing
    } else {
        wrote_to(request.method().as_str(), path)
    };
    let several = matches!(wrote, Wrote::Several);
    let touched = match wrote {
        Wrote::Nothing => return next.run(request).await,
        Wrote::Index(index) => vec![index],
        // A bulk request that names its index per line. Which indices it
        // touches is in a body this layer hands on, so every replicated index
        // is brought up to date -- each is one round trip that finds nothing
        // when nothing changed.
        Wrote::Several => state.engine.list_indices().unwrap_or_default(),
    };
    for index in &touched {
        agree(&state, index, authorization).await;
    }

    let response = next.run(request).await;
    if !response.status().is_success() {
        return response;
    }
    let touched = if several {
        // It may have made one.
        state.engine.list_indices().unwrap_or_default()
    } else {
        touched
    };
    for index in touched {
        if let Err(e) = after_write(&state, &index, authorization, refresh).await {
            return ApiError(e).into_response();
        }
    }
    response
}

enum Wrote {
    Nothing,
    Index(String),
    Several,
}

fn wrote_to(method: &str, path: &str) -> Wrote {
    use wagon_auth::policy::Action;
    use wagon_auth::request::{required, Required};
    match required(method, path) {
        Some(Required::Action(Action::Write(index))) => Wrote::Index(index),
        Some(Required::Action(Action::WriteAny)) => Wrote::Several,
        _ => Wrote::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_write_routes_are_the_ones_that_replicate() {
        assert!(matches!(
            wrote_to("POST", "/v1/indices/posts/_bulk"),
            Wrote::Index(ref i) if i == "posts"
        ));
        assert!(matches!(
            wrote_to("DELETE", "/v1/indices/posts/_doc/1"),
            Wrote::Index(ref i) if i == "posts"
        ));
        assert!(matches!(
            wrote_to("POST", "/v1/indices/posts/_update"),
            Wrote::Index(ref i) if i == "posts"
        ));
        assert!(matches!(
            wrote_to("POST", "/posts/_doc"),
            Wrote::Index(ref i) if i == "posts"
        ));
        assert!(matches!(wrote_to("POST", "/_bulk"), Wrote::Several));
    }

    #[test]
    fn a_read_does_not_replicate() {
        // Shipping the log after a search would turn every query into a
        // round trip to every replica.
        for (method, path) in [
            ("POST", "/v1/indices/posts/_search"),
            ("GET", "/v1/indices"),
            ("GET", "/healthz"),
            ("GET", "/metrics"),
            ("POST", "/posts/_search"),
        ] {
            assert!(
                matches!(wrote_to(method, path), Wrote::Nothing),
                "{method} {path} should not trigger replication"
            );
        }
    }
}
