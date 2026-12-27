# Migrating an index from OpenSearch

What carries over unchanged, what has to be rewritten, how to move the
documents, how to run both engines side by side, and how to tell when the
cutover is safe.

This page is about moving one index at a time. Nothing here moves a cluster.

---

## Before anything else: three facts that decide whether this is worth doing

**1. There is no snapshot interchange, in either direction.** An OpenSearch
snapshot holds Lucene codec files; Tantivy cannot read them. Reindexing from
OpenSearch into Wagon is the only path, and it is the realistic one: the
[script](#3-move-the-documents) below scrolls the source and bulk-loads the
target.

**2. BM25 scores will differ, and that is by design.** Wagon computes IDF over
the whole collection — over one copy when unsharded, and over statistics summed
from every shard when sharded. OpenSearch computes IDF per shard by default.
Rank order is close. **Absolute scores are not.** Anything that tiers results
by absolute score needs re-tuning against Wagon's own distribution:

- a `min_score` cutoff,
- a relevance threshold in a client (`if (score > 4.2)`),
- a UI that renders a score as a percentage.

Logic that uses only rank order is unaffected. Two smaller sources of
difference: `filter` clauses in Wagon score **exactly zero** (they are wrapped
in a zero-boost constant-score query), and `script_filter` matches score `0.0`
rather than the inner query's score.

**3. No client library is tested against Wagon.** The compatibility work that
exists is real but indirect: `GET /` reports
`{"distribution": "wagon", "number": "7.10.2"}` so a 7.x-era client proceeds;
the error envelope carries an `error.type`, because the Ruby client and
Searchkick reach into it; and `PUT /{index}` tolerates the
`{"settings": …, "mappings": …}` body shape those clients send. None of that is
verified against a real client in CI. The differential suite
(`crates/wagon-parity`) compares the two *engines* on 60 query shapes, writing
each query twice — once in Wagon's dialect, once in OpenSearch's — so it proves
the engines agree, not that the translation layer does.

Budget time for a client-library spike before you budget time for the data.

---

## What transfers unchanged

These routes exist at the same paths, on the same port as `/v1`.

| | |
|---|---|
| Index lifecycle | `PUT`/`GET`/`HEAD`/`DELETE /{index}`, `GET`/`PUT /{index}/_mapping` and `_mappings`, `GET`/`PUT /{index}/_settings` |
| Writes | `POST /_bulk`, `POST /{index}/_bulk`, `GET`/`PUT`/`POST`/`DELETE /{index}/_doc/{id}`, `POST /{index}/_doc` (server-assigned id), `POST /{index}/_update/{id}`, `POST /{index}/_delete_by_query` |
| Visibility | `POST`/`GET /{index}/_refresh`, `POST /{index}/_flush` (an alias for refresh) |
| Reads | `POST`/`GET /{index}/_search`, `POST`/`GET /{index}/_count` |
| Scroll | `POST`/`GET /_search/scroll`, `DELETE /_search/scroll`, `DELETE /_search/scroll/{scroll_id}` |
| Aliases | `GET /_alias`, `GET`/`HEAD /_alias/{name}`, `POST /_aliases`, `GET /{index}/_alias` |
| Templates and rollover | `GET /_index_template`, `PUT`/`GET`/`DELETE /_index_template/{name}`, the same for `/_component_template`, `POST /{index}/_rollover[/{new_index}]` |
| Cluster and cat | `GET /_cluster/health[/{index}]`, `GET /_cat/health`, `/_cat/indices`, `/_cat/shards`, `/_cat/nodes` |

Query shapes that translate: `match` (with `operator`,
`minimum_should_match`, `analyzer` and the fuzzy settings), `match_phrase`,
`match_phrase_prefix`, `match_bool_prefix`, `multi_match` of every type, `term`, `terms`, `range`, `exists`, `prefix`, `wildcard`,
`regexp`, `fuzzy`, `bool` with `minimum_should_match`, `constant_score`,
`function_score` (within limits), and Painless scoring scripts, which are
compiled into Wagon expressions.

Aggregations that translate are listed
[below](#aggregations-with-no-equivalent), with what is refused.

`?routing=` works, and means what it means in Elasticsearch: send the search to
the one shard that can hold its answers. On an unsharded index it is ignored,
as it is there.

Everything above is queried shape by shape, against a real OpenSearch, in
[docs/queries.md](queries.md).

---

## What has to change

### Queries refused by name

Each of these returns a 400 naming the problem, rather than a silent
difference:

| Refused | Why, and what to do |
|---|---|
| `nested` | Nested documents match independently of their parent. Index them as their own index and join in the caller. |
| `knn` | Supported as a query clause. A segment with an HNSW graph is searched approximately and `num_candidates` is its `ef`; a segment without one is scanned exhaustively and returns the true nearest. `query_vector_builder` is still refused: Wagon does not run models, so send the vector. See [vector-search.md](vector-search.md) for the recall this costs. |
| `more_like_this` | Not implemented. |
| `span_near`, `span_term`, `span_or`, `span_not`, `span_first` | Not implemented. |
| `geo_distance`, `geo_bounding_box`, `geo_shape`, `geo_polygon` | No geo types. |
| `function_score` with `random_score` or a decay function (`gauss`, `exp`, `linear`) | Rewrite as `script_score` with an expression. |
| A setting its clause does not have, or that is not implemented | Refused by name. See [opensearch.md](opensearch.md#a-query-clause-is-refused-not-noted). |
| A script in any language but Wagon's own, or Painless using loops, `try`, `throw` or mutable state | Painless is supported for scoring scripts, not as a general language. |
| Any unrecognised query type | `unknown query type \`{other}\`` |

### Aggregations with no equivalent

This section said the opposite until 1.6.0, and said it long after it stopped
being true: it claimed there was no `date_histogram`, no `histogram`, no
`percentiles` and no `filters`, and that sub-aggregations nested only under
`filter`. All four exist, and so do sub-aggregations. The list below
was re-checked against a running server rather than read off the source.

**What transfers:** `terms`, `date_histogram`, `histogram`, `range`, `filter`,
`filters`, `stats`, `sum`, `avg`, `min`, `max`, `value_count`, `cardinality`,
`percentiles`, `percentile_ranks`, and `top_hits` without a `sort` or `from`.

**Sub-aggregations** nest under `terms`, `range`, `date_histogram`,
`histogram`, `filter` and `filters` — so "revenue per category", "average per
month", or a `date_histogram` inside each `terms` bucket, translate directly.
One combination is refused: a `filter` or `filters` inside any of the first
four. Put the `filter` outside.

**What is refused, by name:** `composite`, `date_range`,
`extended_stats`, `missing`, `significant_terms`, the geo aggregations,
`nested` / `reverse_nested`, and every pipeline aggregation.

**Two shapes that need editing rather than replacing:**

- `time_zone` takes `UTC` or a fixed offset such as `+05:30`. A named zone is
  refused: most have two offsets a year, and Wagon carries no table of which
  applies when.
- `cardinality` is exact, not a HyperLogLog sketch, so it does not take
  `precision_threshold` and never reports an approximate count. The cost is
  memory proportional to the distinct values seen.

**One thing Wagon does that OpenSearch does not.** An aggregation over a
sharded index is **exact**. OpenSearch merges each shard's finished `terms`
result, which has already been cut to `size`, and reports the resulting
inaccuracy as `doc_count_error_upper_bound`; tuning `shard_size` makes it
smaller, never zero. Wagon merges the shards' uncut fruits and cuts once, so
there is no error term to report and no `shard_size` to tune.
`crates/wagon-api/tests/sharded_aggs.rs` checks a four-shard result against
the one-shard answer, which is exact by construction.

### Field types with no equivalent

The mapping translator reports these rather than guessing, so you learn about
them before you load a document:

| Source type | Outcome |
|---|---|
| `keyword`, `boolean` | exact |
| `long`, `integer`, `short`, `byte` → `i64`; `unsigned_long` → `u64`; `double`, `float`, `half_float`, `scaled_float` → `f64` | exact |
| `text`, `match_only_text`, `search_as_you_type` | translated; a language analyzer, or one defined in `settings.analysis` from the `standard` tokenizer, lowercasing, stop words, a stemmer and single-word synonyms, carries over; **any other becomes `standard` and is reported with the reason** |
| `date`, `date_nanos` | **always an approximation**: Wagon dates are epoch milliseconds only, whatever the source `format` said. `date_nanos` loses sub-millisecond precision. |
| `constant_keyword` | approximation: the value is stored per document |
| `rank_feature` | becomes `f64`; the query must name `saturation`, `log_feature` or `sigmoid` explicitly |
| `object`, `flattened` | become a `json` field, not indexed and not fast |
| multi-fields (`title.raw`) | become separate `parent.sub` fields, each reported as an approximation |
| `nested` | **dropped**, and the subtree is not walked |
| `integer_range` and the other range types | **dropped**: range fields hold an interval per document |
| `rank_features` (plural) | **dropped**: feature names are data, and Wagon fields are declared |
| `dense_vector`, `knn_vector` | translated, with `cosine`, `dot_product` or `l2_norm` from `similarity`; any other similarity becomes cosine and is reported |
| `geo_point`, `geo_shape`, `ip`, `completion` | **dropped**: no such field type |

`copy_to`, `normalizer`, `similarity` on text and `null_value` have no
equivalent. The field is created without them, and the response to creating the
index reports each one with what follows from it.

Nested `properties` flatten to dotted names, so `author: {properties: {name}}`
becomes a field called `author.name`. `index: false` becomes `indexed: false`,
and `doc_values: false` becomes `fast: false`. `text` fields are always
`fast: false`, because an expression cannot read analysed text.

`index.number_of_shards` is honoured, in the flat or nested spelling, as a
string or a number. `number_of_replicas` is deliberately ignored — replication
in Wagon is `shard_nodes` or a shared log, not a number.

### Other differences that will bite

- **`/_search` with no index is refused.** It returns a 400 listing the indices
  that exist. There is no wildcard index pattern.
- **`PUT /{index}/_settings` accepts three settings as no-ops** —
  `number_of_replicas`, `refresh_interval`, `max_result_window` — so a copied
  settings block does not fail, and refuses anything else by name.
- **There is no dynamic mapping on the native API.** There *is* on the
  Elasticsearch-compatible write routes, where a field is inferred from the
  value and added before the document is written: `true` → boolean, `42` →
  whole number, `1.5` → number, `"text"` → analysed text with a keyword twin,
  an array → the first value's type multi-valued, and an **object is refused**.
  A string becomes text, matching Elasticsearch, and is not made fast.
- **A field cannot be retyped or removed** once the index exists. Adding one is
  allowed through `PUT /{index}/_mapping`, and the rebuild needs a single-shard
  index.
- **`allow_partial_search_results` defaults to `false`**, the opposite of
  Elasticsearch. A search that cannot reach a shard fails rather than returning
  a quietly incomplete 200.
- **Deep paging** is capped by `--max-search-size` (10,000, the same default as
  Elasticsearch's `max_result_window`). Use `search_after` or `scroll`.

---

## Moving an index

### 1. Translate the mapping

```bash
curl -s localhost:9200/my-index/_mapping > mapping.json
wagonctl migrate schema mapping.json --name my-index --out schema.json
```

The schema goes to the file (or to standard output); **the report goes to
standard error**, so it cannot end up inside the schema. The report lists two
kinds of problem separately: fields that were *dropped*, which will not exist,
and fields that were *approximated*, which will exist and behave differently.

`--id-field` names the field holding the document id, defaulting to `id`.
OpenSearch keeps `_id` outside the mapping, so it cannot be inferred. If the
named field was not in `properties`, it is appended as a plain keyword.

`--strict` exits non-zero unless every field translated exactly. Use it in CI
once you have decided the index is clean; use it the first time to see how far
from clean it is.

The same translator runs behind `PUT /{index}`, so you can also create the
index by posting the OpenSearch mapping straight at Wagon and reading the
`wagon_notes` array off the response:

```json
{"acknowledged": true, "shards_acknowledged": true, "index": "things",
 "wagon_notes": [{"field": "location", "type": "geo_point", "dropped": true,
                 "reason": "Wagon has no `geo_point` field type"}]}
```

`wagon_notes` is present only when something was dropped or approximated. To
choose the id field through that route, add a non-Elasticsearch key to the
body: `{"wagon": {"id_field": "sku"}}`.

A search response carries the same array for the same reason. Elasticsearch
refuses a search body with a key it does not know; Wagon answers it, because
refusing would also refuse every body carrying a field Wagon has not
implemented yet, and a migration should not stop on a key nothing depends on.
But a key that is read by nobody and reported by nobody is how a typo becomes
a wrong answer — `{"quary": {...}}` is one letter from `query` and searches
the whole index instead:

```json
{"hits": {...},
 "wagon_notes": [{"key": "quary", "ignored": true,
                 "reason": "Wagon does not read `quary` in a search body; it had no effect"}]}
```

If you are porting queries, read this array. A search that returns more than
you expected and carries a note is almost always a misspelt key, not a
difference in scoring.

### 2. Fix the schema by hand

The translator is deliberately conservative. Three edits are almost always
worth making before you load anything:

- **Mark as `fast` every field an expression, a sort key or an aggregation will
  read.** A non-fast field reads as `null` from an expression **silently** —
  not an error — and null arithmetic collapses the score to 0.0. This is the
  single most common thing to get wrong.
- **Declare the counters.** They have no equivalent in an OpenSearch mapping,
  so nothing can infer them. This is the reason you are here.
- **Decide `shards` and `routing_field` now.** Both are part of the on-disk
  layout and changing either later is a reindex. If a tenant, customer or
  region appears in nearly every query, make it the routing field; if nothing
  does, leave the index unsharded and read
  [docs/sharding.md](sharding.md) before adding shards, because a scattered
  search is slower than no sharding at all.

Create the index:

```bash
curl -XPUT localhost:8080/v1/indices/my-index \
  -H 'content-type: application/json' -d @schema.json
```

### 3. Move the documents

```bash
./scripts/migrate-from-opensearch.py \
    --from http://localhost:9200/my-index \
    --to   http://localhost:8080/v1/indices/my-index \
    --schema schema.json --dry-run
```

A dry run reads one batch, shows you the first converted document, and writes
nothing. Read that document before you run it for real.

```bash
./scripts/migrate-from-opensearch.py \
    --from http://localhost:9200/my-index \
    --to   http://localhost:8080/v1/indices/my-index \
    --schema schema.json --batch 1000 --scroll 5m
```

Stdlib-only Python 3. It reads with a scroll and writes with `_bulk`, verifies
the count at the end, and **writes nothing to the source**. Note that `--to`
points at the native `/v1/indices/...` API, not the compatibility one.

It makes exactly four conversions, which are the four a plain scroll-and-copy
would get wrong:

- sends the source `_id` as the `"id"` field, wherever the source index keyed
  it;
- converts every date field to epoch milliseconds, which is all Wagon takes;
- copies each text field into its `.keyword` twin, since Wagon has no
  multi-fields and an unfilled twin aggregates to nothing;
- drops the fields the translator dropped, rather than having every write
  rejected.

For a large index, run it with `--wal-sync interval` (the default) and raise
`--commit-interval-ms` on the target for the duration — sixteen shards each
committing every second is sixteen commits a second, and during a bulk load
nobody is searching. Put them back afterwards.

`wagonctl bulk <index> <file|->` is the other way in, if you already have
newline-delimited JSON.

**A source that wants credentials**, which is most of them. Either put them in
the URL, or pass them separately and keep the password out of `ps`:

```bash
SRC_PASSWORD=... ./scripts/migrate-from-opensearch.py \
    --from https://opensearch.internal:9200/my-index \
    --to   http://localhost:8080/v1/indices/my-index \
    --schema schema.json --src-user admin --insecure --limit 1000
```

`--insecure` skips verification of the source's certificate, which a cluster
with its own CA will need and nothing else should use. Credentials given in
the URL are stripped before anything is printed, so they stay out of the log.

`--limit N` stops after N documents. Use it the first time: it tells you the
schema and the conversion are right without copying a hundred million
documents to find out, and the count check at the end is against the sample
rather than the whole index, so a sampled run does not report a false
mismatch.

### 4. Backfill the counters

Nothing in an OpenSearch document is a Wagon counter, so this is a separate
pass, from wherever the numbers actually live:

```bash
curl -XPOST localhost:8080/v1/indices/my-index/_counters \
  -H 'content-type: application/json' \
  -d '{"id":"p2","ops":[{"kind":"set","name":"likes","value":1402}]}'
```

Use `set`, not `incr`, for a backfill: a counter write is idempotent on the log
offset, but re-running the backfill script is not re-applying the log, and
`incr` would double.

---

## Running both side by side

The cutover that works is dual-write, single-read, then flip.

**1. Dual-write from the application.** Every write goes to both engines. Write
to Wagon *after* OpenSearch and do not fail the request if Wagon refuses — log
it. The refusals are your remaining schema problems, and you want a list of
them rather than an outage.

**2. Keep reading from OpenSearch.** Nothing user-facing reads Wagon yet.

**3. Shadow-read.** For some fraction of queries, run both and compare. What to
compare, in order of how much it tells you:

| Compare | Expect | If it differs |
|---|---|---|
| The **set** of document ids returned | identical | a real bug, or a dropped field the query filters on |
| `hits.total` | identical | documents did not all arrive, or a filter means something different |
| The **order** of ids | close, not identical | expected where scores are close; investigate if the top hit moves |
| Absolute scores | **different** | expected. Do not alert on this. |

**4. Flip reads behind a flag**, one query shape at a time, starting with the
ones that use only rank order and leaving the score-thresholded ones until you
have re-tuned their thresholds against Wagon's distribution.

**5. Stop dual-writing** only after the backfill count, the shadow-read set
comparison and a full snapshot-and-restore have all passed on Wagon.

### How to know it is safe

Concretely, before you turn OpenSearch off:

- [ ] `GET /_cat/indices` on both shows the same document count.
- [ ] A sample of real production queries — not synthetic ones — returns an
      identical **set** of ids from both engines.
- [ ] Every query shape the application sends has run against Wagon at least
      once without a 400. The refused-by-name list above is only useful if
      something has actually tried.
- [ ] Every absolute-score threshold in the codebase has been found and
      re-tuned, or removed. Grep for `min_score`.
- [ ] A snapshot has been taken **and restored** into a fresh index, and the
      restored index returns the same results. Restore is not exercised by
      taking a backup.
- [ ] `/readyz` has been watched through a restart of the node, so you know how
      long recovery takes on your corpus.
- [ ] Authentication is configured. An unconfigured `wagond` permits index
      deletion to anything that can reach the port.
- [ ] If the index is spread across nodes: a node has been stopped and the
      behaviour observed. Reads fail over; writes to that node's shards are
      refused until something promotes a copy, and outside Kubernetes that
      something is you.

---

## What you give up, and what you gain

**Give up:** nested documents, geo queries, `more_like_this`, phrase and
completion suggesters, pipeline aggregations, cross-index search, document- and
field-level security, index lifecycle management, a managed service, Kibana,
and everyone else's production experience.

**Gain:** counter updates that do not reindex the document (0.05 ms at p50
against 0.37 ms for the equivalent scripted update, from the generated
[benchmarks](benchmarks.md#the-write-path-a-counter-bump)), ranking as a compiled
expression that ships without a client release, exact `cardinality`, correct
UAX #29 tokenisation for Indic scripts, about a fifth of the memory, and a p95
less than half OpenSearch's at matched shard counts
([comparison.md](comparison.md)).

Whether that trade is worth making depends almost entirely on the first item in
each list.

---

## See also

- [opensearch.md](opensearch.md) — the compatibility layer, feature by feature
- [queries.md](queries.md) — every query shape with its OpenSearch equivalent
- [comparison.md](comparison.md) — the two engines measured the same way
- [faq.md](faq.md) — why a BM25 score differs, and what to do about it
- [../FEATURES.md#not-implemented](../FEATURES.md#not-implemented)
