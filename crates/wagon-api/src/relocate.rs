//! Moving one shard's data from the node that holds it to a node that does
//! not.
//!
//! Until this existed a cluster could not be grown or shrunk. Placement is
//! `shard_nodes` in the schema, and both of the things that change it --
//! `POST /v1/_cluster/promote` and `PUT /v1/indices/{index}/_schema` -- only
//! change *which existing copy leads*. A node named for a shard it does not
//! hold opens an empty one, so adding a node and giving it work meant
//! losing the work.
//!
//! What this module adds is the missing half: the shard's files travel, and
//! the placement changes only once they have arrived.
//!
//! # The one decision everything else follows from
//!
//! A Tantivy index directory copied while it is being written to is not a
//! consistent snapshot. There are three ways out of that and this takes the
//! simplest one: **the source stops accepting writes for the index while
//! its shard is copied, and says so.** A write that arrives during a move
//! is refused with `409 not_leader` naming the move; it is never taken and
//! silently dropped.
//!
//! The alternatives are a snapshot plus a catch-up from the log, and a
//! two-phase handover where the source forwards the tail. Both are
//! live-move designs, both are right, and both are considerably easier to
//! get subtly wrong than to write -- a lost tail looks exactly like a
//! successful move until somebody searches for the document. A cold move
//! that refuses writes loudly is worth more than a warm one that loses
//! them, so this is the cold one, and [`Relocations`] is what makes the
//! refusal exact rather than approximate: the freeze goes on, and then the
//! snapshot waits until every write already inside a handler has finished.
//!
//! # What travels, and how
//!
//! What travels is exactly a [`wagon_snapshot::LocalSnapshotter`] snapshot --
//! the same artefact object replication publishes to a bucket and the same
//! one a backup copies into a repository. It is consistent by construction:
//! the snapshotter takes every apply gate, commits the index, persists all
//! three stores and reads the log offsets inside that one critical section.
//!
//! How it travels is a pull over the peer HTTP channel the cluster already
//! uses, and that is the one new mechanism here. The bucket-mediated path
//! in [`crate::object_replication`] was the obvious candidate and does not
//! fit: it is a *mode* a cluster is run in (`--object-replication`, with
//! every follower shard in `Following::Object`), and it needs a registered
//! object-storage repository. A cluster running ordinary peer replication
//! with no bucket must still be able to add a node -- that is the whole
//! point of this module -- and the only repository kind that needs no
//! object store is `fs`, which between two machines means shared storage.
//! So the bytes go node to node. Everything above the wire is reused: the
//! artefact is a snapshot, and the install goes through
//! [`wagon_snapshot::LocalDirStore`]'s staging-then-publish discipline, so
//! the target cannot mistake a half-copied shard for a complete one.
//!
//! # How the target knows it has everything
//!
//! The source stages the snapshot (hard-linked, so pruning cannot pull it
//! out from under the transfer) and walks it into a [`Manifest`]: every
//! file, its length and its SHA-256. The target fetches into a `.staging-`
//! directory, which [`wagon_snapshot::SnapshotStore::list`] never returns and
//! `clean_staging` always sweeps, checks each file's length and digest as
//! it lands, checks that the set of files is exactly the manifest's, and
//! only then publishes -- one `rename` after an `fsync` of the tree. A
//! crash anywhere before that leaves a staging directory the next boot
//! ignores; a crash after it leaves a complete shard. There is no third
//! state, which is the same promise the snapshotter itself makes.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wagon_core::event::Checkpoint;
use wagon_core::schema::{FieldDef, IndexSchema, ShardNodes};
use wagon_core::{Result, WagonError};

/// Where a move's working directories go, under the data directory.
pub const WORK_DIR: &str = "relocate";

/// How much of a file one fetch carries. Big enough that a segment file is
/// a handful of round trips, small enough that neither side has to hold a
/// whole shard in memory.
pub const CHUNK_BYTES: u64 = 4 * 1024 * 1024;

/// How long a freeze may stand without being released.
///
/// A coordinator that dies between freezing an index and releasing it must
/// not leave that index read-only until someone restarts the node. Ten
/// minutes is far longer than any move this is built for and far shorter
/// than a working day.
pub const FREEZE_MAX: Duration = Duration::from_secs(600);

/// How long the freeze waits for writes already inside a handler.
pub const QUIESCE_MAX: Duration = Duration::from_secs(10);

/// The in-flight key for a write whose indices are only in its body.
/// Not a legal index name, so it cannot collide with one.
const ANY_INDEX: &str = "*";

// ------------------------------------------------------------- the wire ---

/// One file inside a shard's snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Path relative to the snapshot root, always with `/` separators.
    pub path: String,
    pub len: u64,
    /// Lowercase hex SHA-256 of the file's bytes.
    pub sha256: String,
}

/// Everything the target needs to know it has the whole shard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub index: String,
    pub shard: usize,
    /// The physical shard name, `index$N` -- or just `index` when the index
    /// has one shard, which is what the engine calls it.
    pub physical: String,
    /// The snapshot id the files came from. Kept, rather than minted anew,
    /// so the target's next local snapshot carries on the source's sequence
    /// instead of colliding with it.
    pub snapshot: String,
    pub files: Vec<FileEntry>,
    pub total_bytes: u64,
    /// The index's fields when the shard was staged, for a target that has to
    /// create the index. Empty from a node that does not say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<FieldDef>,
}

impl Manifest {
    fn entry(&self, path: &str) -> Option<&FileEntry> {
        self.files.iter().find(|f| f.path == path)
    }
}

/// What a move asks a node to do. All of them arrive on the same route, so
/// that the whole of shard relocation is one path with one privilege --
/// `Administer` -- rather than several paths each needing their own.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlacementOp {
    /// Operator-facing: move one shard, and change the placement to match.
    /// Every other variant is one node asking another, as part of this.
    Relocate {
        shard: usize,
        from: String,
        to: String,
    },
    /// Every node with a part in the index: let nothing but the move `token`,
    /// driven by node `by`, change who holds its shards. Asked again, it is
    /// held for longer.
    ///
    /// Two moves at once would each write a placement without the other's
    /// change in it. One of the two then wins on every node, and what was
    /// written to the shard the other moved is gone.
    Hold {
        token: String,
        by: String,
        /// The placement the move starts from.
        version: u64,
    },
    /// The same nodes: the move is over.
    LetGo { token: String },
    /// The node driving a move: whether it still is.
    Moving { token: String },
    /// Go by this placement.
    Adopt {
        version: u64,
        nodes: ShardNodes,
        /// For the target, which may not have the index yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        create: Option<IndexSchema>,
    },
    /// Source: freeze, snapshot, stage, and describe what is there.
    Prepare { shard: usize, token: String },
    /// Source: hand back a range of one staged file.
    File {
        token: String,
        path: String,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        len: u64,
    },
    /// Target: pull the whole shard from `from` and install it, unserved,
    /// ready for the placement change that follows.
    Install {
        shard: usize,
        token: String,
        from: String,
        manifest: Manifest,
        /// The placement as it will be, to check this node is in it.
        schema: IndexSchema,
    },
    /// Source: let writes through again and delete the staged copy. With
    /// `committed`, also stop serving the shard -- adopting the placement
    /// carried here, or deleting the index when that placement leaves this
    /// node holding none of it.
    Release {
        token: String,
        #[serde(default)]
        committed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schema: Option<IndexSchema>,
    },
}

// -------------------------------------------------------- the freeze ------

/// A move in progress on this node, and the writes it is holding off.
///
/// One of these per node, in [`crate::routes::AppState`]. It is the whole
/// of the "no writes during a move" guarantee: the middleware asks it
/// whether an index is frozen and counts the writes that got past, and the
/// source's `prepare` does not snapshot until that count is zero.
#[derive(Default)]
pub struct Relocations {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// Index -> the move holding it, and when that hold expires.
    frozen: BTreeMap<String, Freeze>,
    /// Index -> the move that may change its placement.
    holds: BTreeMap<String, Hold>,
    /// Index -> writes currently inside a handler.
    inflight: BTreeMap<String, usize>,
    /// Token -> what this node staged for a move it is the source of.
    outgoing: BTreeMap<String, Outgoing>,
    /// Tokens this node is importing, so two installs of one shard cannot
    /// run at once.
    importing: BTreeSet<String>,
}

#[derive(Debug, Clone)]
struct Freeze {
    token: String,
    shard: usize,
    until: Instant,
}

/// The one move that may change an index's placement.
#[derive(Debug, Clone)]
pub struct Hold {
    pub token: String,
    /// The node driving it.
    pub by: String,
    until: Instant,
}

/// A snapshot staged on the source for one move.
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub index: String,
    pub shard: usize,
    pub dir: PathBuf,
    pub manifest: Manifest,
}

/// Held for as long as one write is inside a handler. Dropping it is what
/// tells a waiting freeze that the write is done.
pub struct WriteTicket {
    reg: Arc<Relocations>,
    index: String,
}

impl std::fmt::Debug for WriteTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WriteTicket({})", self.index)
    }
}

impl Drop for WriteTicket {
    fn drop(&mut self) {
        let mut inner = self.reg.inner.lock().expect("relocation lock");
        if let Some(n) = inner.inflight.get_mut(&self.index) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                inner.inflight.remove(&self.index);
            }
        }
    }
}

impl Relocations {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Relocations::default())
    }

    /// Start refusing writes to `index`, for the move named by `token`.
    ///
    /// Refuses if another move already holds it: two moves of one index at
    /// once would each snapshot a shard the other was about to change. One that
    /// has lost its [`hold`] on the placement is not running any more, and its
    /// token is returned so that what it staged can go.
    ///
    /// [`hold`]: Self::hold
    pub fn freeze(&self, index: &str, shard: usize, token: &str) -> Result<Option<String>> {
        let mut inner = self.inner.lock().expect("relocation lock");
        let holds = inner.holds.get(index).is_some_and(|h| h.token == token);
        if let Some(held) = inner.frozen.get(index) {
            if held.token != token && held.until > Instant::now() && !holds {
                return Err(WagonError::AlreadyExists(format!(
                    "index `{index}` is already being relocated (shard {}, move \
                     `{}`). One move at a time: two at once would each snapshot a \
                     shard the other is about to change.",
                    held.shard, held.token
                )));
            }
        }
        let before = inner.frozen.insert(
            index.to_string(),
            Freeze {
                token: token.to_string(),
                shard,
                until: Instant::now() + FREEZE_MAX,
            },
        );
        Ok(before.map(|f| f.token).filter(|before| before != token))
    }

    /// Keep the placement of `index` for one move, or say which has it.
    pub fn hold(&self, index: &str, token: &str, by: &str) -> std::result::Result<(), Hold> {
        let mut inner = self.inner.lock().expect("relocation lock");
        if let Some(held) = inner.holds.get(index) {
            if held.token != token && held.until > Instant::now() {
                return Err(held.clone());
            }
        }
        inner.holds.insert(
            index.to_string(),
            Hold {
                token: token.to_string(),
                by: by.to_string(),
                until: Instant::now() + FREEZE_MAX,
            },
        );
        Ok(())
    }

    pub fn let_go(&self, token: &str) {
        let mut inner = self.inner.lock().expect("relocation lock");
        inner.holds.retain(|_, h| h.token != token);
    }

    /// The move that has the placement of `index`.
    #[must_use]
    pub fn held(&self, index: &str) -> Option<Hold> {
        let inner = self.inner.lock().expect("relocation lock");
        let held = inner.holds.get(index)?;
        (held.until > Instant::now()).then(|| held.clone())
    }

    /// Whether this node is still driving the move `token`.
    #[must_use]
    pub fn moving(&self, token: &str) -> bool {
        let inner = self.inner.lock().expect("relocation lock");
        inner.holds.values().any(|h| h.token == token)
    }

    #[must_use]
    pub fn is_frozen_by(&self, token: &str) -> bool {
        let inner = self.inner.lock().expect("relocation lock");
        let now = Instant::now();
        let mut frozen = inner.frozen.values();
        frozen.any(|f| f.token == token && f.until > now)
    }

    /// Refuse writes for longer, for a move that is still running. False if
    /// they were let through already.
    pub fn keep_frozen(&self, token: &str) -> bool {
        let mut inner = self.inner.lock().expect("relocation lock");
        let now = Instant::now();
        let frozen = inner.frozen.values_mut();
        match frozen
            .into_iter()
            .find(|f| f.token == token && f.until > now)
        {
            Some(f) => {
                f.until = now + FREEZE_MAX;
                true
            }
            None => false,
        }
    }

    /// Why writes to this index are being refused, if they are.
    #[must_use]
    pub fn frozen_for(&self, index: &str) -> Option<String> {
        let mut inner = self.inner.lock().expect("relocation lock");
        let expired = match inner.frozen.get(index) {
            None => return None,
            Some(f) if f.until <= Instant::now() => Some(f.token.clone()),
            Some(f) => {
                return Some(format!(
                    "shard {} of index `{index}` is being moved to another node \
                     (move `{}`). Writes to this index are refused here until the \
                     move finishes, which is seconds to minutes; retry then, or \
                     against whichever node the placement names afterwards. \
                     Nothing has been accepted and dropped.",
                    f.shard, f.token
                ))
            }
        };
        if let Some(token) = expired {
            tracing::warn!(
                index,
                %token,
                "a relocation freeze expired without being released; letting writes \
                 through again. The move that set it never finished."
            );
            inner.frozen.remove(index);
        }
        None
    }

    /// Whether any index on this node is frozen, for the bulk route that
    /// names its indices per line and so cannot be checked by name.
    #[must_use]
    pub fn any_frozen(&self) -> Option<String> {
        let names: Vec<String> = {
            let inner = self.inner.lock().expect("relocation lock");
            inner.frozen.keys().cloned().collect()
        };
        names.into_iter().find_map(|name| self.frozen_for(&name))
    }

    /// Take a ticket for one write, or refuse it because a move holds the
    /// index. Checked and counted under one lock, so a write can never slip
    /// between the check and the count.
    pub fn admit(self: &Arc<Self>, index: &str) -> std::result::Result<WriteTicket, String> {
        if let Some(why) = self.frozen_for(index) {
            return Err(why);
        }
        let mut inner = self.inner.lock().expect("relocation lock");
        if let Some(f) = inner.frozen.get(index) {
            if f.until > Instant::now() {
                return Err(format!("index `{index}` is being relocated"));
            }
        }
        *inner.inflight.entry(index.to_string()).or_insert(0) += 1;
        Ok(WriteTicket {
            reg: Arc::clone(self),
            index: index.to_string(),
        })
    }

    /// A ticket for a write whose indices are in its body -- `POST /_bulk`,
    /// which names one per line.
    ///
    /// It is counted under a key no index can have, and [`Self::wait_quiet`]
    /// waits for it whatever index is moving. A bulk request in flight might
    /// be writing to the shard about to be snapshotted, and there is no way
    /// to know from outside the body; waiting for it costs a few
    /// milliseconds and not waiting could cost a document.
    pub fn admit_any(self: &Arc<Self>) -> std::result::Result<WriteTicket, String> {
        if let Some(why) = self.any_frozen() {
            return Err(why);
        }
        let mut inner = self.inner.lock().expect("relocation lock");
        if inner.frozen.values().any(|f| f.until > Instant::now()) {
            return Err("an index on this node is being relocated".to_string());
        }
        *inner.inflight.entry(ANY_INDEX.to_string()).or_insert(0) += 1;
        Ok(WriteTicket {
            reg: Arc::clone(self),
            index: ANY_INDEX.to_string(),
        })
    }

    /// Wait until no write to `index` is inside a handler.
    ///
    /// The freeze stops new writes; this waits out the ones that were
    /// already past it. Without it a write could be acknowledged to a
    /// client after the snapshot was taken, live only in the source's log,
    /// and vanish when the shard moved -- the exact failure a cold move is
    /// chosen to avoid.
    pub fn wait_quiet(&self, index: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let count = |inner: &Inner| {
            inner.inflight.get(index).copied().unwrap_or(0)
                + inner.inflight.get(ANY_INDEX).copied().unwrap_or(0)
        };
        loop {
            {
                let inner = self.inner.lock().expect("relocation lock");
                if count(&inner) == 0 {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                let n = count(&self.inner.lock().expect("relocation lock"));
                return Err(WagonError::Internal(format!(
                    "{n} write(s) to index `{index}` were still running {}ms after \
                     writes were frozen for a relocation. The move is abandoned \
                     rather than snapshotting an index that is still moving.",
                    timeout.as_millis()
                )));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn put_outgoing(&self, token: &str, out: Outgoing) {
        self.inner
            .lock()
            .expect("relocation lock")
            .outgoing
            .insert(token.to_string(), out);
    }

    #[must_use]
    pub fn outgoing(&self, token: &str) -> Option<Outgoing> {
        self.inner
            .lock()
            .expect("relocation lock")
            .outgoing
            .get(token)
            .cloned()
    }

    /// Let writes through again and forget the staged copy. Returns the
    /// staging directory to delete, if there was one.
    pub fn release(&self, token: &str) -> Option<Outgoing> {
        let mut inner = self.inner.lock().expect("relocation lock");
        let out = inner.outgoing.remove(token);
        inner.frozen.retain(|_, f| f.token != token);
        out
    }

    /// Claim the right to import under this token, so two installs of one
    /// shard cannot write the same directory at once.
    pub fn start_import(&self, token: &str) -> Result<()> {
        let mut inner = self.inner.lock().expect("relocation lock");
        if !inner.importing.insert(token.to_string()) {
            return Err(WagonError::AlreadyExists(format!(
                "an install for move `{token}` is already running on this node"
            )));
        }
        Ok(())
    }

    pub fn finish_import(&self, token: &str) {
        self.inner
            .lock()
            .expect("relocation lock")
            .importing
            .remove(token);
    }
}

// --------------------------------------------------------- the layout -----

/// The directory one shard's files live in.
///
/// A one-shard index keeps the layout it had before shards existed: the
/// index's own directory, with the write log beside the stores. That is why
/// this is not simply `base/shard-{n}`.
#[must_use]
pub fn shard_dir(data_dir: &Path, index: &str, shards: usize, shard: usize) -> PathBuf {
    let base = data_dir.join("indices").join(index);
    if shards <= 1 {
        base
    } else {
        base.join(format!("shard-{shard}"))
    }
}

/// What the engine calls this shard in a write event and a snapshot id.
#[must_use]
pub fn physical_name(index: &str, shards: usize, shard: usize) -> String {
    if shards <= 1 {
        index.to_string()
    } else {
        format!("{index}${shard}")
    }
}

/// Pull one shard's snapshot id out of what `Engine::snapshot` returned.
///
/// It answers for every shard of every index on the node, as
/// `physical:id,physical:id`. A move wants one of them.
pub fn snapshot_id_for(all: &str, physical: &str) -> Result<String> {
    for part in all.split(',') {
        if let Some((name, id)) = part.rsplit_once(':') {
            if name == physical {
                return Ok(id.to_string());
            }
        }
    }
    Err(WagonError::Internal(format!(
        "this node snapshotted {all:?} and none of it is shard `{physical}`. The \
         shard is not open here, so there is nothing to move."
    )))
}

// -------------------------------------------------------- the manifest ----

/// Walk a staged snapshot into a manifest: every file, its length, its digest.
pub fn manifest_of(
    root: &Path,
    index: &str,
    shard: usize,
    physical: &str,
    snapshot: &str,
) -> Result<Manifest> {
    let mut files = Vec::new();
    walk(root, root, &mut files)?;
    // Sorted, so two manifests of the same directory are the same manifest
    // and a diff between them is readable.
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let total_bytes = files.iter().map(|f| f.len).sum();
    Ok(Manifest {
        index: index.to_string(),
        shard,
        physical: physical.to_string(),
        snapshot: snapshot.to_string(),
        files,
        total_bytes,
        fields: Vec::new(),
    })
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<FileEntry>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk(root, &path, out)?;
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map_err(|e| WagonError::Internal(e.to_string()))?
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let len = entry.metadata()?.len();
        out.push(FileEntry {
            path: rel,
            len,
            sha256: digest_of(&path)?,
        });
    }
    Ok(())
}

fn digest_of(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Resolve a manifest path against a root, refusing anything that leaves it.
///
/// The path comes off the wire. A move is an administrative call, but an
/// administrative call that writes `../../etc` is still the wrong thing to
/// have built.
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf> {
    if rel.is_empty() {
        return Err(WagonError::BadRequest("an empty file path".into()));
    }
    let mut out = root.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains('\\') {
            return Err(WagonError::BadRequest(format!(
                "`{rel}` is not a path inside a snapshot"
            )));
        }
        out.push(part);
    }
    Ok(out)
}

/// Read a range of one staged file.
pub fn read_range(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.take(len).read_to_end(&mut buf)?;
    Ok(buf)
}

// ------------------------------------------------------ the checkpoint ----

/// Make a snapshot taken on one node resumable on another.
///
/// This is the part of a move that is not a file copy, and the part that
/// would lose writes if it were left out. A snapshot records, per log
/// source name, the offset the stores are up to -- and those offsets are in
/// the *source's* log numbering. The target has its own log for the index,
/// shared by every shard of it that the target holds, at its own offset.
///
/// Restore the source's number unchanged and the target's writer starts
/// fenced at an offset its own log has not reached: every write the target
/// then takes for this shard is below the fence and is skipped as already
/// applied. Acknowledged, and nowhere.
///
/// Drop the offsets and nothing else, and the fence starts at zero, which
/// replays the target's whole log -- including, if this shard ever lived here
/// before, old events for it, which would resurrect deleted documents and
/// double-count counters on top of the data just imported.
///
/// So the right value is where the target's own log ends when the shard is
/// opened. Not when it is copied: the log goes on for the other shards here
/// until the move is done, and drops what all of them are past. Marked as a
/// copy, the shard is given that place in the log by being opened to lead.
///
/// Offsets in a log that is not one node's own mean the same everywhere and
/// are kept: a broker's, and those a copy resumes at against its leader.
pub fn hand_over(staging: &Path, dir: &Path) -> Result<()> {
    let path = staging.join(wagon_snapshot::CHECKPOINT_FILE);
    let raw = std::fs::read(&path)?;
    let mut cp: Checkpoint = serde_json::from_slice(&raw).map_err(|e| {
        WagonError::Storage(format!(
            "the snapshot that arrived has an unreadable checkpoint: {e}"
        ))
    })?;
    cp.offsets.retain(|name, _| !is_a_nodes_own(name));
    wagon_ingest::fsutil::atomic_write(
        &path,
        &serde_json::to_vec_pretty(&cp).map_err(|e| WagonError::Storage(e.to_string()))?,
    )?;
    wagon_core::fsutil::atomic_write(&dir.join(crate::tantivy_engine::COPY_FILE), b"")
}

/// Whether offsets under this name were given by the node the contents came
/// from: `peer:{node}:{log}` is read against the node that leads the shard,
/// and `object:{log}` against a bucket.
#[must_use]
pub fn is_foreign_source(name: &str) -> bool {
    name.starts_with("peer:") || name.starts_with("object:")
}

/// Whether a source is the log of the node that holds the shard, whose
/// offsets mean nothing once the shard has moved.
fn is_a_nodes_own(source: &str) -> bool {
    source == "wal" || source.starts_with("wal#")
}

/// Everything in a shard directory that a restore replaces, so that an
/// import is not merged with whatever an earlier life left behind.
///
/// Deliberately not the whole directory: on a one-shard index this *is* the
/// index's directory and the write log lives in it. The log is the node's
/// own and is none of a move's business.
pub fn clear_shard_payload(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for name in ["index", "counters", "docs", "snapshots"] {
        let path = dir.join(name);
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
        }
    }
    // Says whose the contents were. What arrives is somebody else's.
    for name in ["lineage", "copy"] {
        wagon_core::fsutil::remove_file(&dir.join(name))?;
    }
    let bodies = dir.join("bodies.dat");
    if bodies.exists() {
        std::fs::remove_file(&bodies)?;
    }
    Ok(())
}

/// Check a staged directory against the manifest that described it.
///
/// Both directions: every file the manifest names is here with the right
/// length and digest, and nothing is here that the manifest does not name.
/// The second half matters as much as the first -- a stray file from an
/// abandoned attempt sitting inside a snapshot is a snapshot nobody
/// described.
pub fn verify(staging: &Path, manifest: &Manifest) -> Result<()> {
    let mut found = Vec::new();
    walk_names(staging, staging, &mut found)?;
    found.sort();
    for name in &found {
        let Some(entry) = manifest.entry(name) else {
            return Err(WagonError::Storage(format!(
                "the shard that arrived holds `{name}`, which its manifest does \
                 not name. Refusing it rather than opening a shard nobody \
                 described."
            )));
        };
        let path = safe_join(staging, name)?;
        let len = std::fs::metadata(&path)?.len();
        if len != entry.len {
            return Err(WagonError::Storage(format!(
                "`{name}` arrived as {len} bytes and should be {}",
                entry.len
            )));
        }
        let got = digest_of(&path)?;
        if got != entry.sha256 {
            return Err(WagonError::Storage(format!(
                "`{name}` arrived with digest {got} and should be {}",
                entry.sha256
            )));
        }
    }
    for entry in &manifest.files {
        if !found.contains(&entry.path) {
            return Err(WagonError::Storage(format!(
                "`{}` is in the manifest and did not arrive",
                entry.path
            )));
        }
    }
    // Belt and braces: a snapshot without its checkpoint is one the
    // snapshotter would refuse to list, and installing it would leave a
    // shard directory a restart ignores.
    if manifest.entry(wagon_snapshot::CHECKPOINT_FILE).is_none() {
        return Err(WagonError::Storage(format!(
            "the shard that arrived has no {}, so it is not a finished snapshot",
            wagon_snapshot::CHECKPOINT_FILE
        )));
    }
    Ok(())
}

fn walk_names(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk_names(root, &path, out)?;
            continue;
        }
        out.push(
            path.strip_prefix(root)
                .map_err(|e| WagonError::Internal(e.to_string()))?
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/"),
        );
    }
    Ok(())
}

/// The placement an index has after one shard moves from `from` to `to`.
///
/// `to` takes `from`'s position in the shard's copy list rather than being
/// appended, so a move of the leading copy hands over leadership and a move
/// of the second copy leaves leadership where it was.
pub fn placement_after(
    schema: &IndexSchema,
    shard: usize,
    from: &str,
    to: &str,
) -> Result<wagon_core::schema::ShardNodes> {
    let count = schema.shards.max(1);
    let Some(nodes) = schema.shard_nodes.as_ref() else {
        return Err(WagonError::BadRequest(format!(
            "index `{}` does not place its shards across nodes, so there is \
             nothing to move it to. Give it a `shard_nodes` placement first.",
            schema.name
        )));
    };
    let mut copies: Vec<Vec<String>> = (0..count).map(|i| nodes.copies(i).to_vec()).collect();
    let here = &mut copies[shard];
    let Some(at) = here.iter().position(|n| n == from) else {
        return Err(WagonError::BadRequest(format!(
            "node `{from}` holds no copy of shard {shard} of index `{}`; its \
             copies are on {}.",
            schema.name,
            here.join(", ")
        )));
    };
    if here.iter().any(|n| n == to) {
        return Err(WagonError::BadRequest(format!(
            "node `{to}` already holds a copy of shard {shard} of index `{}`. \
             There is nothing to move: promote it instead.",
            schema.name
        )));
    }
    here[at] = to.to_string();
    Ok(wagon_core::schema::ShardNodes::Replicated(copies))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(nodes: Vec<Vec<&str>>) -> IndexSchema {
        IndexSchema {
            streaming: None,
            analyzers: Vec::new(),
            name: "t".into(),
            id_field: "id".into(),
            fields: Vec::new(),
            counters: Vec::new(),
            commit_interval_ms: 10,
            shards: nodes.len(),
            placement_version: 0,
            routing_field: None,
            shard_nodes: Some(wagon_core::schema::ShardNodes::Replicated(
                nodes
                    .into_iter()
                    .map(|c| c.into_iter().map(String::from).collect())
                    .collect(),
            )),
        }
    }

    #[test]
    fn a_shard_directory_is_the_index_directory_when_there_is_one_shard() {
        let root = Path::new("/data");
        assert_eq!(shard_dir(root, "posts", 1, 0), root.join("indices/posts"));
        assert_eq!(
            shard_dir(root, "posts", 4, 2),
            root.join("indices/posts/shard-2")
        );
        assert_eq!(physical_name("posts", 1, 0), "posts");
        assert_eq!(physical_name("posts", 4, 2), "posts$2");
    }

    #[test]
    fn one_shards_snapshot_is_picked_out_of_the_whole_nodes() {
        let all = "posts$0:snap-1,posts$1:snap-2,other:snap-3";
        assert_eq!(snapshot_id_for(all, "posts$1").unwrap(), "snap-2");
        assert_eq!(snapshot_id_for(all, "other").unwrap(), "snap-3");
        // A shard this node does not hold has to be an error and not a
        // guess: moving the wrong shard's files would be silent.
        assert!(snapshot_id_for(all, "posts$9").is_err());
    }

    #[test]
    fn a_path_cannot_climb_out_of_the_snapshot() {
        let root = Path::new("/data/snap");
        assert_eq!(
            safe_join(root, "index/meta.json").unwrap(),
            root.join("index/meta.json")
        );
        for bad in ["../secrets", "index/../../etc", "", "a//b", "./x"] {
            assert!(safe_join(root, bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn only_the_holders_own_offsets_stay_behind() {
        assert!(is_a_nodes_own("wal"));
        assert!(is_a_nodes_own("wal#3"));
        assert!(!is_a_nodes_own("peer:a:wal"));
        assert!(!is_a_nodes_own("object:wal"));
        assert!(!is_a_nodes_own("kafka"));
    }

    #[test]
    fn the_new_copy_takes_the_old_ones_place_in_the_list() {
        let s = schema(vec![vec!["a", "b"], vec!["b", "a"]]);
        // Moving the leading copy hands leadership over.
        let after = placement_after(&s, 0, "a", "c").unwrap();
        assert_eq!(after.copies(0), ["c", "b"]);
        assert_eq!(after.copies(1), ["b", "a"]);
        // Moving the second copy leaves leadership alone.
        let after = placement_after(&s, 1, "a", "c").unwrap();
        assert_eq!(after.copies(1), ["b", "c"]);
    }

    #[test]
    fn a_move_to_a_node_that_already_holds_the_shard_is_refused() {
        let s = schema(vec![vec!["a", "b"]]);
        let err = placement_after(&s, 0, "a", "b").unwrap_err();
        assert!(format!("{err}").contains("already holds"), "{err}");
        let err = placement_after(&s, 0, "z", "c").unwrap_err();
        assert!(format!("{err}").contains("holds no copy"), "{err}");
    }

    #[test]
    fn an_index_with_no_placement_cannot_be_moved() {
        let mut s = schema(vec![vec!["a"]]);
        s.shard_nodes = None;
        let err = placement_after(&s, 0, "a", "b").unwrap_err();
        assert!(format!("{err}").contains("shard_nodes"), "{err}");
    }

    #[test]
    fn a_frozen_index_refuses_writes_and_says_which_move_holds_it() {
        let reg = Relocations::new();
        assert!(reg.admit("posts").is_ok());
        reg.freeze("posts", 2, "move-1").unwrap();
        let why = reg.admit("posts").unwrap_err();
        assert!(why.contains("move-1"), "{why}");
        assert!(why.contains("shard 2"), "{why}");
        // The refusal has to promise the write was not taken, or a client
        // cannot tell a refusal from a loss.
        assert!(why.contains("accepted and dropped"), "{why}");
        // Another index is untouched.
        assert!(reg.admit("other").is_ok());
        reg.release("move-1");
        assert!(reg.admit("posts").is_ok());
    }

    #[test]
    fn two_moves_of_one_index_cannot_run_at_once() {
        let reg = Relocations::new();
        reg.freeze("posts", 0, "move-1").unwrap();
        assert!(reg.freeze("posts", 1, "move-2").is_err());
        // The same move asking twice is fine: a retried call must not be an
        // error.
        assert!(reg.freeze("posts", 0, "move-1").is_ok());
    }

    #[test]
    fn a_freeze_does_not_wait_for_writes_that_have_finished() {
        let reg = Relocations::new();
        let ticket = reg.admit("posts").unwrap();
        reg.freeze("posts", 0, "m").unwrap();
        // One write is still inside a handler, so the snapshot must wait.
        assert!(reg.wait_quiet("posts", Duration::from_millis(30)).is_err());
        drop(ticket);
        assert!(reg.wait_quiet("posts", Duration::from_millis(30)).is_ok());
    }
}
