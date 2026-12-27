//! `POST /v1/indices/{index}/_schema`: change a placement and move the data.
//!
//! The `PUT` on this path, in [`super::cluster::put_schema`], adopts a
//! placement a node already satisfies -- it is the one hop a promotion
//! makes, and it copies nothing. The `POST` is the other half: *make this
//! placement true*, including moving a shard's files to a node that does
//! not have them. It is the call that lets a cluster be grown or drained.
//!
//! One path, five operations, because the privilege table in `wagon-auth`
//! already grants `Administer` on `{index}/_schema` and a move needs
//! exactly that. Splitting it into five paths would mean five new
//! privilege entries for one feature, and a route whose privilege anybody
//! forgot is a route that is refused for everybody. The operator ever
//! sends only `relocate`; the other four are this node asking another, and
//! arrive with the caller's own credentials so that going through a
//! coordinator grants nothing extra.
//!
//! ```text
//! POST /v1/indices/posts/_schema  {"op":"relocate","shard":2,"from":"a","to":"b"}
//!
//!   coordinator            a (source)                b (target)
//!   ───────────            ──────────                ──────────
//!   prepare  ──────────▶   freeze writes
//!                          snapshot shard 2
//!                          stage + manifest
//!   ◀──────────────────    manifest
//!   install  ──────────────────────────────────────▶ fetch every file from a,
//!                                                    check length + digest,
//!                                                    publish into shard-2
//!   PUT _schema ───────────────────────────────────▶ opens shard 2, serves it
//!   PUT _schema ──▶ every other node
//!   drop     ──────────▶   stops serving shard 2,
//!                          unfreezes writes
//! ```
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

use super::{blocking, AppState};
use crate::error::{ApiError, ApiResult};
use crate::forward::Peers;
use crate::relocate::{self, Manifest, Outgoing, PlacementOp, CHUNK_BYTES, QUIESCE_MAX, WORK_DIR};
use wagon_core::schema::IndexSchema;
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
            let out = orchestrate(&state, &headers, &index, shard, &from, &to).await?;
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
        PlacementOp::Prepare { shard, token } => prepare(state, index, shard, &token).await,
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

fn mint(node: &str) -> String {
    let n = MOVES.fetch_add(1, Ordering::Relaxed);
    let ms = wagon_ingest::now_ms();
    format!("mv-{node}-{ms}-{n}")
}

#[allow(clippy::too_many_lines)]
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

    let mut next = IndexSchema::clone(&schema);
    next.shard_nodes = Some(placement.clone());
    next.placement_version += 1;

    let token = mint(&me);

    // (1) Freeze, snapshot, stage. From here until the release, writes to
    //     this index are refused on the source and the shard's files do not
    //     change.
    let prepared = ask(
        state,
        &peers,
        &me,
        from,
        index,
        &manifest_request(shard, &token),
        &auth,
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
                &peers,
                &me,
                from,
                index,
                &release_request(&token, None),
                &auth,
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

    // (2) The copy itself, pulled by the target straight from the source.
    //     The coordinator never touches the bytes.
    let install = PlacementOp::Install {
        shard,
        token: token.clone(),
        from: from.to_string(),
        manifest: manifest.clone(),
        schema: next.clone(),
    };
    if let Err(e) = ask(state, &peers, &me, to, index, &install, &auth).await {
        // Nothing has been told about a new placement, so putting the
        // source back is the whole of the undo.
        let _ = ask(
            state,
            &peers,
            &me,
            from,
            index,
            &release_request(&token, None),
            &auth,
        )
        .await;
        return Err(ApiError(WagonError::Internal(format!(
            "copying shard {shard} of `{index}` to node `{to}` failed, so the \
             placement is unchanged and node `{from}` is serving it again: {}",
            plain(&e)
        ))));
    }

    // (3) The target learns the new placement first, so that it is already
    //     serving the shard before anybody stops asking the source for it.
    let mut told = Vec::new();
    let mut not_told = Vec::new();
    match tell_placement(state, &peers, &me, to, index, &next, &auth).await {
        Ok(()) => told.push(to.to_string()),
        Err(e) => {
            let _ = ask(
                state,
                &peers,
                &me,
                from,
                index,
                &release_request(&token, None),
                &auth,
            )
            .await;
            return Err(ApiError(WagonError::Internal(format!(
                "node `{to}` has the files for shard {shard} of `{index}` and would \
                 not take the placement that puts it there ({}). The placement is \
                 unchanged and `{from}` is serving the shard again; the copy on \
                 `{to}` is unused and will be overwritten by the next attempt.",
                plain(&e)
            ))));
        }
    }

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
    let mut others: Vec<String> = schema
        .nodes()
        .iter()
        .map(|s| (*s).to_string())
        .chain(next.nodes().iter().map(|s| (*s).to_string()))
        .collect();
    others.sort();
    others.dedup();
    for node in others {
        if node == *to || node == *from {
            continue;
        }
        match tell_placement(state, &peers, &me, &node, index, &next, &auth).await {
            Ok(()) => told.push(node),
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
        &peers,
        &me,
        from,
        index,
        &release_request(&token, Some(&next)),
        &auth,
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
        "placement": placement,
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
        return run(state, &headers, index, op.clone()).await;
    }
    let url = peers.get(node).ok_or_else(|| {
        ApiError::bad_request(format!("node `{node}` is not one of this node's peers"))
    })?;
    let body = serde_json::to_vec(op).map_err(wagon_core::WagonError::from)?;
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
    serde_json::from_slice(&bytes).map_err(|e| {
        ApiError(WagonError::Internal(format!(
            "node `{node}` answered with something unreadable: {e}"
        )))
    })
}

/// Hand one node the new placement, through the route that already exists
/// for it.
///
/// Deliberately `PUT /v1/indices/{index}/_schema` and not a mechanism of
/// this module's own: that route is how a promotion propagates and how a
/// node adopts a placement today, and a second way of saying the same
/// thing is a second way for two nodes to disagree.
async fn tell_placement(
    state: &AppState,
    peers: &BTreeMap<String, String>,
    me: &str,
    node: &str,
    index: &str,
    schema: &IndexSchema,
    auth: &Option<String>,
) -> ApiResult<()> {
    if node == me {
        let engine = state.engine.clone();
        let (index, schema) = (index.to_string(), schema.clone());
        return blocking(move || engine.adopt_placement(&index, schema)).await;
    }
    let url = peers.get(node).ok_or_else(|| {
        ApiError::bad_request(format!("node `{node}` is not one of this node's peers"))
    })?;
    let body = serde_json::to_vec(schema).map_err(wagon_core::WagonError::from)?;
    let path = format!("/v1/indices/{index}/_schema");
    let (status, bytes) = state
        .peers
        .put(url, &path, body.into(), "application/json", auth.as_deref())
        .await
        .map_err(|e| ApiError(WagonError::Internal(e)))?;
    if status.is_success() {
        Ok(())
    } else {
        Err(ApiError::from_peer(status, &bytes))
    }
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

    state
        .relocations
        .freeze(index, shard, token)
        .map_err(ApiError::from)?;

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

        let manifest = relocate::manifest_of(&staged_root, &index_s, shard, &physical, &id)?;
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
        source = drop_shard(state, index, next).await?;
    }
    // Last, and unconditionally: a release that failed to drop the shard
    // must still let writes through, or a failed move leaves an index
    // read-only until the freeze expires.
    cleanup(state, token);
    Ok(json!({"acknowledged": true, "source": source}))
}

/// Stop holding whatever the new placement no longer names this node for.
///
/// Mostly this is an ordinary [`Engine::adopt_placement`], the same call
/// every other node makes. The case it exists for is the one that call
/// cannot express: a node whose last shard of an index has moved away
/// cannot *open* the index under the new placement -- a node named for
/// none of an index's shards has no index to open, so `adopt_placement`
/// would fail and roll the placement back, leaving this node convinced it
/// still leads a shard that is now somewhere else. There, deleting the
/// index here is what draining a node means, and the copy that was just
/// handed over is the reason it is safe.
///
/// [`Engine::adopt_placement`]: crate::engine::Engine::adopt_placement
async fn drop_shard(state: &AppState, index: &str, next: IndexSchema) -> ApiResult<String> {
    let me = state.peers.node_id().to_string();
    if state.engine.schema_of(index).is_err() {
        // Already gone. Asking twice must be safe.
        return Ok("holds nothing of this index".into());
    }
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
        state, &data_dir, index, shard, count, token, &url, &manifest, &schema, &auth,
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
    schema: &IndexSchema,
    auth: &Option<String>,
) -> ApiResult<Value> {
    use wagon_snapshot::{LocalDirStore, SnapshotStore};

    let dir = relocate::shard_dir(data_dir, index, count, shard);

    // Where this node's own log for the index has got to. Everything in it
    // predates the shard arriving, so the imported checkpoint is rewritten
    // to say exactly that -- see `relocate::rewrite_checkpoint`, which is
    // the one piece of a move that is not a file copy.
    let local_streams = state.engine.log_streams(index).unwrap_or_default();
    let local_end = local_log_end(state, index, count);

    let engine = state.engine.clone();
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
            let (dir_c, streams, snapshot) = (
                dir.clone(),
                local_streams.clone(),
                manifest.snapshot.clone(),
            );
            blocking(move || {
                // Checked before the checkpoint is rewritten, because the
                // rewrite changes a file the manifest describes.
                relocate::verify(&staging_c, &manifest_c)?;
                relocate::rewrite_checkpoint(&staging_c, &streams, local_end)?;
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

    // A node that did not have this index at all has to be given it, or
    // there is nothing for the placement change to be adopted into. It is
    // created with the placement as it will be, so the `PUT _schema` that
    // follows is a no-op here rather than a second change.
    let created = if state.engine.schema_of(index).is_err() {
        let schema = schema.clone();
        blocking(move || engine.create_index(schema).map(|_| ())).await?;
        true
    } else {
        false
    };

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
        "created_index": created,
        "resume_at": local_end,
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

/// Where this node's own log for `index` has reached, in its own numbering.
///
/// Every shard of an index on one node shares that node's log, and each
/// shard's writer has advanced its fence over every record in it -- so any
/// shard already here answers the question. No shard here means no log
/// here, which is offset zero.
fn local_log_end(state: &AppState, index: &str, count: usize) -> u64 {
    let checkpoint = state.engine.checkpoint();
    (0..count)
        .filter_map(|i| {
            checkpoint
                .offsets
                .get(&relocate::physical_name(index, count, i))
                .copied()
        })
        .max()
        .unwrap_or(0)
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
