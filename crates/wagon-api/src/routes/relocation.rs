//! `POST /v1/indices/{index}/_schema`: change a placement and move the data.
//!
//! The `PUT` on this path, in [`super::cluster::put_schema`], adopts a
//! placement a node already satisfies -- it is the one hop a promotion
//! makes, and it copies nothing. The `POST` is the other half: *make this
//! placement true*, including moving a shard's files to a node that does
//! not have them. It is the call that lets a cluster be grown or drained.
//!
//! One path, several operations, because the privilege table in `wagon-auth`
//! already grants `Administer` on `{index}/_schema` and a move needs
//! exactly that. Splitting it up would mean a new privilege entry each,
//! for one feature, and a route whose privilege anybody
//! forgot is a route that is refused for everybody. The operator ever
//! sends only `relocate`; the others are this node asking another, and
//! arrive with the caller's own credentials so that going through a
//! coordinator grants nothing extra.
//!
//! ```text
//! POST /v1/indices/posts/_schema  {"op":"relocate","shard":2,"from":"a","to":"b"}
//!
//!   coordinator            a (source)                b (target)
//!   ───────────            ──────────                ──────────
//!   hold ──▶ every node of the index: no other move, no promotion
//!   prepare  ──────────▶   freeze writes
//!                          snapshot shard 2
//!                          stage + manifest
//!   ◀──────────────────    manifest
//!   install  ──────────────────────────────────────▶ fetch every file from a,
//!                                                    check length + digest,
//!                                                    publish into shard-2
//!   hold ──▶ again: is the source still refusing writes?
//!   adopt    ──────────────────────────────────────▶ opens shard 2, serves it
//!   adopt ──▶ every other node
//!   drop     ──────────▶   stops serving shard 2,
//!                          unfreezes writes
//!   let go ──▶ every node
//! ```
//!
//! Any of the three can stop halfway. The source asks the coordinator whether
//! it is still moving the shard, and takes writes again when it is not. The
//! target has files and no placement that says so until the coordinator has
//! made sure that the source kept refusing writes, so a move given up before
//! then leaves nothing for another node to go by.
//!
//! Reads never see zero copies: `a` serves shard 2 unchanged until the very
//! last step, and `b` is already serving it by then. Writes to the index
//! are refused on `a` from the first step to the last, by
//! [`crate::relocate::freeze_layer`], and the refusal says so.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{blocking, AppState};
use crate::error::{ApiError, ApiResult};
use crate::forward::Peers;
use crate::relocate::{self, Manifest, Outgoing, PlacementOp, CHUNK_BYTES, QUIESCE_MAX, WORK_DIR};
use wagon_core::schema::{IndexSchema, ShardNodes};
use wagon_core::WagonError;

/// `POST /v1/indices/{index}/_schema`.
pub async fn change_placement(
    State(state): State<AppState>,
    Path(index): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let op: PlacementOp = serde_json::from_slice(&body).map_err(|e| {
        ApiError::bad_request(format!(
            "this is the placement-change route. Its body names an operation: \
             {{\"op\":\"relocate\",\"shard\":0,\"from\":\"a\",\"to\":\"b\"}} moves \
             one shard and changes the placement to match. ({e})"
        ))
    })?;

    match op {
        PlacementOp::Relocate { shard, from, to } => {
            if let Some(by) = Peers::already_forwarded(&headers) {
                return Err(ApiError::bad_request(format!(
                    "node `{by}` forwarded a relocation here. A move is driven by \
                     one node and that node is the one the operator called; a \
                     second orchestrator would freeze the same index twice."
                )));
            }
            // On its own, because a request whose client goes away is dropped
            // wherever it is, and this must not stop halfway.
            let moving = tokio::spawn(async move {
                orchestrate(&state, &headers, &index, shard, &from, &to).await
            });
            let out = moving.await.map_err(|e| {
                ApiError(WagonError::Internal(format!(
                    "the move did not finish: {e}"
                )))
            })??;
            Ok(Json(out).into_response())
        }
        PlacementOp::File {
            token,
            path,
            offset,
            len,
        } => {
            let bytes = serve_file(&state, &token, &path, offset, len).await?;
            Ok((
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/octet-stream")],
                bytes,
            )
                .into_response())
        }
        other => Ok(Json(run(&state, &headers, &index, other).await?).into_response()),
    }
}

/// One node-to-node operation, run here.
async fn run(
    state: &AppState,
    headers: &HeaderMap,
    index: &str,
    op: PlacementOp,
) -> ApiResult<Value> {
    match op {
        PlacementOp::Hold { token, by, version } => {
            hold(state, headers, index, &token, &by, version).await
        }
        PlacementOp::LetGo { token } => {
            state.relocations.let_go(&token);
            Ok(json!({"acknowledged": true}))
        }
        PlacementOp::Moving { token } => Ok(json!({"moving": state.relocations.moving(&token)})),
        PlacementOp::Adopt {
            version,
            nodes,
            create,
        } => {
            if let Some(schema) = create.filter(|_| state.engine.schema_of(index).is_err()) {
                // It is opened from what the install put here. Not before now:
                // an index with the next placement is that placement, and if
                // the move were given up the other nodes would go by it.
                let engine = state.engine.clone();
                blocking(move || engine.create_index(schema).map(|_| ())).await?;
            }
            let now = go_by(state, index, version, nodes).await?;
            Ok(json!({"acknowledged": true, "now": now}))
        }
        PlacementOp::Prepare { shard, token } => {
            let prepared = prepare(state, index, shard, &token).await?;
            watch(state, Peers::authorization(headers), index, &token);
            Ok(prepared)
        }
        PlacementOp::Install {
            shard,
            token,
            from,
            manifest,
            schema,
        } => {
            install(
                state, headers, index, shard, &token, &from, manifest, schema,
            )
            .await
        }
        PlacementOp::Release {
            token,
            committed,
            schema,
        } => release(state, index, &token, committed, schema).await,
        PlacementOp::Relocate { .. } | PlacementOp::File { .. } => Err(ApiError::bad_request(
            "this operation is handled before `run`",
        )),
    }
}

// ------------------------------------------------------- the coordinator --

static MOVES: AtomicU64 = AtomicU64::new(0);

/// How often a node taking part in a move asks whether another still is.
const ASK_EVERY: Duration = Duration::from_secs(5);
/// How many times in a row it may not answer.
const MAX_SILENT: u32 = 3;
/// How many times, a second apart, a node is asked what became of a placement.
const ASK_AGAIN: usize = 20;
/// Longer than any shard takes to copy. What ends a copy that will not finish
/// is the other node no longer answering.
const LONGEST: Duration = Duration::from_secs(24 * 60 * 60);

fn mint(node: &str) -> String {
    let n = MOVES.fetch_add(1, Ordering::Relaxed);
    let ms = wagon_ingest::now_ms();
    format!("mv-{node}-{ms}-{n}")
}

/// The nodes of a move, and how to ask them.
struct Move<'a> {
    state: &'a AppState,
    peers: &'a BTreeMap<String, String>,
    index: &'a str,
    token: &'a str,
    auth: &'a Option<String>,
}

impl Move<'_> {
    async fn ask(&self, node: &str, op: &PlacementOp) -> ApiResult<Value> {
        let me = self.state.peers.node_id();
        ask(self.state, self.peers, me, node, self.index, op, self.auth).await
    }

    /// Let nothing else change the placement on any of `nodes` that is up, and
    /// say whether `source` is refusing writes for this move.
    ///
    /// This node comes first. It is the one the others ask whether the move is
    /// still running.
    async fn hold(&self, nodes: &[String], source: &str, version: u64) -> ApiResult<bool> {
        let me = self.state.peers.node_id();
        let op = PlacementOp::Hold {
            token: self.token.to_string(),
            by: me.to_string(),
            version,
        };
        let mut frozen = false;
        let others = nodes.iter().map(String::as_str).filter(|n| *n != me);
        for node in std::iter::once(me).chain(others) {
            match self.ask(node, &op).await {
                Ok(held) => {
                    if node == source {
                        frozen = held["frozen"].as_bool().unwrap_or_default();
                    }
                }
                Err(e) => {
                    // One that is down cannot be moving anything either, and
                    // is told when it is back.
                    let url = self.peers.get(node);
                    let up = match url {
                        Some(url) => self.state.peers.reachable(url).await,
                        None => node == me,
                    };
                    if up {
                        return Err(e);
                    }
                }
            }
        }
        Ok(frozen)
    }

    /// Whether a node that did not answer for a placement went by it anyway.
    /// `None` if it goes on not answering.
    async fn went_by(&self, node: &str, version: u64) -> Option<bool> {
        let op = PlacementOp::Hold {
            token: self.token.to_string(),
            by: self.state.peers.node_id().to_string(),
            version,
        };
        for _ in 0..ASK_AGAIN {
            match self.ask(node, &op).await {
                Ok(held) => return Some(held["version"].as_u64() == Some(version)),
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
        None
    }

    async fn let_go(&self, nodes: &[String]) {
        let op = PlacementOp::LetGo {
            token: self.token.to_string(),
        };
        let me = self.state.peers.node_id().to_string();
        futures::future::join_all(nodes.iter().map(|node| self.ask(node, &op))).await;
        let _ = self.ask(&me, &op).await;
    }
}

/// Keep the placement of an index here for one move.
async fn hold(
    state: &AppState,
    headers: &HeaderMap,
    index: &str,
    token: &str,
    by: &str,
    version: u64,
) -> ApiResult<Value> {
    if let Err(held) = state.relocations.hold(index, token, by) {
        let auth = Peers::authorization(headers);
        let over = still_moving(state, index, &held, &auth).await == Some(false);
        if over {
            state.relocations.let_go(&held.token);
        }
        if !over || state.relocations.hold(index, token, by).is_err() {
            return Err(ApiError(WagonError::AlreadyExists(format!(
                "a shard of index `{index}` is being moved already (move `{}`, driven by \
                 node `{}`), and only one can be at a time. Nothing has changed; ask \
                 again when that one is done",
                held.token, held.by
            ))));
        }
    }
    if let Ok(mine) = state.engine.schema_of(index) {
        if mine.placement_version > version {
            state.relocations.let_go(token);
            return Err(ApiError(WagonError::AlreadyExists(format!(
                "node `{}` knows of a newer placement of index `{index}` than node `{by}`, \
                 which hears of it within seconds. Nothing has changed; ask again then",
                state.peers.node_id()
            ))));
        }
    }
    let version = state.engine.schema_of(index).map(|s| s.placement_version);
    Ok(json!({
        "frozen": state.relocations.keep_frozen(token),
        "version": version.ok(),
    }))
}

/// Whether the node that drives a move still does. `None` if it does not say.
pub(super) async fn still_moving(
    state: &AppState,
    index: &str,
    held: &relocate::Hold,
    auth: &Option<String>,
) -> Option<bool> {
    let peers: BTreeMap<String, String> = state.engine.peer_nodes().into_iter().collect();
    let op = PlacementOp::Moving {
        token: held.token.clone(),
    };
    let me = state.peers.node_id();
    let answer = ask(state, &peers, me, &held.by, index, &op, auth).await;
    answer.ok()?["moving"].as_bool()
}

/// Let writes through again if the node driving the move no longer is.
///
/// It says so itself unless it was stopped halfway, and then this index would
/// refuse writes for minutes for a move nobody is making.
fn watch(state: &AppState, auth: Option<String>, index: &str, token: &str) {
    // What the other nodes go by is about to change without this one being
    // told until the end.
    state.replicas.ask_again(index);
    let Some(held) = state.relocations.held(index).filter(|h| h.token == token) else {
        return;
    };
    let (of, index) = (state.clone(), index.to_string());
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(ASK_EVERY).await;
            match still_moving(&of, &index, &held, &auth).await {
                _ if !of.relocations.is_frozen_by(&held.token) => return,
                Some(true) => {
                    of.relocations.keep_frozen(&held.token);
                }
                Some(false) => {
                    tracing::warn!(%index, token = %held.token, by = %held.by,
                        "the node moving a shard of this index away no longer is; taking \
                         writes again");
                    // It may have got as far as telling the others.
                    of.replicas.ask_again(&index);
                    cleanup(&of, &held.token);
                    of.relocations.let_go(&held.token);
                    return;
                }
                None => {}
            }
        }
    });
    state.replicas.track(task.abort_handle());
}

async fn orchestrate(
    state: &AppState,
    headers: &HeaderMap,
    index: &str,
    shard: usize,
    from: &str,
    to: &str,
) -> ApiResult<Value> {
    let auth = Peers::authorization(headers);
    let me = state.peers.node_id().to_string();
    let schema = state.engine.schema_of(index)?;
    let count = schema.shards.max(1);
    if shard >= count {
        return Err(ApiError::bad_request(format!(
            "index `{index}` has {count} shard(s), so there is no shard {shard}."
        )));
    }
    if from == to {
        return Err(ApiError::bad_request(format!(
            "shard {shard} of index `{index}` is already on node `{from}`."
        )));
    }

    // Refuses a `to` that already holds the shard and a `from` that does
    // not, and is the one place the new placement is computed.
    let placement = relocate::placement_after(&schema, shard, from, to)?;

    // v1 moves the copy that leads the shard, and only that one. A replica
    // copy is fed by its leader's pushes, which keep arriving while the
    // files are being copied, so moving one needs the leader to be told to
    // hold off as well -- a second freeze, on a second node, for a case
    // nobody has yet asked for.
    let leader = schema
        .shard_nodes
        .as_ref()
        .and_then(|n| n.primary(shard))
        .unwrap_or_default()
        .to_string();
    if leader != from {
        return Err(ApiError::bad_request(format!(
            "node `{from}` holds a copy of shard {shard} of index `{index}` but \
             does not lead it -- `{leader}` does. Only the leading copy can be \
             moved today: a replica keeps receiving its leader's writes while it \
             is being copied, and nothing here tells the leader to stop. Move the \
             leading copy, or promote `{from}` first."
        )));
    }

    let peers: BTreeMap<String, String> = state.engine.peer_nodes().into_iter().collect();
    for node in [from, to] {
        if node != me && !peers.contains_key(node) {
            return Err(ApiError::bad_request(format!(
                "node `{node}` is not one of this node's peers, so this node \
                 cannot reach it. Pass --peer {node}=<url> on every node that \
                 names it."
            )));
        }
    }

    let before = schema
        .shard_nodes
        .clone()
        .unwrap_or(ShardNodes::Single(Vec::new()));
    let mut next = IndexSchema::clone(&schema);
    next.shard_nodes = Some(placement);
    next.placement_version += 1;

    let mut nodes: Vec<String> = schema
        .nodes()
        .into_iter()
        .chain(next.nodes())
        .map(str::to_string)
        .collect();
    nodes.sort();
    nodes.dedup();

    let token = mint(&me);
    let this = Move {
        state,
        peers: &peers,
        index,
        token: &token,
        auth: &auth,
    };
    let version = schema.placement_version;
    let outcome = match this.hold(&nodes, from, version).await {
        Ok(_)
            if state
                .engine
                .schema_of(index)
                .map(|s| s.placement_version)
                .ok()
                != Some(version) =>
        {
            Err(ApiError(WagonError::AlreadyExists(format!(
                "the placement of index `{index}` changed just now. Nothing has moved; ask \
                 again"
            ))))
        }
        Ok(_) => carry_out(&this, shard, from, to, &nodes, before, next).await,
        Err(e) => Err(e),
    };
    this.let_go(&nodes).await;
    outcome
}

/// The move itself, with the placement held on every one of `nodes`.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn carry_out(
    this: &Move<'_>,
    shard: usize,
    from: &str,
    to: &str,
    nodes: &[String],
    before: ShardNodes,
    mut next: IndexSchema,
) -> ApiResult<Value> {
    let Move {
        state,
        peers,
        index,
        token,
        auth,
    } = *this;
    let me = state.peers.node_id();

    // (1) Freeze, snapshot, stage. From here until the release, writes to
    //     this index are refused on the source and the shard's files do not
    //     change.
    let prepared = ask(
        state,
        peers,
        me,
        from,
        index,
        &manifest_request(shard, token),
        auth,
    )
    .await;
    // A prepare that the source completed and the coordinator never saw --
    // a timeout, a dropped connection -- leaves the source frozen. It
    // releases itself when the freeze expires, but minutes of refused
    // writes for a move nobody is driving is not a thing to wait out when
    // one more call ends it now.
    let prepared = match prepared {
        Ok(v) => v,
        Err(e) => {
            let _ = ask(
                state,
                peers,
                me,
                from,
                index,
                &release_request(token, None),
                auth,
            )
            .await;
            return Err(ApiError(WagonError::Internal(format!(
                "preparing shard {shard} of `{index}` on node `{from}` failed, and \
                 nothing has moved: {}",
                plain(&e)
            ))));
        }
    };
    let manifest: Manifest = serde_json::from_value(prepared).map_err(|e| {
        ApiError(WagonError::Internal(format!(
            "node `{from}` answered the prepare with something unreadable: {e}"
        )))
    })?;

    if !manifest.fields.is_empty() {
        next.fields = manifest.fields.clone();
    }

    // (2) The copy itself, pulled by the target straight from the source.
    //     The coordinator never touches the bytes.
    let install = PlacementOp::Install {
        shard,
        token: token.to_string(),
        from: from.to_string(),
        manifest: manifest.clone(),
        schema: next.clone(),
    };
    if let Err(e) = ask(state, peers, me, to, index, &install, auth).await {
        // Nothing has been told about a new placement, so putting the
        // source back is the whole of the undo.
        let _ = ask(
            state,
            peers,
            me,
            from,
            index,
            &release_request(token, None),
            auth,
        )
        .await;
        return Err(ApiError(WagonError::Internal(format!(
            "copying shard {shard} of `{index}` to node `{to}` failed, so the \
             placement is unchanged and node `{from}` is serving it again: {}",
            plain(&e)
        ))));
    }

    // The copy may have taken long, or this node may have been out of touch. A
    // source that has let writes through again has some that are not in it.
    let held = this.hold(nodes, from, next.placement_version - 1).await;
    if !matches!(held, Ok(true)) {
        let _ = this.ask(from, &release_request(token, None)).await;
        let why = held.map_or_else(
            |e| plain(&e),
            |_| format!("node `{from}` did not go on refusing writes while it ran"),
        );
        return Err(ApiError(WagonError::Internal(format!(
            "shard {shard} of `{index}` was copied to node `{to}` and the copy cannot be \
             used: {why}. The placement is unchanged and `{from}` is serving the shard"
        ))));
    }

    // (3) The target learns the new placement first, so that it is already
    //     serving the shard before anybody stops asking the source for it.
    let mut told = Vec::new();
    let mut not_told = Vec::new();
    if let Err(e) = tell_placement(state, peers, me, to, index, &next, true, auth).await {
        // No answer is not a no. It may lead the shard by now, and have told
        // others so.
        match this.went_by(to, next.placement_version).await {
            Some(true) => {}
            went => {
                if went.is_none() {
                    // The placement as it was is made the newer one, so that
                    // `to` gives the shard up again when it is back.
                    let mut back = IndexSchema::clone(&next);
                    back.shard_nodes = Some(before);
                    back.placement_version += 1;
                    for node in nodes.iter().filter(|n| *n != to) {
                        let _ =
                            tell_placement(state, peers, me, node, index, &back, false, auth).await;
                    }
                }
                let _ = this.ask(from, &release_request(token, None)).await;
                return Err(ApiError(WagonError::Internal(format!(
                    "node `{to}` has the files for shard {shard} of `{index}` and would \
                     not take the placement that puts it there ({}). `{from}` is serving \
                     the shard again; the copy on `{to}` is unused and will be \
                     overwritten by the next attempt.",
                    plain(&e)
                ))));
            }
        }
    }
    told.push(to.to_string());

    // (4) Everyone else, so that no node is still routing to the source
    //     when the source gives the shard up. An unreachable node is
    //     reported rather than fatal: it reads the schema again when it
    //     restarts, and until then it forwards to a node that will tell it
    //     it is wrong.
    //
    //     "Everyone else" is the nodes the old and new placements name, and
    //     not every peer: a node a placement does not name has no copy of
    //     this index's schema to correct, and telling it would answer `no
    //     such index` and report a problem that is not one.
    for node in nodes {
        if node == to || node == from {
            continue;
        }
        match tell_placement(state, peers, me, node, index, &next, false, auth).await {
            Ok(()) => told.push(node.clone()),
            Err(e) => not_told.push(json!({"node": node, "reason": plain(&e)})),
        }
    }

    // (5) And only now does the source stop serving it. The new placement
    //     travels with this call rather than through step (4), because the
    //     source is the one node for which adopting it is not always
    //     possible -- see `drop_shard`. Its copy of the files stays on disk
    //     unless giving the shard up leaves it holding none of the index.
    let drop_outcome = ask(
        state,
        peers,
        me,
        from,
        index,
        &release_request(token, Some(&next)),
        auth,
    )
    .await;
    let source_state = match drop_outcome {
        Ok(v) => v
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("released")
            .to_string(),
        Err(e) => {
            not_told.push(json!({"node": from, "reason": plain(&e)}));
            "still believes it holds the shard; it will read the new placement \
             when it restarts"
                .to_string()
        }
    };
    told.push(from.to_string());
    told.sort();
    told.dedup();

    Ok(json!({
        "acknowledged": true,
        "index": index,
        "shard": shard,
        "from": from,
        "to": to,
        "move": token,
        "snapshot": manifest.snapshot,
        "files": manifest.files.len(),
        "bytes": manifest.total_bytes,
        "placement": next.shard_nodes,
        "told": told,
        "not_told": not_told,
        "source": source_state,
    }))
}

fn manifest_request(shard: usize, token: &str) -> PlacementOp {
    PlacementOp::Prepare {
        shard,
        token: token.to_string(),
    }
}

fn release_request(token: &str, schema: Option<&IndexSchema>) -> PlacementOp {
    PlacementOp::Release {
        token: token.to_string(),
        committed: schema.is_some(),
        schema: schema.cloned(),
    }
}

fn plain(e: &ApiError) -> String {
    e.0.to_string()
}

/// Run one operation on `node`, here or over the wire.
///
/// A coordinator is often one of the two nodes in the move, and a node
/// does not know its own URL -- the peer table holds everyone else. So
/// "send it to myself" is a direct call, and every other node is an
/// ordinary forwarded request carrying the caller's credentials.
async fn ask(
    state: &AppState,
    peers: &BTreeMap<String, String>,
    me: &str,
    node: &str,
    index: &str,
    op: &PlacementOp,
    auth: &Option<String>,
) -> ApiResult<Value> {
    if node == me {
        let headers = HeaderMap::new();
        // Boxed, because one of the operations asks a node something itself.
        return Box::pin(run(state, &headers, index, op.clone())).await;
    }
    let url = peers.get(node).ok_or_else(|| {
        ApiError::bad_request(format!("node `{node}` is not one of this node's peers"))
    })?;
    let body = serde_json::to_vec(op).map_err(wagon_core::WagonError::from)?;
    let path = format!("/v1/indices/{index}/_schema");
    // These two take as long as the shard is big.
    let slow = matches!(
        op,
        PlacementOp::Prepare { .. } | PlacementOp::Install { .. }
    );
    let sender = if slow {
        state.peers.within(LONGEST)
    } else {
        Peers::clone(&state.peers)
    };
    let sending = sender.forward(
        url,
        &path,
        None,
        body.into(),
        "application/json",
        auth.as_deref(),
    );
    let answer = if slow {
        while_up(state, node, url, sending).await
    } else {
        sending.await
    };
    let (status, bytes) = answer.map_err(|e| ApiError(WagonError::Internal(e)))?;
    if !status.is_success() {
        return Err(ApiError::from_peer(status, &bytes));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        ApiError(WagonError::Internal(format!(
            "node `{node}` answered with something unreadable: {e}"
        )))
    })
}

/// Wait for an answer for as long as the node that owes it is up.
async fn while_up<T>(
    state: &AppState,
    node: &str,
    url: &str,
    sending: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let mut sending = std::pin::pin!(sending);
    let mut silent = 0;
    loop {
        tokio::select! {
            answer = &mut sending => return answer,
            () = tokio::time::sleep(ASK_EVERY) => {}
        }
        // A machine that loses power does not close its connections.
        silent = if state.peers.reachable(url).await {
            0
        } else {
            silent + 1
        };
        if silent == MAX_SILENT {
            return Err(format!("node `{node}` stopped answering"));
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Hand one node the new placement, and the index too if it may be `new` there.
async fn tell_placement(
    state: &AppState,
    peers: &BTreeMap<String, String>,
    me: &str,
    node: &str,
    index: &str,
    schema: &IndexSchema,
    new: bool,
    auth: &Option<String>,
) -> ApiResult<()> {
    let op = PlacementOp::Adopt {
        version: schema.placement_version,
        nodes: schema
            .shard_nodes
            .clone()
            .unwrap_or(ShardNodes::Single(Vec::new())),
        create: new.then(|| schema.clone()),
    };
    ask(state, peers, me, node, index, &op, auth)
        .await
        .map(|_| ())
}

// ------------------------------------------------------------ the source --

/// Freeze the index, snapshot the shard, stage it, describe it.
async fn prepare(state: &AppState, index: &str, shard: usize, token: &str) -> ApiResult<Value> {
    let data_dir = data_dir(state)?;
    let schema = state.engine.schema_of(index)?;
    let count = schema.shards.max(1);
    if shard >= count {
        return Err(ApiError::bad_request(format!(
            "index `{index}` has {count} shard(s), so there is no shard {shard}."
        )));
    }
    let me = state.peers.node_id().to_string();
    if !schema
        .shard_nodes
        .as_ref()
        .is_some_and(|n| n.copies(shard).contains(&me))
    {
        return Err(ApiError::bad_request(format!(
            "node `{me}` holds no copy of shard {shard} of index `{index}`, so it \
             has nothing to hand over."
        )));
    }
    one_write_stream(state, index)?;

    let over = state
        .relocations
        .freeze(index, shard, token)
        .map_err(ApiError::from)?;
    if let Some(over) = over {
        cleanup(state, &over);
    }

    let relocations = state.relocations.clone();
    let engine = state.engine.clone();
    let (index_s, token_s) = (index.to_string(), token.to_string());
    let staged_root = data_dir.join(WORK_DIR).join("out").join(token);
    let result = blocking(move || {
        // The freeze stops new writes; this waits out the ones already
        // inside a handler, so the snapshot cannot miss a write that has
        // been acknowledged.
        relocations.wait_quiet(&index_s, QUIESCE_MAX)?;

        let physical = relocate::physical_name(&index_s, count, shard);
        let taken = engine.snapshot()?;
        let id = relocate::snapshot_id_for(&taken, &physical)?;
        let live = relocate::shard_dir(&data_dir, &index_s, count, shard)
            .join("snapshots")
            .join(&id);
        if !live.exists() {
            return Err(WagonError::Internal(format!(
                "snapshot {id} of shard {shard} is not at {}",
                live.display()
            )));
        }
        // Staged out of the snapshotter's reach before a byte is served.
        // Snapshots are pruned on a schedule, and a prune in the middle of
        // a transfer would hand the target half a shard. Hard links where
        // the filesystem allows them, so this costs no space.
        if staged_root.exists() {
            std::fs::remove_dir_all(&staged_root)?;
        }
        if let Some(parent) = staged_root.parent() {
            std::fs::create_dir_all(parent)?;
        }
        wagon_ingest::fsutil::link_or_copy_dir_all(&live, &staged_root)?;

        let mut manifest = relocate::manifest_of(&staged_root, &index_s, shard, &physical, &id)?;
        manifest.fields = engine.schema_of(&index_s)?.fields;
        relocations.put_outgoing(
            &token_s,
            Outgoing {
                index: index_s.clone(),
                shard,
                dir: staged_root.clone(),
                manifest: manifest.clone(),
            },
        );
        tracing::info!(
            index = %index_s, shard, %id, files = manifest.files.len(),
            bytes = manifest.total_bytes, token = %token_s,
            "staged a shard for relocation; writes to this index are refused here \
             until the move is released"
        );
        Ok(manifest)
    })
    .await;

    match result {
        Ok(manifest) => Ok(serde_json::to_value(manifest).map_err(wagon_core::WagonError::from)?),
        Err(e) => {
            // A prepare that failed must not leave the index frozen: the
            // caller is about to give up and nothing else will release it.
            cleanup(state, token);
            Err(e)
        }
    }
}

/// Hand back a range of a staged file.
async fn serve_file(
    state: &AppState,
    token: &str,
    path: &str,
    offset: u64,
    len: u64,
) -> ApiResult<Vec<u8>> {
    let out = state.relocations.outgoing(token).ok_or_else(|| {
        ApiError(WagonError::DocNotFound(format!(
            "this node is staging nothing for move `{token}`. Either the move was \
             released, or it was prepared on another node."
        )))
    })?;
    let full = relocate::safe_join(&out.dir, path)?;
    if out.manifest.files.iter().all(|f| f.path != path) {
        return Err(ApiError::bad_request(format!(
            "`{path}` is not part of move `{token}`"
        )));
    }
    let want = if len == 0 {
        CHUNK_BYTES
    } else {
        len.min(CHUNK_BYTES)
    };
    blocking(move || relocate::read_range(&full, offset, want)).await
}

/// Let writes through again, and -- when the move committed -- stop
/// serving the shard.
///
/// Dropping the shard is a placement change like any other, except for the
/// case the ordinary route cannot express: a source that held nothing else
/// of this index cannot *open* the index under the new placement, because
/// a node named for none of an index's shards has no index to open. There
/// the right answer is to delete it here, which is what draining a node
/// means.
async fn release(
    state: &AppState,
    index: &str,
    token: &str,
    committed: bool,
    schema: Option<IndexSchema>,
) -> ApiResult<Value> {
    let mut source = "released; writes to this index are flowing again".to_string();
    if committed {
        let next = schema.ok_or_else(|| {
            ApiError::bad_request(
                "a release that commits a move has to carry the placement the \
                 source is giving the shard up for; this one does not."
                    .to_string(),
            )
        })?;
        let nodes = next.shard_nodes.unwrap_or(ShardNodes::Single(Vec::new()));
        // Once, or the caller finds this index refusing writes until the hold
        // on them runs out.
        source = match go_by(state, index, next.placement_version, nodes).await {
            Ok(now) => now,
            Err(e) => {
                cleanup(state, token);
                return Err(e);
            }
        };
    }
    // Last, and unconditionally: a release that failed to drop the shard
    // must still let writes through, or a failed move leaves an index
    // read-only until the freeze expires.
    cleanup(state, token);
    Ok(json!({"acknowledged": true, "source": source}))
}

/// Go by a newer placement of an index, and say what that came to here.
///
/// Mostly this is [`Engine::adopt_placement`]. What that cannot express is a
/// node whose last shard of an index has moved away: named for none of them,
/// it has no index to open. Going on under the old placement it would still
/// lead a shard that is somewhere else, and take writes to it that no other
/// node ever sees. So the index is deleted here, which is what draining a node
/// means, and the copy that was handed over is the reason it is safe.
///
/// Fields added meanwhile are no part of a placement and no reason to refuse
/// one. They come from the leader.
///
/// [`Engine::adopt_placement`]: crate::engine::Engine::adopt_placement
pub(crate) async fn go_by(
    state: &AppState,
    index: &str,
    version: u64,
    nodes: ShardNodes,
) -> ApiResult<String> {
    let me = state.peers.node_id().to_string();
    let Ok(mine) = state.engine.schema_of(index) else {
        // Already gone. Asking twice must be safe.
        return Ok("holds nothing of this index".into());
    };
    let mut next = mine.clone();
    next.placement_version = version;
    next.shard_nodes = Some(nodes);
    let count = next.shards.max(1);
    let still_mine = (0..count).any(|i| {
        next.shard_nodes
            .as_ref()
            .is_some_and(|n| n.copies(i).contains(&me))
    });
    let engine = state.engine.clone();
    let name = index.to_string();
    if still_mine {
        blocking(move || engine.adopt_placement(&name, next)).await?;
        return Ok(
            "stopped serving the shard; its files stay on disk here until they \
             are removed by hand"
                .into(),
        );
    }
    if !next.placement_supersedes(&mine) {
        return Err(ApiError(WagonError::NotLeader(format!(
            "node `{me}` was told that it holds none of index `{index}` any more, by a \
             placement older than its own"
        ))));
    }
    blocking(move || engine.delete_index(&name)).await?;
    Ok("held no other shard of this index, so the index was deleted here".into())
}

fn cleanup(state: &AppState, token: &str) {
    if let Some(out) = state.relocations.release(token) {
        if out.dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&out.dir) {
                tracing::warn!(dir = %out.dir.display(), error = %e,
                    "could not remove a relocation staging directory");
            }
        }
    }
}

// ------------------------------------------------------------ the target --

#[allow(clippy::too_many_arguments)]
async fn install(
    state: &AppState,
    headers: &HeaderMap,
    index: &str,
    shard: usize,
    token: &str,
    from: &str,
    manifest: Manifest,
    schema: IndexSchema,
) -> ApiResult<Value> {
    let data_dir = data_dir(state)?;
    let me = state.peers.node_id().to_string();
    let count = schema.shards.max(1);
    if manifest.index != index || manifest.shard != shard {
        return Err(ApiError::bad_request(format!(
            "the manifest describes shard {} of `{}` and this request is about \
             shard {shard} of `{index}`",
            manifest.shard, manifest.index
        )));
    }
    if !schema
        .shard_nodes
        .as_ref()
        .is_some_and(|n| n.copies(shard).contains(&me))
    {
        return Err(ApiError::bad_request(format!(
            "the placement in this install names {:?} for shard {shard} and this \
             node is `{me}`. A node must not take a shard nobody will ask it for.",
            schema
                .shard_nodes
                .as_ref()
                .map(|n| n.copies(shard).to_vec())
                .unwrap_or_default()
        )));
    }
    if state.engine.schema_of(index).is_ok() {
        one_write_stream(state, index)?;
    }
    let peers: BTreeMap<String, String> = state.engine.peer_nodes().into_iter().collect();
    let url = peers.get(from).cloned().ok_or_else(|| {
        ApiError::bad_request(format!(
            "node `{from}` is holding the shard and is not one of this node's \
             peers, so its files cannot be fetched. Pass --peer {from}=<url> here."
        ))
    })?;
    let auth = Peers::authorization(headers);

    state.relocations.start_import(token)?;
    let outcome = install_inner(
        state, &data_dir, index, shard, count, token, &url, &manifest, &auth,
    )
    .await;
    state.relocations.finish_import(token);
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn install_inner(
    state: &AppState,
    data_dir: &std::path::Path,
    index: &str,
    shard: usize,
    count: usize,
    token: &str,
    url: &str,
    manifest: &Manifest,
    auth: &Option<String>,
) -> ApiResult<Value> {
    use wagon_snapshot::{LocalDirStore, SnapshotStore};

    let dir = relocate::shard_dir(data_dir, index, count, shard);

    let (dir_c, snapshot) = (dir.clone(), manifest.snapshot.clone());
    let staging = blocking(move || {
        // Anything an earlier life left in this shard's directory is not
        // merged with what is arriving: a restore replaces the live
        // directories wholesale, and a stale snapshot sitting beside the
        // imported one could be the one a restart picks. The write log is
        // left alone -- on a one-shard index it lives here and belongs to
        // the node, not to the shard.
        relocate::clear_shard_payload(&dir_c)?;
        std::fs::create_dir_all(dir_c.join("snapshots"))?;
        let store = LocalDirStore::new(dir_c.join("snapshots"))?;
        store.clean_staging()?;
        store.staging_dir(&snapshot)
    })
    .await?;

    let pulled = pull_all(state, url, index, token, manifest, &staging, auth).await;
    let finished = match pulled {
        Ok(()) => {
            let (staging_c, manifest_c) = (staging.clone(), manifest.clone());
            let (dir_c, snapshot) = (dir.clone(), manifest.snapshot.clone());
            blocking(move || {
                // Checked before the checkpoint is rewritten, because the
                // rewrite changes a file the manifest describes.
                relocate::verify(&staging_c, &manifest_c)?;
                relocate::hand_over(&staging_c, &dir_c)?;
                let store = LocalDirStore::new(dir_c.join("snapshots"))?;
                // One rename after one fsync of the tree. Before it there
                // is a `.staging-` directory nothing lists and every boot
                // sweeps; after it there is a complete shard. The target
                // cannot mistake one for the other.
                store.publish(&snapshot, &staging_c)?;
                Ok(())
            })
            .await
        }
        Err(e) => Err(e),
    };

    if let Err(e) = finished {
        let dir_c = dir.clone();
        let _ = blocking(move || {
            if let Ok(store) = LocalDirStore::new(dir_c.join("snapshots")) {
                let _ = store.clean_staging();
            }
            relocate::clear_shard_payload(&dir_c)
        })
        .await;
        return Err(ApiError(WagonError::Storage(format!(
            "shard {shard} of `{index}` did not arrive whole, so nothing was \
             installed and this node still holds no copy of it: {}",
            plain(&e)
        ))));
    }

    tracing::info!(
        %index, shard, snapshot = %manifest.snapshot, files = manifest.files.len(),
        bytes = manifest.total_bytes, %token,
        "installed a relocated shard"
    );
    Ok(json!({
        "acknowledged": true,
        "index": index,
        "shard": shard,
        "snapshot": manifest.snapshot,
        "files": manifest.files.len(),
        "bytes": manifest.total_bytes,
    }))
}

/// Fetch every file of the manifest into the staging directory.
async fn pull_all(
    state: &AppState,
    url: &str,
    index: &str,
    token: &str,
    manifest: &Manifest,
    staging: &std::path::Path,
    auth: &Option<String>,
) -> ApiResult<()> {
    for entry in &manifest.files {
        let dest = relocate::safe_join(staging, &entry.path)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let mut file = std::fs::File::create(&dest).map_err(io)?;
        let mut at = 0u64;
        // An empty file is still a file: one request would return nothing
        // and the loop below would never run, so it is created and left.
        while at < entry.len {
            let want = CHUNK_BYTES.min(entry.len - at);
            let op = PlacementOp::File {
                token: token.to_string(),
                path: entry.path.clone(),
                offset: at,
                len: want,
            };
            let body = serde_json::to_vec(&op).map_err(wagon_core::WagonError::from)?;
            let path = format!("/v1/indices/{index}/_schema");
            let (status, bytes) = state
                .peers
                .forward(
                    url,
                    &path,
                    None,
                    body.into(),
                    "application/json",
                    auth.as_deref(),
                )
                .await
                .map_err(|e| ApiError(WagonError::Internal(e)))?;
            if !status.is_success() {
                return Err(ApiError::from_peer(status, &bytes));
            }
            if bytes.is_empty() {
                return Err(ApiError(WagonError::Storage(format!(
                    "`{}` stopped arriving at {at} of {} bytes",
                    entry.path, entry.len
                ))));
            }
            use std::io::Write;
            file.write_all(&bytes).map_err(io)?;
            at += bytes.len() as u64;
        }
        wagon_ingest::fsutil::sync_file_all(&file).map_err(io)?;
    }
    Ok(())
}

fn io(e: std::io::Error) -> ApiError {
    ApiError(WagonError::Storage(e.to_string()))
}

// ----------------------------------------------------------------- bits ---

fn data_dir(state: &AppState) -> ApiResult<std::path::PathBuf> {
    state
        .engine
        .data_dir()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| {
            ApiError::bad_request(
                "this engine keeps no files, so it has no shard to move. Relocation \
                 is for the Tantivy engine."
                    .to_string(),
            )
        })
}

/// A move reads one log offset and writes one back, so it understands one
/// write stream. With several, a shard's position is a vector and the
/// single number a checkpoint records per source name would be a guess.
fn one_write_stream(state: &AppState, index: &str) -> ApiResult<()> {
    let streams = state.engine.log_streams(index).unwrap_or_default();
    if streams.len() > 1 {
        return Err(ApiError::bad_request(format!(
            "index `{index}` has {} write streams on this node, and a shard can \
             only be moved between nodes running one. Each stream has its own \
             offset sequence and a moved shard has to resume against all of them; \
             nothing works that out yet. Run with --write-streams 1 to move it.",
            streams.len()
        )));
    }
    Ok(())
}

// ------------------------------------------------------------ the freeze --

/// Refuse writes to an index that is being moved, and count the ones that
/// got past.
///
/// Innermost of the router's layers, so it sits closest to the handlers: a
/// write is counted for exactly as long as it is being applied, which is
/// the window the snapshot has to wait out. A refusal here is a `409
/// not_leader`, the same discriminant a superseded leader answers with,
/// because it carries the same instruction -- this node will not take this
/// write, send it to whichever node the placement names.
pub async fn freeze_layer(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();

    // Node-to-node traffic is exempt, exactly as it is for replication: a
    // push to a replica of some *other* node's shard has nothing to do with
    // the shard being moved, and refusing it would make an unrelated
    // replica fall behind for the length of the move.
    if path.starts_with("/_internal/") {
        return next.run(request).await;
    }

    let ticket = match writes_to(&method, &path) {
        Writes::Nothing => None,
        Writes::Index(index) => match state.relocations.admit(&index) {
            Ok(ticket) => Some(ticket),
            Err(why) => return refusal(&why),
        },
        // A bulk request that names its index per line. Which indices it
        // touches is in the body, and reading the body here to find out
        // would mean buffering every bulk request on the off-chance a move
        // is running. A move is rare and short; refusing index-less bulk
        // for its duration is the conservative answer, and the alternative
        // -- letting it through and hoping it names a different index -- is
        // the one that loses writes.
        Writes::Several => match state.relocations.admit_any() {
            Ok(ticket) => Some(ticket),
            Err(why) => return refusal(&why),
        },
    };

    let response = next.run(request).await;
    drop(ticket);
    response
}

fn refusal(why: &str) -> Response {
    let error = WagonError::NotLeader(why.to_string());
    let status =
        StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(crate::error::ErrorBody::of(&error))).into_response()
}

enum Writes {
    Nothing,
    Index(String),
    Several,
}

/// Which index, if any, this request writes to.
///
/// The same answer the replication layer uses, from the same table, so the
/// two cannot come to disagree about what a write is.
fn writes_to(method: &str, path: &str) -> Writes {
    use wagon_auth::policy::Action;
    use wagon_auth::request::{required, Required};
    match required(method, path) {
        Some(Required::Action(Action::Write(index))) => Writes::Index(index),
        Some(Required::Action(Action::WriteAny)) => Writes::Several,
        _ => Writes::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_write_routes_are_the_ones_a_move_holds_off() {
        assert!(matches!(
            writes_to("POST", "/v1/indices/posts/_doc"),
            Writes::Index(ref i) if i == "posts"
        ));
        assert!(matches!(
            writes_to("POST", "/posts/_bulk"),
            Writes::Index(ref i) if i == "posts"
        ));
        assert!(matches!(
            writes_to("DELETE", "/v1/indices/posts/_doc/1"),
            Writes::Index(ref i) if i == "posts"
        ));
        assert!(matches!(writes_to("POST", "/_bulk"), Writes::Several));
    }

    #[test]
    fn a_read_is_never_held_off_by_a_move() {
        // The whole promise of this design is that a move costs writes and
        // not reads. A read refused here would break it silently.
        for (method, path) in [
            ("POST", "/v1/indices/posts/_search"),
            ("GET", "/v1/indices/posts/_doc/1"),
            ("POST", "/posts/_search"),
            ("GET", "/healthz"),
            ("GET", "/_cat/shards"),
        ] {
            assert!(matches!(writes_to(method, path), Writes::Nothing));
        }
    }

    #[test]
    fn a_refusal_is_a_409_that_says_where_to_go() {
        let response = refusal("shard 2 of index `posts` is being moved");
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
}
