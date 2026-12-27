# Wagon — engine specification (v0.1)

Wagon is a search engine for the case where **the whole dataset fits on one machine**.
That lets it drop sharding, shard routing and cluster consensus, and spend the
complexity budget on in-place counter updates and expression-based ranking instead.

## Non-negotiables

1. **`wagon-core` is the contract.** Every crate depends on it. Do not change it without
   an ADR in `docs/adr/`. Do not duplicate its types locally.
2. **No dynamic mapping.** Schemas are declared. A field whose type depends on whichever
   document arrived first is an operational hazard.
3. **Counters never cause a reindex.** A like, view or share mutates a column in place.
   This is the engine's reason to exist; any design that reindexes on a counter bump is wrong.
4. **One writer per index.** Writes are events in an ordered log applied by a single
   writer, so no code path needs retry-on-conflict.
5. **Nothing proprietary.** This repository carries no identifiers, configuration,
   mappings or business logic from any private system. Requirements were generalised
   before they reached this file.

## Capability targets

| ID | Workload | Must support |
|----|----------|--------------|
| W1 | Ranked feeds with hot counters | In-place counter updates; expression ranking over fast fields + counters + params; collapse with inner hits; p99 under 100ms on the request path |
| W2 | Multilingual search and autocomplete | search-as-you-type (every token matches, last is a prefix); fuzzy with length-tiered edit distance (0 under 5 chars, 1 under 10, 2 at or above); phrase; case-insensitive prefix/regexp/infix wildcard; correct UAX #29 tokenisation for Indic scripts |
| W3 | Key-value document store | get/mget, upsert, create-if-absent, compare-and-set on a version, read-your-writes |
| W4 | Search plus aggregations | terms, range, cardinality (exact), value_count, stats, filter |
| W5 | Append-only events | append and term lookup |

## Architecture

Three stores per index, one process:

- **Tantivy index** — text, filters, columnar fast fields. Upsert is `delete_term(id)` +
  `add_document`. Readers see writes after a commit (default every 1000ms), swapped in
  atomically via `arc-swap`.
- **Counter store** (`wagon-counters`) — `id → {name → number | set}`, mutated in place,
  read during scoring. Must be cheap enough to call once per candidate document.
- **Doc store** (`wagon-docstore`) — versioned records served from a map, so reads are
  immediately consistent without touching the index.

Writes land in an ordered log: a local WAL (standalone mode) or Kafka/Redpanda
(replicated mode). Every replica replays the same log independently and holds a full
copy. Snapshots write all three stores plus log offsets together to object storage;
a booting replica restores the snapshot and replays from the saved offset.

## Expression language (`wagon-expr`)

Replaces per-engine scripting. Source compiles once into a closure tree, evaluated per
document against `wagon_core::store::EvalContext`.

Required surface:

- Literals: numbers, strings, booleans, `null`, array literals.
- Operators: `+ - * / %`, `== != < <= > >=`, `&& || !`, ternary `cond ? a : b`.
- **Null semantics are explicit and documented.** `null == null` is **true**.
  Any arithmetic involving null yields null; null in a boolean context is false.
  Ordered comparison with null yields false. These are migration-critical: write
  them down in the crate docs and test them.
- Functions: `min max abs exp ln log10 sqrt pow floor ceil round`,
  `size(x) contains(arr, v) sum(arr) any(arr, v) coalesce(a, b, ...)`,
  `now()` (epoch ms, fixed per request).
- Rank features: `saturation(x, pivot)` = `x/(x+pivot)`; `log_feature(x, scaling)` =
  `ln(scaling + x)`; `sigmoid(x, pivot, exp)` = `x^exp/(x^exp + pivot^exp)`;
  `linear(x)` = `x`.
- Accessors: `field("name")`, `counter("name")`, `param("name")`, `score()`.
  Bare identifiers resolve as `field` then `counter` then `param`.
- Typecheck at compile time where possible; return `WagonError::Expr` with a useful
  message otherwise. Never panic on user input.

## HTTP API (`wagon-api`)

```
GET    /v1                            name, Wagon version, API generation
PUT    /v1/indices/{index}            create index from a schema
GET    /v1/indices/{index}            schema and stats
DELETE /v1/indices/{index}
POST   /v1/indices/{index}/_doc       index a document
POST   /v1/indices/{index}/_update    field-level update, optional upsert
POST   /v1/indices/{index}/_counters  in-place counter ops
GET    /v1/indices/{index}/_counters/{id}  read a document's counters
DELETE /v1/indices/{index}/_doc/{id}
POST   /v1/indices/{index}/_bulk      newline-delimited operations
POST   /v1/indices/{index}/_search    SearchRequest -> SearchResponse
POST   /v1/indices/{index}/_count
POST   /v1/indices/{index}/_analyze   inspect the analyzer pipeline
POST   /v1/indices/{index}/_explain   why a document scored what it did
GET    /v1/indices/{index}/_doc/{id}  doc store read
POST   /v1/indices/{index}/_mget
PUT    /v1/q/{name}                   register a named query template
GET    /v1/q/{name}?p=...             run it with parameters
GET    /v1/_logging                  the log filter in force
PUT    /v1/_logging                  change it without a restart
GET    /v1/_cluster/role             whether this node accepts writes
PUT    /v1/_cluster/role             promote or demote it without a restart
GET    /healthz  /readyz  /metrics
```

Errors return `{"error": {"type": "...", "message": "..."}}` with the status from
`WagonError::status_code()`. The types are distinct where the remedies differ:
`doc_not_found` and `query_not_found` are both 404, but the first means an id
that is wrong or a write that has not landed and the second means a template
nobody registered, and a client cannot act on the difference if the server
reports both the same way.

`GET /v1` is unauthenticated, like the probes: a client reads it to work out
what it is talking to, and that has to be answerable before it knows how to
authenticate. `GET /` also answers, in the Elasticsearch shape, where
`version.number` is the API generation Wagon implements and not Wagon's own
version.

## Quality gate

`cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all`

Every crate ships unit tests. Expression and update functions get property tests
(`proptest`) covering missing fields, empty arrays and null comparison.

## Known, deliberate divergence from Elasticsearch-family engines

BM25 IDF is computed **globally** over one full copy, not per shard. Scores will differ
from a sharded engine. Any caller that tiers results by *absolute* score rather than
rank will behave differently after migrating. Say so in the README.
