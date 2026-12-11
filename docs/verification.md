# Verification

Kaus ships 480-odd unit and integration tests. They prove that each crate does
what its author intended. They do not prove that a binary built from a clean
checkout, started on an empty directory, actually behaves the way the README
says — nor that it survives being killed.

That is what the scripts in `scripts/` are for. They run a real `kausd` over
real HTTP and assert on what comes back.

| Script | What it proves | Needs | Runtime |
|---|---|---|---|
| [`scripts/verify.sh`](../scripts/verify.sh) | 212 checks against a real `kausd`: every query type, the counter claim, Indic tokenisation, durability under SIGKILL, `kausctl`, the error envelope | `curl`, `python3`, a built `kausd` | ~45 s after the build |
| [`scripts/verify-docker.sh`](../scripts/verify-docker.sh) | 27 checks against the shipped container image: non-root, healthcheck, seeded API, restart recovery | Docker | ~10 min with a cold build |

Both print one `PASS`/`FAIL` line per check and exit non-zero if any failed.

---

## Running them

```bash
# Everything, from a clean checkout. Builds first.
./scripts/verify.sh

# Against binaries you already built.
cargo build --release --bin kausd --bin kausctl
./scripts/verify.sh --no-build

# Point it at binaries somewhere else.
KAUSD=/usr/local/bin/kausd KAUSCTL=/usr/local/bin/kausctl ./scripts/verify.sh --no-build
```

```bash
# Build the image and verify it.
./scripts/verify-docker.sh

# Verify an image that already exists.
KAUS_IMAGE=kaus:dev ./scripts/verify-docker.sh --no-build

# If the Docker VM's own disk is tight, bind-mount the data directory from the
# host instead of creating a named volume.
KAUS_DOCKER_DATA=/tmp/kaus-docker-data ./scripts/verify-docker.sh --no-build
```

`verify.sh` picks its own ephemeral port and its own directory under `$TMPDIR`,
kills the server from an `EXIT`/`INT`/`TERM` trap, and removes the directory
afterwards. Nothing it does touches `./data` or port 8080, so it is safe to run
while you have a `kausd` of your own up. On failure it keeps the server log at
`$TMPDIR/kaus-verify-failed.log` and says so.

`verify-docker.sh` exits 0 with a `SKIP:` line if Docker is not installed or the
daemon is not reachable, so it can sit in a pipeline that does not always have
one.

---

## What `verify.sh` proves, section by section

1. **Boot, `/healthz`, `/readyz`** — the process answers, readiness is green
   after recovery, `/readyz` carries a checkpoint, and `/openapi.yaml` is served.
2. **Index lifecycle** — create (201), re-sending an identical schema (200
   no-op), a *different* schema for the same index (409), schema and stats
   round-trip, the index appears in the list.
3. **Bulk load** — `examples/demo-corpus.json` goes in through `_bulk`, 60
   documents, no per-item errors, contiguous log offsets, and the count agrees.
4. **Every query type** — `match_all`, `match_none`, `term` (keyword and bool),
   `terms` (including the empty list, which matches nothing), `range` on both
   sides, `exists`, `match` with `or` and `and`, `multi_match` with per-field
   boosts, `phrase` (including that it respects order), `phrase_prefix`,
   `prefix` with and without `case_insensitive`, `fuzzy` (both a hit and a
   non-hit), `wildcard`, `regexp`, `bool` with `minimum_should_match` 1 and 2,
   `bool` with `filter` + `must_not`, `const_score` (asserting the constant
   actually lands), and `boost` (asserting it multiplies the measured baseline
   score by exactly 3).
5. **Expressions** — `script_score` in `replace` and `multiply` modes, with
   `min_score` pruning, reading fast fields, counters and request `params`;
   `script_filter`; `sort` on `_expr`; and that `_expr` without an `expr` is a
   400 rather than a silent default.
6. **The counter claim** — the headline property. The same `script_score` query
   is run, a counter is bumped through `_counters` with **no** `?refresh`, and
   the same query is run again. The score must change (0 → 500 for
   `saturation(likes, 50) * 1000` after `+50`), and `num_docs` and the
   document's doc-store version must be **unchanged** — i.e. no reindex
   happened. `set`, `add_to_set`, `trim_set`, `remove_from_set` and a negative
   `incr` are all exercised, and the counter is returned to zero.
7. **The shipped feed query** — `examples/home-feed-query.json`, asserted to
   total 60. This is a regression guard: it once returned 1. Also checked: it
   collapses to one hit per author, every hit carries its inner hits, hits are
   ordered by score, and no inner hit outranks its group head.
8. **Collapse** — groups are homogeneous, no group repeats, the total stays
   uncollapsed, and `inner_hits` is respected (including when it is absent).
9. **Aggregations** — all six. `terms` (with `size`, and over a multi-valued
   field), `range`, `cardinality`, `value_count`, `stats` (with the avg checked
   against sum/count), and `filter` with a nested sub-aggregation.
   **`cardinality` is asserted to be exact**, not approximate: 6 authors, 6
   languages, 60 unique ids. Aggregations are also checked to run over the
   query's result set rather than the whole index.
10. **Indic tokenisation** — `_analyze` on Telugu, Tamil, Kannada, Malayalam and
    Hindi, against **exact expected token lists**. A tokeniser that splits on
    "anything that is not a letter" fractures these at vowel signs and viramas,
    which is the failure this is here to catch. Each token's `start_offset` and
    `end_offset` are also sliced back out of the original UTF-8 and compared to
    the token, which is where a byte/character confusion would show. Finally,
    two words taken from the corpus are searched for, so tokenisation is proved
    to be correct at index time and not only in `_analyze`.
11. **Document store** — `_doc` get, `_mget` (including that a missing id is
    `found: false` and not an error), `_update` with `upsert`, `set`,
    `append_unique`, `incr`, `remove_values`, `set_if_absent`, that an
    undeclared field is rejected (SPEC: no dynamic mapping), create-if-absent
    via `if_version=0`, compare-and-set, the 409s for both, and delete.
12. **`_count` and `_explain`** — with and without a query; a matching and a
    non-matching document; and that `_explain` sees request `params`.
13. **Named queries** — register, list, run with defaults, run with parameters,
    confirm the parameter actually changes the result, 404 for an unregistered
    name, delete. The shipped feed is registered and run as a template too.
14. **Cursor paging** — pages through the whole corpus and asserts every
    document appears **exactly once**, with no duplicates and nothing missed. A
    forged cursor is asserted to be rejected.
15. **Refresh semantics** — `?refresh=wait_for` and `?refresh=true` are both
    read-your-writes for *search*; a write with no refresh is immediately
    visible in the *document store* (which does not go through the index) and
    becomes searchable after `_refresh`.
16. **Metrics** — `/metrics` is Prometheus text and carries
    `kaus_http_requests_total`, `kaus_http_request_duration_seconds`,
    `kaus_writes_total`, `kaus_searches_total` and
    `kaus_search_duration_seconds`. Also asserted: requests are labelled by
    *matched route* (`/v1/indices/{index}/_search`), not by concrete path, so
    document ids cannot become label cardinality.
17. **Snapshot and graceful restart** — snapshot, SIGTERM, restart. Documents,
    the document store, the log offset, registered named queries and
    searchability all have to come back.
18. **SIGKILL mid-write** — this is the one that matters. A snapshot is taken so
    that everything after it lives only in the WAL tail. A background writer is
    started, recording the id of every write the server answered 2xx to. Once at
    least 30 are acknowledged, the server is `kill -9`ed **while the writer is
    still going**. On restart the script asserts (a) recovery reports a non-zero
    replay count, (b) **every** acknowledged id is present, and (c) after a
    commit they are all searchable. With `--wal-sync always` the contract is
    absolute: a 2xx means it is on disk.
19. **`kausctl`** — `health`, `index list`, `index get`, `doc get`, `doc put`,
    `doc delete`, `search`, `count`, `analyze` (on Telugu), `bulk`,
    `query list`, `query run`, `snapshot`, and that it exits non-zero when the
    server returns an error.
20. **Error paths** — the uniform `{"error":{"type","message"}}` envelope is
    asserted *structurally* (exactly one key `error`, with `type` and a
    non-empty `message`) for: an unknown field type, an empty schema, an unknown
    query type, a query on an undeclared field, truncated JSON, an unparseable
    regexp, a catastrophic-backtracking pattern, an unparseable expression, a
    missing index (search, get, delete), a missing document, an unknown route,
    a bad `_bulk` line (which must fail that item *only*), `_analyze` without
    text, and collapse on a non-fast field.
21. **Graceful shutdown** — with a shutdown grace period, `/readyz` must go 503
    **while** `/healthz` is still 200 and the listener is still accepting. That
    is the ordering a load balancer depends on.

---

## Known failure: `verify.sh` is red, and should be

One check fails against the engine as it stands. It is a real defect, found by
this suite, and it has deliberately **not** been weakened to make CI green.

```
FAIL  the version a CAS write reports is the version that is stored
```

### What happens

`POST /v1/indices/{index}/_doc?if_version=N` reports a document-store version
that is one behind the version actually stored.

```console
$ curl -XPOST 'localhost:8080/v1/indices/posts/_doc?if_version=0' -d '{"id":"cas1","title":"v1", ...}'
{"index":"posts","id":"cas1","result":"created","offset":83,"version":1}

$ curl localhost:8080/v1/indices/posts/_doc/cas1
{"index":"posts","id":"cas1","found":true,"version":2,"source":{"title":"v1", ...}}
                                        ^^^^^^^^^^^ the write said 1

$ curl -XPOST 'localhost:8080/v1/indices/posts/_doc?if_version=2' -d '{"id":"cas1","title":"v2", ...}'
{"index":"posts","id":"cas1","result":"updated","offset":86,"version":3}

$ curl localhost:8080/v1/indices/posts/_doc/cas1
{"index":"posts","id":"cas1","found":true,"version":4,"source":{"title":"v2", ...}}
```

A plain `POST _doc` **without** `if_version` is correct: it reports 1 and stores 1.

### Why

`crates/kaus-api/src/routes/write.rs`, `index_doc`. When `if_version` is set the
handler appends **two** events — a conditional `WriteOp::DocPut`, then an
unconditional `WriteOp::Index` — and the `Index` event writes the document-store
record *again*, bumping the version a second time. The handler then overwrites
the response with the version from the *first* event:

```rust
let mut ack = apply(&state, &index, WriteOp::Index { doc }).await?;
if params.if_version.is_some() {
    ack.version = version;   // the version before the Index event rewrote the record
    ack.created = created;
}
```

### Why it matters

Compare-and-set over HTTP is documented in `openapi.yaml` and is a W3 capability
target in `SPEC.md`. The normal client loop is read-modify-write:

```
GET  _doc/{id}        -> version v
POST _doc?if_version=v
```

That loop happens to work, because the `GET` reports the true version. The loop
that does **not** work is the one a client writes when it is avoiding the extra
read — feeding its own write's reported version back as the next precondition.
That gets a spurious 409 on every single call. Each CAS write also consumes two
versions, so any client reasoning about version arithmetic is wrong.

Fix in one place: make the `Index` event not rewrite the doc-store record when a
`DocPut` already wrote it, or report the version the record actually ends up at.
`verify.sh` goes green the moment either happens.

---

## Other divergences found, not failures

Worth knowing, none of them worth failing a build over:

- **`SortKey.field` does not accept `_id`.** `crates/kaus-api/openapi.yaml`
  says the sort field may be "a field name, `_score`, `_id`, or `_expr`".
  `_id` is not implemented — `kaus_core::search::SortKey`'s own doc comment
  lists only `_score` and `_expr`, and sorting on `_id` returns
  `400 schema: field "_id" is not declared`. Sorting on the declared id field
  (`{"field": "id"}`) works and is what `verify.sh` uses for its tie-break.
  Either implement `_id` or drop it from the document.
- **Starting a cursor iteration is undocumented.** A response carries a
  `cursor` only when the *request* carried one, and `"cursor": ""` is the
  opt-in that starts an iteration and asks for the first resume token. That is
  a sound design — it keeps the HMAC-signing cost off every search — but
  `openapi.yaml` describes `cursor` only as `{ type: string }`, so there is no
  way to discover it. `verify.sh` relies on it; the document should say so.
- **The 409 for a conflicting index schema uses the document message.**
  `PUT /v1/indices/posts` with a different schema answers
  `{"error":{"type":"already_exists","message":"document already exists: index posts exists with a different schema"}}`.
  The type is right; the "document already exists:" prefix is not.
- **`track_total_hits: false` does not change the response.** `total` is still
  the exact count. Harmless today, because computing it is cheap on one full
  copy, but a caller who sets it is asking for something they do not get.

---

## What is NOT covered, and why

Say this plainly rather than leaving a gap that reads like coverage.

- **Multi-replica anything.** There is no replicated mode to verify. The
  `EventSource` trait exists and only the local WAL implements it; there is no
  Kafka/Redpanda source. Nothing here tests replica convergence, failover or
  split-brain, because none of it is built.
- **`/readyz` returning 503 *during boot*.** The socket is not bound until
  recovery has finished, by design — so a client can never observe a
  half-recovered process over HTTP, and a check cannot either. What *is*
  verified is the same gate in the other direction: on graceful shutdown
  `/readyz` goes 503 while `/healthz` stays 200 and the listener is still up
  (section 21). The boot-time behaviour is covered by construction, not by test.
- **S3 / object-storage snapshots.** Snapshots go through a trait and only the
  local-filesystem backend is implemented. The restore path is verified; the
  object-storage path does not exist.
- **Authentication and authorization.** There is none. Nothing to verify.
- **Performance.** No check here asserts a latency or a throughput number. The
  SPEC's "p99 under 100 ms" is a design target, not a measurement. Benchmarks
  are a separate piece of work; treat any latency claim as unverified.
- **Concurrency and races.** Writes are serialised by the single-writer design,
  so there is nothing to race on the write path, but no check here hammers the
  server with concurrent readers and writers looking for torn reads.
- **Kubernetes, for real.** CI lints the Helm chart, renders it, and runs it
  through `kubectl apply --dry-run=client`; it checks the operator's CRD matches
  the Rust types and that the manifests build with kustomize. Nothing applies
  any of it to a live cluster, so the operator's reconcile loop is not
  exercised end to end. A `kind` job would close this.
- **The reverse direction of the OpenAPI drift check.**
  `crates/kaus-server/tests/shipped_examples.rs` asserts every path in
  `openapi.yaml` is routed. It cannot assert the opposite — axum does not expose
  its route table — so a route that exists and is undocumented goes unnoticed.
- **The dashboard's behaviour.** CI checks `dashboard/index.html` exists and
  that every local asset it references is present. It does not run it.
- **Differential parity against OpenSearch.** Scaffolded in
  `crates/kaus-parity`; not a gate here.

---

## Reading a failure

Every failing check prints the assertion, the HTTP status and the first 800
bytes of the body:

```
  FAIL  the shipped feed query still matches all 60 documents
      expr:   status == 200 and d["total"] == 60
      status: 200
      body:   {"took_ms":1,"total":1,"timed_out":false,"hits":[...
```

Work from the top down. The sections build on each other: if section 3 (bulk
load) failed, everything after it is noise. Fix the first failure and re-run.

A few failures have a specific meaning:

| Symptom | Likely cause |
|---|---|
| `kausd exited during startup` with no checks run | the port was taken, or the data dir could not be created. The script prints the last 30 log lines. |
| Section 4 totals are off by a few | the demo corpus changed. The expected counts are derived from `examples/demo-corpus.json`; CI's `repo-hygiene` job re-derives them and fails if the file drifts. |
| Section 10 token lists differ | the tokeniser changed. Check the boundaries before changing the test: splitting a Telugu word at a vowel sign is the bug, not the expectation. |
| Section 14 "paging visited every document exactly once" fails with duplicates | the sort is not a total order, or the cursor's tie-break broke. Cursors resume *by value*, so a non-total order makes "after this point" ambiguous. |
| Section 18 "recovery replayed a non-empty WAL tail" is 0 | a snapshot landed between the writes and the kill, so there was no tail. Re-run; if it persists, the snapshot cadence is wrong. |
| Section 18 "every acknowledged write survived" fails | a durability bug. This is the most serious failure in the suite. Keep `$TMPDIR/kaus-verify-failed.log`. |

---

## CI

`.github/workflows/ci.yml` runs seven jobs in parallel:

| Job | Covers |
|---|---|
| `rust` | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all` — the quality gate from `SPEC.md` |
| `verify` | builds `kausd` + `kausctl`, runs `scripts/verify.sh`, uploads the server log on failure |
| `operator` | the **separate** `operator/` workspace: fmt, clippy, build, test, plus a **CRD drift check** (`cargo run -- --emit-crd` diffed against `operator/crds/`) and `kubectl apply --dry-run` on the CRD |
| `deploy-manifests` | `helm lint`, `helm lint --strict`, `helm template` through `kubectl apply --dry-run=client` — both with defaults and with every optional object enabled — plus `kubectl kustomize` on the operator manifests and a shape check on its examples |
| `docker` | builds both images (`.` and `operator/`) with buildx layer caching, then runs `scripts/verify-docker.sh` against the image it just built |
| `repo-hygiene` | every `scripts/*.sh` parses and is executable, shellcheck, `examples/*.json` parses *and matches what `verify.sh` asserts* (60 documents, 6 languages, no undeclared fields), `openapi.yaml` parses and still declares the paths that matter, and the dashboard's assets resolve — tolerating `dashboard/` not being there |
| `advisories` | `cargo deny check` (advisories, bans, licences, sources) on **both** workspaces |

Caching is `Swatinem/rust-cache@v2` with a separate key per workspace, and
buildx GHA cache for the images. All action versions are pinned to a major tag.

### cargo-deny

`deny.toml` at the repository root covers both workspaces.

```bash
cargo install cargo-deny --locked
cargo deny check
cargo deny --manifest-path operator/Cargo.toml check
```

Two decisions in it are worth knowing about:

- **`RUSTSEC-2025-0141` (bincode unmaintained) is ignored, with an expiry of
  2027-06-30.** bincode 1.3.3 is finished rather than abandoned — its authors
  say so, and there is no fixed version to move to. It encodes the counter and
  document stores on disk, where the input is always a file this process wrote.
  The right moment to pick a successor is the next on-disk format change.
- **`wildcards` is `warn`, not `deny`.** Every crate here depends on its
  siblings through `[workspace.dependencies] kaus-x = { path = ... }`, which is
  a `*` requirement. `allow-wildcard-paths` is meant to exempt exactly that, but
  cargo-deny only applies it to crates marked `publish = false`, and these are
  not. Setting `publish = false` on the workspace package metadata would let
  this become `deny`, which is where it belongs — a wildcard on a *crates.io*
  dependency is a real problem.
