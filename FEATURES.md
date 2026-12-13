# Kaus features

Everything Kaus v0.1 actually does, with the caveats that would otherwise surprise
you, and a closing section listing what is **not** implemented.

Every claim here was checked against the code, and each one names the file you can
check it against. Where the code and a doc disagreed, the code won.

Companion documents: [the README](README.md#is-kaus-for-you) for how this stacks up against
other engines, [docs/faq.md](docs/faq.md) for the short answers,
[SPEC.md](SPEC.md) for the intended behaviour and
[docs/deployment.md](docs/deployment.md) for running it.

**Read [Not implemented](#not-implemented) before you evaluate anything else.**

---

## Table of contents

- [Text search](#text-search)
- [Structured queries](#structured-queries)
- [Ranking and expressions](#ranking-and-expressions)
- [Grouping and collapse](#grouping-and-collapse)
- [Aggregations](#aggregations)
- [Documents and the key-value store](#documents-and-the-key-value-store)
- [Durability and recovery](#durability-and-recovery)
- [Operations and deployment](#operations-and-deployment)
- [API surface](#api-surface)
- [Not implemented](#not-implemented)

---

## Text search

The query AST lives in `crates/kaus-core/src/query.rs`; compilation to Tantivy
queries is `crates/kaus-query/src/compile.rs` and `crates/kaus-query/src/text.rs`.

| Query | What it does |
|---|---|
| `match` | Analyses the text with **the field's own analyzer**, then combines the tokens. `operator` is `"or"` (default) or `"and"`. |
| `multi_match` | The same analysis per field, with per-field boosts. With `tie_breaker` the fields compete through a dis-max; without it the per-field scores add. |
| `phrase` | Tokens in order, with `slop`. |
| `phrase_prefix` | Every token must match in order; the last matches as a prefix. The search-as-you-type shape. |
| `prefix`, `wildcard`, `regexp` | Pattern queries, each with a `case_insensitive` flag. |
| `fuzzy` | Levenshtein, with length-tiered edit distance. |

### Analysis

`crates/kaus-analysis/` ships six analyzers, and only those six
(`BUILTIN_ANALYZERS` in `crates/kaus-analysis/src/registry.rs`):

| Name | Chain | Used for |
|---|---|---|
| `standard` | UAX #29 words + lowercase | `text` fields by default |
| `keyword` | the whole value, one term | `keyword` fields |
| `keyword_lower` | the whole value, lowercased | `keyword` with `lowercase: true` |
| `prefix` | words + lowercase + edge n-grams (1–20 chars) | the `._prefix` subfield |
| `shingle_2` / `shingle_3` | words + lowercase + 2- or 3-grams | the `._2gram` / `._3gram` subfields |

**Indic tokenisation is the guarantee this crate exists for.**
`UnicodeWordTokenizer` (`crates/kaus-analysis/src/tokenizer.rs`) implements UAX #29
word segmentation, so vowel signs and viramas stay inside their word instead of
splitting it. A tokeniser that splits on "non-alphanumeric" characters builds a
valid index and returns wrong results for every Indic script without reporting an
error; the crate carries tests in Telugu, Tamil, Kannada, Malayalam and Hindi that
fail if anyone changes this.

Caveats:

- **There is no stemming, no stop-word removal, no synonym expansion and no ASCII
  folding.** The analyzer chains above are the complete set.
- **Custom analyzers cannot be defined over HTTP.** `AnalyzerRegistry::register`
  exists (`crates/kaus-analysis/src/registry.rs`) but no API route reaches it; a
  schema can only *name* a built-in. Naming an unregistered analyzer is an error at
  query time, not at index creation, because schema validation only checks that the
  name is non-empty (`crates/kaus-schema/src/validate.rs:186`).
- Replacing a registered analyzer does **not** re-analyse anything already indexed.
  The code logs a warning; treat it as a reindex.

### Fuzzy

`Fuzziness::Auto { low: 5, high: 10 }` is the default: 0 edits below 5 characters,
1 below 10, 2 at or above (`crates/kaus-core/src/query.rs`). Length is counted in
**characters, not bytes**, so Indic scripts tier the same way Latin ones do. An
explicit `Fuzziness::Exact(n)` is capped at 2, which is Tantivy's automaton limit.

**The `fuzzy` query does not analyse its input.** `compile_fuzzy`
(`crates/kaus-query/src/compile.rs`) builds `Term::from_field_text(field, value)`
from the raw string. On a `text` field indexed with `standard` — which lowercases —
a query for `"Anitta"` is looked up as the literal term `Anitta` and matches
nothing, while `"anitta"` matches. The `match` query *does* analyse, and applies
fuzziness per resulting token, so `{"type":"match", "fuzziness":...}` is usually
what you want. There is a second trap in the same place: because the tier is
computed from the term length, a 4-character typo gets 0 edits and finds nothing —
`fuzziness_tiers_by_term_length` in `crates/kaus-query/src/tests.rs` pins exactly that.

### Search-as-you-type

A field declared `"search_as_you_type": true` gets three derived subfields:
`._2gram`, `._3gram` and `._prefix`. `phrase_prefix` routes to them by how many
*complete* tokens the query has (`sayt_phrase_prefix` in
`crates/kaus-query/src/text.rs`):

| Complete tokens | Field used |
|---|---|
| 0 | none — the single token is the prefix |
| 1 | the root field |
| 2 | `._2gram`, one shingle |
| ≥ 3 | `._3gram`, every consecutive triple, all required |

Caveats:

- **A shingle analyzer emits nothing when a value has fewer tokens than the shingle
  size** (`crates/kaus-analysis/src/filters.rs:277`). A two-word title has no
  3-grams at all. The routing table above is therefore a correctness requirement,
  not an optimisation — querying `._3gram` with two tokens would match nothing.
- Unigrams are not emitted into shingle fields; the root field holds those.
- The `._prefix` subfield holds edge n-grams only up to
  `PREFIX_MAX_GRAM` = 20 characters. A longer final token falls back to a prefix
  regex against the root field.
- The final token's adjacency to the complete part is **not** enforced — a
  half-typed word has no shingle to sit in. This matches how other engines behave.
- A field on which you want `phrase_prefix` without the subfields must be indexed
  with `positions: true`; Tantivy's native `PhrasePrefixQuery` is used there.
- `search_as_you_type: true` requires `positions: true` and `indexed: true`
  (schema rule 8, `crates/kaus-schema/src/validate.rs`).

### Pattern queries

- Patterns are length-capped at 1024 bytes before they reach the automaton compiler
  (`MAX_PATTERN_LEN`, `crates/kaus-query/src/patterns.rs`), and Tantivy rejects a
  pattern whose DFA would exceed its size budget. A hostile pattern is an error,
  not a hang. There is a test asserting that nested-repetition patterns like
  `((a*)*)*b` resolve in under ten seconds (`pattern_queries_*` in
  `crates/kaus-query/src/tests.rs`).
- `wildcard` patterns are regex-escaped except for `*` and `?`.
- `case_insensitive: true` on a **keyword** field needs the folded subfield, so the
  field must be declared `"lowercase": true`. Without it you get a 400 that says
  so, not a silently case-sensitive match. On a `text` field the analyzer already
  folds, so the main field is used.
- Only `text` and `keyword` fields accept pattern or fuzzy queries; a numeric field
  is a clean error.

---

## Structured queries

| Query | Notes |
|---|---|
| `match_all`, `match_none` | — |
| `term` | Exact value. **Not analysed** — on a text field it looks up the literal you gave, which is usually not what the analyzer produced. Use `match`. |
| `terms` | Any of the values. **An empty list matches nothing**, not everything. Lists longer than `TERMS_BITMAP_THRESHOLD` become a constant-score bitmap membership test (`crates/kaus-query/src/terms_bitmap.rs`); shorter ones are a scoring disjunction. |
| `range` | `gte` / `gt` / `lte` / `lt`. Setting both of a pair, or neither bound, is a 400. |
| `exists` | — |
| `bool` | `must`, `should`, `filter`, `must_not`, `minimum_should_match`. |
| `const_score`, `boost` | Wrap a query. |

Caveats:

- **Keyword ranges compare lexicographically**, byte by byte over the UTF-8 of the
  term — not numerically and not by collation. `{"gte": "9"}` excludes `"10"`, and
  `"Z"` sorts before `"a"`. Declare the field numeric if you need numeric order.
  (`compile_range`, `crates/kaus-query/src/compile.rs`.)
- **Indexed date terms are truncated to whole seconds.** Tantivy's
  `DATE_TIME_PRECISION_INDEXED` governs the inverted index whatever the field asks
  for. A range bound is floored to the start of its second, so `{"lt": 1500}`
  behaves as `{"lt": 1000}`. Sub-second date *ranges* are not expressible.
  Meanwhile `kaus-index` keeps the **fast field at milliseconds**, so an expression
  reading `field("created_at")` sees the full millisecond value. The two are
  deliberately different granularities and the mismatch catches people out.
- **An integer offered to a keyword field matches the keyword `"123"`.** The
  coercion is deliberate and symmetric: the indexing side applies the same rule
  (`crates/kaus-query/src/coerce.rs`).
- **`filter` clauses score exactly zero**, by construction — they are wrapped in a
  `ConstScoreQuery` with boost 0.0. `must` clauses score normally. Prefer `filter`
  for pure filtering.
- `minimum_should_match`: a positive number is a count, a negative one is "all but
  N", and both are clamped into `0..=should_count`. `-5` with three `should`
  clauses requires none; `9` with three requires all three.
- A `bool` with only `must_not` clauses gets an implicit `AllQuery` to subtract
  from. A `bool` with no clauses at all is `match_all`.
- **`exists` needs a fast field for numerics.** With `fast: true` it reads the
  columnar store, which is exact and cheap. A `text` or `keyword` field that is
  indexed but not fast falls back to streaming the term dictionary — correct, but
  it costs a dictionary scan. A non-fast numeric field cannot answer at all and
  returns an error telling you to declare it `fast`.

---

## Ranking and expressions

### BM25

The default. **IDF is computed globally over one full copy, not per shard**, so
absolute scores differ from any sharded engine. See
[Migrating from OpenSearch](docs/opensearch.md#migrating-an-index) and
`docs/adr/0001-single-machine-full-copy.md`.

### `script_score` and `script_filter`

`script_score` wraps an inner query and runs a compiled expression over every
document the inner query produces. `mode` combines the expression's result with
the inner BM25 score: `replace` (the default), `multiply`, `sum`, `min`, `max`.
`min_score` drops documents below a threshold.

`script_filter` keeps documents for which the expression is truthy. **Matching
documents score 0** — a `script_filter` contributes nothing to ranking.

What an expression can see (`EvalContext`, `crates/kaus-core/src/store.rs`):

- `field("name")` — a **fast field** on the current document. A field that is not
  declared `fast` reads as `Value::Null`, silently; it is not an error
  (`crates/kaus-query/src/script.rs`, `SegmentEval::field_value`).
- `counter("name")` — a counter on the current document, from a per-request
  point-in-time snapshot.
- `param("name")` — a request parameter.
- `score()` — the inner query's BM25 score. On a non-scoring path (`_count`) this
  is 0, so `score()` is only meaningful on the scoring path.
- `now()` — epoch milliseconds, **fixed for the whole request**, so every document
  in one response is scored against the same instant.

A bare identifier resolves field → counter → param. When the index schema is known
(it always is, for a query) the resolution happens at compile time, so the hot path
does one lookup. Schema validation refuses a counter whose name collides with a
field name, precisely because that order would silently shadow one of them.

### The expression language

`crates/kaus-expr/`. Compiled once per query into an AST walked by an evaluator;
`Expr` is `Send + Sync` and shared across scoring threads.

- **Literals:** numbers, strings, booleans, `null`, array literals.
- **Operators:** `+ - * / %`, `== != < <= > >=`, `&& || !`, ternary `? :`.
- **Functions** (the complete list, from `Func::from_name` in
  `crates/kaus-expr/src/funcs.rs`): `min`, `max`, `abs`, `exp`, `ln`, `log10`,
  `sqrt`, `pow`, `floor`, `ceil`, `round`, `size`, `contains`, `sum`, `any`,
  `coalesce`, `now`, `saturation`, `log_feature`, `sigmoid`, `linear`.
- **Rank features:** `saturation(x, pivot)` = `x/(x+pivot)`;
  `log_feature(x, scaling)` = `ln(scaling + x)`;
  `sigmoid(x, pivot, exp)` = `x^exp/(x^exp + pivot^exp)`; `linear(x)` = `x`.

Null semantics are fixed, documented and individually tested
(`crates/kaus-expr/tests/null_semantics.rs`). The ones that catch people:

| Form | Result |
|---|---|
| `null == null` | **`true`** |
| `null == 0`, `null == ""`, `null == false` | `false` |
| any arithmetic touching null | `null` |
| any **ordered** comparison with null (`null < 1`, `1 <= null`) | **`false`** |
| null in a boolean or ternary condition | false |
| `!null` | `true` |
| `size(null)` | `0` |
| `contains(null, x)`, `any(null, x)` | `false` |
| `min(1, null)`, `max(null, 2)`, `saturation(null, 2)` | `null` |
| `sum([1, null, 2])` | `3` — nulls contribute nothing |
| division or `%` by zero | `null`, never a panic and never infinity |
| any non-finite arithmetic result | `null`; the four rank features instead yield `0.0` |

Two more:

- `contains` is strict `Value` equality, so `contains([1], 1.0)` is **false**
  (`I64(1) != F64(1.0)`). `any` uses the language's `==`, which compares across
  numeric widths. They are not interchangeable.
- Arithmetic on a value that is neither numeric nor null — a string, an array, a
  bool — is an **error**, not a silent coercion. Between two literals it is caught
  at compile time.

A scoring expression that errors yields a score of 0.0 (`Expr::eval_score`); a
filter expression that errors yields `false` (`Expr::eval_bool`). Nothing panics on
user input; parser recursion is capped by `MAX_DEPTH`.

### Sorting

`sort` is a list of keys compared in turn, and `kaus-collect` appends one more the
request cannot express: **document id ascending**. Without it, two documents with
equal sort values would be ordered by whichever segment was visited first, pages
would shuffle under a stable corpus, and cursors could skip or repeat.

| Key | Meaning |
|---|---|
| `_score` | relevance |
| `_expr` + `expr` | an expression, compiled per request |
| any other name | a **declared `fast` field** |

Caveats:

- **An empty `sort` means `_score` descending.** An **explicit** key is honoured
  literally, because `SortKey::desc` has no third state to read as "unset" — so
  relevance order written out in full is `{"field": "_score", "desc": true}`, and
  `{"field": "_score"}` on its own sorts *ascending*
  (`crates/kaus-collect/src/sort.rs:12`).
- **You cannot sort directly on a counter name.** `validate_sort_key`
  (`crates/kaus-schema/src/validate.rs:355`) accepts `_score`, `_expr`, or a
  declared fast *field*; counters are not fields, so a counter name is a 400. Sort
  on `{"field": "_expr", "expr": "counter(\"likes\")", "desc": true}` instead.
- Sorting on an analysed `text` field is refused by schema validation: `text` and
  `json` fields cannot be `fast`, because sorting by an arbitrary token is the
  classic silent-wrong-answer bug. Declare a `keyword` sibling.
- Missing values sort smallest by default — first ascending, last descending.
  `missing_last: true` puts them at the end in either direction.
- A NaN from an expression is folded into "missing" rather than dropped wherever
  the comparator happens to land it.

---

## Grouping and collapse

`collapse: {"field": ..., "inner_hits": n}` returns the best document per group,
plus the next `n` within each group. `crates/kaus-collect/src/collapse.rs`.

The implementation is deliberately not the cheap one, and the module documents
why. Keeping only each segment's own best per group and merging is wrong in two
ways once a group spans segments: a group's best document can live in any segment,
and a group cannot be pruned per segment, because a segment holding only weak
documents of group G may hold them all while another holds G's best. So the
collector keeps **every** group it saw per segment, each with a bounded buffer of
`1 + inner_hits` documents, and does all ranking between groups at merge time.

Caveats:

- **Memory is proportional to the number of distinct groups in the matching set**,
  not to the number of matching documents. That is the stated price of a correct
  answer. Collapsing on a near-unique field over a large match set is expensive.
- Documents with **no value** for the collapse field are collapsed into one `null`
  group rather than dropped, so a sparse field never silently loses documents.
- Grouping is done on the fast field's term ordinal for speed, and ordinals are
  **per segment** — they are resolved back to values in `harvest`, before any
  cross-segment merging. The multi-segment test fails loudly if that is skipped.
- **`total` in a collapsed response counts matching documents, not groups**, and the
  group count is not returned at all. The collector computes `total_groups`
  (`crates/kaus-collect/src/collapse.rs:75`) but `SearchResponse` has no field for
  it, so it never reaches a client. If you need "how many authors matched", run a
  `cardinality` aggregation on the collapse field.
- The collapse field must be declared `fast`.

---

## Aggregations

`crates/kaus-collect/src/aggs.rs`. Computed directly over columnar fast fields;
Tantivy's own aggregation engine is deliberately not used.

| Aggregation | Output |
|---|---|
| `terms` | `{"buckets": [{"key": k, "doc_count": n}, ...]}` |
| `range` | `{"buckets": [{"key": s, "from": f, "to": t, "doc_count": n}, ...]}` |
| `cardinality` | `{"value": n}` |
| `value_count` | `{"value": n}` |
| `stats` | `{"count", "min", "max", "sum", "avg"}` |
| `filter` | `{"doc_count": n, "<sub-agg>": {...}}` — the only one that nests |

Caveats:

- **`cardinality` is exact, not approximate.** It is a real distinct count backed
  by a hash set, not HyperLogLog. Kaus holds the whole dataset locally, so an
  approximation would be a worse answer bought with nothing. The cost is memory
  proportional to the number of distinct values seen — on a high-cardinality field
  over a large match set, that is real memory.
- **Every aggregated field must be declared `fast`.** You get a 400 naming the
  field, not an empty result.
- **Multi-valued fields count every value.** A document with `tags: ["a","b"]` adds
  one to each bucket, counts as **two** in `value_count`, and contributes both
  values to `stats` and `cardinality`. Its `doc_count` inside a `filter`
  aggregation is still one — that counts documents.
- `stats` over no values returns `{"count": 0, "min": null, "max": null,
  "sum": 0.0, "avg": null}`, matching what the engines people migrate from return.
- Only `filter` nests. There are no sub-aggregations under `terms` or `range`, no
  date histogram, no percentiles, no nested/reverse-nested, no pipeline
  aggregations.
- Aggregations honour the request deadline; a search cut short returns partial
  aggregation results alongside `timed_out: true`.

---

## Documents and the key-value store

### Three stores per index

| Store | Crate | Holds | Visibility |
|---|---|---|---|
| Tantivy index | `kaus-index` | text, filters, columnar fast fields | after the next commit (default 1000 ms) |
| Counter store | `kaus-counters` | numbers and small int sets, mutated **in place** | immediate |
| Doc store | `kaus-docstore` | versioned records | immediate |

### Document writes

- `POST /_doc` — index a document, replacing any with the same id. Upsert is
  `delete_term(id)` + `add_document` underneath, so it is always an upsert.
- `POST /_update` — field-level ops: `set`, `set_if_absent`, `unset`, `incr`,
  `append_unique`, `remove_values`, `trim` (keep at most `max`, dropping oldest
  first). With `upsert`, a missing document is created; without it, a 404.
- `DELETE /_doc/{id}` — drops the document **and its counters**, so a reused id
  does not inherit the previous document's counts.
- `?if_version=` on `POST /_doc` gives compare-and-set: `0` requires the document
  be absent, any other value requires the current version to match.

Caveats:

- **There is no partial write into the inverted index.** `_update` reads the
  current document, applies the ops and reindexes the whole thing
  (`crates/kaus-index/src/update.rs`). Only *counters* avoid a reindex.
- **The id field cannot be updated**, and an unknown field name in an update op is
  a 400 — Kaus has no dynamic mapping.
- **Nested arrays are rejected** at conversion time
  (`crates/kaus-index/src/convert.rs:74`). There are no nested documents and no
  parent/child.
- **Documents are stored twice.** Fields declared `stored: true` (the default) are
  written to Tantivy's stored fields *and* the whole document is written to the
  doc store (`crates/kaus-api/src/tantivy_engine/sink.rs`). `_source` on a hit is
  served from the doc store, because that store is immediately consistent and the
  index is not. The Tantivy copy is used for merging updates and for resolving ids
  in `delete_by_query`. Budget disk and memory for both.
- The doc store (`MemDocStore`) and counter store (`MemCounterStore`) are
  **in-memory**, persisted to a file on snapshot. Their whole contents live in RAM.

### Counters

`POST /_counters` with ops `set`, `incr`, `add_to_set`, `remove_from_set`,
`trim_set`. Types are `i64`, `f64` and `i64_set`.

- **A counter write never touches the index** and never marks it dirty, so a burst
  of likes cannot provoke a commit, let alone a reindex
  (`crates/kaus-ingest/src/writer.rs`, routing table).
- Counter writes are **visible to scoring immediately**; they never need a refresh.
- `i64_set` is for **small, bounded** sets (viewer ids, recent timestamps). It is
  not a growth structure; use `trim_set` to bound it.
- Read semantics (`crates/kaus-counters/src/lib.rs:80`): an undeclared counter or a
  document with no row reads `Value::Null`; a declared-but-never-written slot reads
  the `CounterDef` default, or null if there is none; an empty `i64_set` reads as an
  empty array, never null.
- Each query takes one point-in-time counter snapshot and shares it across all
  collectors and scorers, so one response can never be assembled from two views.
  The snapshot is copy-on-write and cached, but **under a continuous write stream
  every query pays an O(documents with counters) shallow copy** — roughly 16 bytes
  and two atomic increments per document, plus 64 transient hash tables. The crate
  states this plainly: a query-per-write workload would hurt.

### Document-store reads

`GET /_doc/{id}` and `POST /_mget` are served from the doc store under a shard read
lock, so a `put` that has returned is visible to the next `get` with no commit in
between — read-your-writes without touching the index. Versions start at 1; version
0 means absent, which is what makes `if_version: 0` read as "create only". A CAS
against a missing document is reported as `VersionConflict { expected: v, actual: 0 }`
rather than a separate not-found, so a retry loop has one case to handle.

### Refresh

Writes accept `?refresh=true` (commit before responding), `?refresh=wait_for` (wait
for the next scheduled commit, 504 after `wait_for_timeout_ms`), or nothing.
`POST /_refresh` commits an index on demand. The background committer runs every
`commit_interval_ms` **only when something is pending** (`spawn_committer`,
`crates/kaus-index/src/lib.rs`).

### Cursors

`cursor: ""` opens a deep iteration, `cursor: "<token>"` continues one. A cursor is
an opaque HMAC-SHA256-signed token carrying the last hit's sort values, its id, the
reader generation and an expiry — client state, not server state, so there is no
scroll context to keep alive. A cursor comes back for as long as the page is full;
an empty page ends the iteration and returns none.

Caveats:

- **A commit invalidates every outstanding cursor.** The reader generation is baked
  into the token and `Inner::commit` increments it
  (`crates/kaus-index/src/lib.rs:353`), so a cursor issued before the commit is
  rejected with a 400 saying "the index has committed since, so resuming could skip
  or repeat documents". On an index taking writes with the default 1000 ms commit
  interval, a cursor's useful life is **about one second**. Cursors are for
  iterating a quiet index, not for paging a live feed.
- The default TTL is 5 minutes (`DEFAULT_TTL_MS`), but the generation check
  normally bites long before it.
- A cursor round-trips through JSON, so an integer sort value above 2^53 comes back
  rounded. Timestamps in milliseconds, counters and scores are well inside that.
- Cursors are signed with a per-process key unless `--cursor-secret` is set. A
  process restart therefore invalidates them.
- `from`/`size` paging is still available and simpler for shallow pages, but it
  collects `from + size` **per segment**; past a few pages, use a cursor, which
  collects only `size`.

### Totals and timeouts

- **`total` is always exact** unless a deadline cut the search short. Sorted
  collection visits every matching document, so there is nothing to save by not
  counting. **`track_total_hits` therefore changes nothing** — it is accepted and
  ignored (`crates/kaus-collect/src/lib.rs`, "Totals").
- A search past `timeout_ms` stops where it is and returns **200 with
  `timed_out: true`** and partial results — it does not error. The deadline clock
  is read once every 1024 documents, so it is approximate at that granularity.
  `timeout_ms: 0` is a deadline that has already passed.

---

## Durability and recovery

### The write path

Every mutation becomes a `WriteEvent` on an ordered log and is applied by **one
writer per index**, so no code path in the engine needs retry-on-conflict. In v0.1
the log is a local write-ahead log (`crates/kaus-ingest/src/wal.rs`).

The WAL is a directory of segment files, each a 16-byte header followed by
CRC32-checked records whose payload is the JSON encoding of the event. JSON rather
than a compact binary format, because `WriteOp` is an internally-tagged enum,
`DocPut` carries an arbitrary JSON value, and being able to `grep` the log during
an incident is worth the bytes.

**Torn tails are handled.** `Wal::open` scans forward, stops at the first record
with a short header, an over-running length or a bad checksum, truncates to the end
of the last good record and deletes later segments. A partial write is discarded,
not handed to the writer as a corrupt event.

`--wal-sync` picks the durability window:

| Policy | A process crash | A power cut |
|---|---|---|
| `always` | loses nothing | loses nothing (assuming the drive does not lie) |
| `interval` (default, 200 ms) | loses nothing | loses up to one interval of acknowledged writes |
| `never` | loses nothing | loses whatever the kernel has not written back — up to ~30 s on Linux |

In every policy the record reaches the OS before `append` returns, so only a
machine-level failure loses data.

### Replay idempotence

Three operations are **not** idempotent: `CounterOp::Incr`, `UpdateOp::Incr` and
`DocPut` with `if_version`. The engine does not pretend replay is harmless; it
guarantees an applied event is never applied twice, with two rules
(`crates/kaus-ingest/src/writer.rs`):

1. **The offset fence.** The writer holds `next_offset`. An event below it is
   dropped untouched; an event *above* it is a gap and is **refused**, because
   silently skipping a lost event corrupts state as badly as applying one twice.
2. **The fence and the store state are durable together, or not at all.** The only
   durable state is a snapshot. On boot the three live store directories are
   replaced wholesale from the newest snapshot, so all three go back to one instant
   together; the snapshot carries the checkpoint recorded under the apply gate, so
   its offset is exactly the fence matching those files.

A consequence worth knowing: because replay always starts from a state the events
were originally applied to, `DocPut` CAS checks see the same versions they saw the
first time, so document versions are **reproducible**, not merely monotonic.

**A failed event still advances the fence.** A version conflict or a malformed
document is counted in `WriterStats::failed` and returned to the caller, and the
writer moves on — parking the fence on a poison event would wedge the index, and
retrying it would fail forever. The failure is deterministic, so a replay reaches
the same verdict.

### Snapshots

`POST /v1/_snapshot` takes one on demand; a scheduler takes one every
`--snapshot-interval-s` (default 300, `0` disables it), and one is taken on clean
shutdown. A snapshot freezes all three stores plus the log offsets together.

Publishing is atomic: the staging directory is fsynced and then renamed, and a
directory without `CHECKPOINT.json` is ignored by `list`, so a crash mid-snapshot
leaves either a complete snapshot or none
(`crates/kaus-snapshot/src/store.rs`).

Caveats:

- **Snapshots go to the local data directory only.** There is no object-storage
  backend — see [Not implemented](#not-implemented).
- `--snapshot-retain` (default 3) bounds how many are kept **by kausd**. The
  Kubernetes operator's `spec.snapshot.retain` is a different thing and is not
  enforced at all.
- Disabling periodic snapshots also means **the WAL is never released**, because
  log is retired at the last published snapshot's offset, never at the last commit.
  An index commit makes writes visible but not recoverable.

### Boot

Per index, in order: restore the newest snapshot over the live store directories
(before any store object exists, because restore replaces files), construct the
three stores from those files, open the WAL, build the writer at the snapshot's
offset, replay the log tail. Only when every index has been through that does
`/readyz` turn true. Restore-and-replay can take minutes, which is why the
Kubernetes probes are wired the way they are.

---

## Operations and deployment

### kausd

One binary, configured by flags that each have a matching `KAUS_*` environment
variable (the flag wins). The full list is in `crates/kaus-server/src/config.rs`.
`docs/deployment.md` has a table of the ten you will normally set; five more exist
and are worth knowing about:

| Flag | Env | Default | What it is |
|---|---|---|---|
| `--engine` | `KAUS_ENGINE` | `tantivy` | `mem` selects the in-memory reference engine. It exists so the HTTP contract can be tested against two implementations; it is not a deployment option. |
| `--snapshot-retain` | `KAUS_SNAPSHOT_RETAIN` | `3` | snapshots kept per index |
| `--search-threads` | `KAUS_SEARCH_THREADS` | `1` | threads one search may spread its segments across. `1` gives each query one core and lets throughput come from answering many at once; a higher number cuts one query's latency at the cost of cores other queries would have used, and `0` means one per available core. Left at `1` by default, and by the benchmarks, because the engines Kaus is measured against answer one shard on one thread. |
| `--cursor-secret` | `KAUS_CURSOR_SECRET` | unset | key cursors are signed with. Unset means a process-local key, so a restart invalidates outstanding cursors. |
| `--seed-index` | `KAUS_SEED_INDEX` | unset | which index a bare-array seed file loads into |

| Endpoint | Means |
|---|---|
| `/healthz` | the process is up — liveness probe, container `HEALTHCHECK` |
| `/readyz` | snapshot restored, log replayed, serving — readiness and startup probes |
| `/metrics` | Prometheus text format |
| `/openapi.yaml` | the hand-authored spec, served by the binary |

**Never put a liveness probe on `/readyz`.** A replica still replaying is alive and
deliberately not ready; restarting it restarts the replay, which fails the probe
again. That is a crash loop you built yourself.

Metrics (`crates/kaus-api/src/obs.rs`): `kaus_http_requests_total`,
`kaus_http_request_duration_seconds` (labelled by matched route, so cardinality
stays bounded), `kaus_writes_total`, `kaus_searches_total`,
`kaus_search_duration_seconds`, `kaus_search_timeouts_total`.

### kausctl

A CLI over the same API: index lifecycle, document operations, bulk apply, search,
count, analyze, named-query management, health and snapshot
(`crates/kaus-cli/src/main.rs`). Schemas and search bodies are checked locally
before the round trip.

### Docker

Two-stage build on a pinned `rust:1.100-bookworm` builder and a
`debian:bookworm-slim` runtime carrying `kausd`, `kausctl`, `ca-certificates` and
`curl`. Runs as uid/gid 65532, `VOLUME /var/lib/kaus`, `EXPOSE 8080`, `HEALTHCHECK`
on `/healthz`. `docker compose up` starts one node seeded with the demo corpus in
`deploy/seed/demo.json` (two indices, seventeen documents, deliberately
multilingual). **The seed is re-applied on every boot** — indices that exist are
left alone, but documents and counter ops are re-applied, bumping versions and
appending to the WAL. It is for demos and schema bootstrapping, not for loading
real data.

### Helm

`deploy/helm/kaus`. A StatefulSet with `volumeClaimTemplates`, a ClusterIP Service
(round-robin is correct — every ready replica holds everything), a headless Service
with `publishNotReadyAddresses: true`, a ConfigMap, a ServiceAccount with no token
mounted, an optional ServiceMonitor, an HPA that is off by default, and a
PodDisruptionBudget **only when replicas > 1** — at one replica a `minAvailable: 1`
PDB makes every node drain hang forever.

Security posture: non-root, read-only root filesystem, all capabilities dropped,
`seccompProfile: RuntimeDefault`, no privilege escalation. The chart ships **no
Ingress template**, on purpose.

### Kubernetes operator

`operator/`, a separate cargo project with its own lockfile. It watches
`KausCluster` (group `kaus.sh`, `v1alpha1`) and reconciles each into a ConfigMap, a
ServiceAccount, two Services and a StatefulSet, by server-side apply. Because there
are no shards, no primary and no quorum, reconciliation is: render, apply, read the
StatefulSet status, write `status` back. It sets a `ReplicationSupported: False`
condition. See [Not implemented](#not-implemented) for the long list of what it
does not do.

### Backup

In v0.1, backup means backing up the volume — a CSI `VolumeSnapshot`, or
`kubectl exec … tar`. A crash-consistent volume snapshot is fine: the data
directory is exactly what kausd recovers from after an unclean stop, and recovery
is the normal path. Alert on **snapshot age** — if snapshotting silently stops,
every restore replays more log than the last, and you find out on the worst day.

---

## API surface

Hand-authored OpenAPI at `crates/kaus-api/openapi.yaml`, served at
`GET /openapi.yaml`. Routes are wired in `crates/kaus-api/src/routes/mod.rs`.

| Method | Path | Notes |
|---|---|---|
| `GET` | `/v1/indices` | list index names |
| `PUT` | `/v1/indices/{index}` | create from a schema; identical re-send is 200, different is 409 |
| `GET` | `/v1/indices/{index}` | schema and stats |
| `DELETE` | `/v1/indices/{index}` | index and everything in it |
| `POST` | `/v1/indices/{index}/_doc` | index a document; `?if_version=` for CAS |
| `POST` | `/v1/indices/{index}/_update` | field-level update, optional upsert |
| `POST` | `/v1/indices/{index}/_counters` | in-place counter ops |
| `GET` | `/v1/indices/{index}/_doc/{id}` | doc-store read, immediately consistent |
| `DELETE` | `/v1/indices/{index}/_doc/{id}` | — |
| `POST` | `/v1/indices/{index}/_bulk` | newline-delimited `WriteOp` objects |
| `POST` | `/v1/indices/{index}/_refresh` | commit now |
| `POST` | `/v1/indices/{index}/_search` | — |
| `POST` | `/v1/indices/{index}/_count` | — |
| `POST` | `/v1/indices/{index}/_analyze` | inspect the analyzer pipeline |
| `POST` | `/v1/indices/{index}/_explain` | why a document scored what it did |
| `POST` | `/v1/indices/{index}/_mget` | doc-store multi-get |
| `GET` | `/v1/q` | list templates |
| `PUT` | `/v1/q/{name}` | register a template |
| `GET` | `/v1/q/{name}?p=…` | run it |
| `DELETE` | `/v1/q/{name}` | — |
| `POST` | `/v1/_snapshot` | snapshot now |
| `GET` | `/healthz`, `/readyz`, `/metrics`, `/openapi.yaml` | — |

Errors are always `{"error": {"type": "...", "message": "..."}}`, with the status
from `KausError::status_code()`: 404 for not-found, 409 for version conflict and
already-exists, 400 for bad request / schema / expr / query, 504 for timeout, 500
for storage and internal.

### Named query templates

A template is a `SearchRequest` as JSON with `{{param}}` placeholders. A string
that is *exactly* `"{{p}}"` is replaced by the parameter's **typed** value; a
placeholder inside a longer string interpolates textually. Clients then call
`GET /v1/q/home_feed?user_id=42` and never learn what ranking the server is
running — ranking changes ship by re-registering a template, not by releasing every
client. Templates are persisted to `<data-dir>/named_queries.json`.

Caveats:

- The template is validated against `SearchRequest` **at registration**, so a typo
  is a 400 then rather than a surprise on the first call. To make that possible, a
  parameter whose value is not a string needs a `defaults` entry — otherwise the
  probe substitutes the string `"placeholder"` and a `size: "{{n}}"` fails to
  typecheck.
- An unbound placeholder at run time is a 400, not a silently empty query.
- Query-string values are parsed opportunistically into typed values: `true` /
  `false` / `null`, then `i64`, then finite `f64`, else a string. A document id
  that looks like a number will arrive as a number.
- Everything the caller passed is placed in `params`, where ranking expressions can
  read it, and `from`, `size`, `timeout_ms` and `cursor` additionally override the
  template.

### `_bulk`

Newline-delimited `WriteOp` objects, one per line, externally tagged by `"op"`. A
bad line fails that item only; the batch continues and the response carries a
result per item in request order, with `errors: true` if any failed.

**`_bulk` applies one event at a time.** Each line gets its own WAL append and its
own apply under the index's write lock (`Engine::apply`,
`crates/kaus-api/src/tantivy_engine/mod.rs:554`); `Wal::append_batch` and
`Writer::apply_batch` exist but are used only on the replay path. So `_bulk` saves
HTTP round trips and nothing else — in particular it does not amortise `fsync`
across the batch under `--wal-sync always`. There is no concurrency within a batch
and no partial-batch rollback.

`delete_by_query` has no route of its own, but it is a `WriteOp`, so it can be sent
as a `_bulk` line (`{"op":"delete_by_query","query":{...}}`). Two things it does
not see, deliberately: **counters** (`counter(...)` evaluates to null, because a
counter-dependent delete would not be reproducible on replay) and **request
params** (there is no request behind a replayed event). It forces a commit first,
so it is a retention operation, not a hot path.

---

## Not implemented

Being specific, because "early" on its own is useless. Each item below is a thing
the documentation or the trait surface implies exists and which does not.

### Multi-replica mode and the shared log

`EventSource` (`crates/kaus-ingest/src/source.rs`) is implemented by `WalSource`
(the local WAL) and `VecSource` (tests). **There is no Kafka/Redpanda source.** The
module contains a `pub mod kafka {}` — an empty module with a doc comment sketching
the implementation — and the workspace carries no Kafka client at all.

Consequence: running more than one replica gives you N independent engines, each
holding only the writes that happened to reach it. **They will diverge.** The Helm
chart warns in `NOTES.txt` and the operator sets `ReplicationSupported: False`;
neither will stop you. One replica is the only correct configuration, which makes a
single-replica Kaus a single point of failure with a restart-time RTO and a
snapshot-interval RPO.

Index creation is not an event on the log either — the schema registry writes
`schemas/{name}.json` directly — so even with a shared log, schema propagation
would need separate work.

### S3 / object-storage snapshots

`SnapshotStore` has exactly one implementation, `LocalDirStore`
(`crates/kaus-snapshot/src/store.rs`). `pub mod s3 {}` is an empty module with a
doc comment describing what the implementation must do. The workspace carries no
object-storage client.

Consequence: a replica cannot be rebuilt without its original volume, and backup is
a volume-snapshot workaround rather than a feature. If the PVC is lost, **there is
nothing to recover from**.

### Authentication

None. Every endpoint is open to anyone who can reach the port, including
`PUT /v1/indices/{index}` and `DELETE /v1/indices/{index}`. There is no API key, no
mTLS client auth, no OIDC, nothing.

### Authorization

None, and the distinction matters: even if you put an authenticating proxy in
front, Kaus has no concept of a user, a role, an index-level permission or a
document-level filter. Anyone who can reach the port can delete any index.

### TLS

kausd serves plain HTTP. There is no `--tls-cert` flag. Terminate TLS in front of
it. The Helm chart deliberately ships no Ingress template.

### Rate limiting

None. No per-client, per-index or global request limit.

### Query cost limits

None. `SECURITY.md` names this as a known limitation. There is a per-request
deadline (`timeout_ms`, default 5000 ms) and a pattern-length cap, and that is the
whole of it — no limit on `size`, on `from`, on aggregation cardinality, on the
number of `bool` clauses, on collapse group count, or on how much memory an
expensive-but-valid query may allocate. A `cardinality` aggregation over a
high-cardinality field, or a collapse over a near-unique one, allocates
proportionally to the data and will be stopped only by the deadline, after the
memory has already been taken.

### Operator: leader election

None. Run exactly one replica of the operator. Two would reconcile the same objects
concurrently — server-side apply makes that harmless rather than corrupting, but it
is pointless write amplification.

### Operator: `spec.indices` is not applied

The operator writes each declared schema into the cluster's ConfigMap at
`indices/<name>.json` and mounts it at `/etc/kaus/indices/`. **It never calls
`PUT /v1/indices/{index}`.** Nothing reads those files. Creating the indices is
still your job.

### Operator: `status.lastSnapshot` is never populated

The field exists in the CRD so that adding it later is not a breaking API change.
kausd does not expose snapshot progress in a form the operator can read, so the
field is always absent. Do not write an alert against it.

### Operator: other gaps

- `spec.snapshot.retain` is rendered into the ConfigMap and nothing more; the
  operator does not prune snapshots. (kausd's own `--snapshot-retain` does.)
- No health endpoint and no metrics on the operator itself, so its Deployment has
  no probes. If it wedges, nothing notices.
- No webhook, no CEL validation, no defaulting admission — so `replicas > 1` cannot
  be rejected outright.
- No Kubernetes Events on the `KausCluster`, so `kubectl describe` will not tell
  you why something is stuck.

### Differential testing against another engine

`crates/kaus-parity` is a **stub**: its entire `main.rs` prints
`kaus-parity: not wired yet`. There is no harness, no corpus, no comparison and no
CI gate.

### Schema evolution

There is no mapping-update API. `PUT /v1/indices/{index}` with a different schema
for an existing index is a 409 (`create_index`,
`crates/kaus-api/src/tantivy_engine/mod.rs:496`). Adding a field means creating a
new index and reindexing. There are also no index aliases, so the cutover is
visible to clients.

### Other absences, for the avoidance of doubt

No vector or kNN search. No highlighting. No suggesters or "did you mean". No
stemming, stop words or synonyms. No nested documents or parent/child joins. No
percolation. No cross-index search. No index templates. No snapshot restore API
(restore happens at boot from the local directory). No reindex API. No
`delete_by_query` HTTP route of its own. No date-histogram, percentile, or
sub-aggregations other than under `filter`. No distributed tracing export (there
are `tracing` spans, but no OTLP exporter).
