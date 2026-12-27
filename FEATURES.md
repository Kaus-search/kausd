# Wagon features

Everything Wagon 0.2 actually does, with the caveats that would otherwise surprise
you, and a closing section listing what is **not** implemented.

Every claim here was checked against the code, and each one names the file you can
check it against. Where the code and a doc disagreed, the code won.

Companion documents: [the README](README.md#is-wagon-for-you) for how this stacks up against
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
- [Sharding and distribution](#sharding-and-distribution)
- [Security](#security)
- [Operations and deployment](#operations-and-deployment)
- [API surface](#api-surface)
- [Not implemented](#not-implemented)

---

## Text search

The query AST lives in `crates/wagon-core/src/query.rs`; compilation to Tantivy
queries is `crates/wagon-query/src/compile.rs` and `crates/wagon-query/src/text.rs`.

| Query | What it does |
|---|---|
| `match` | Analyses the text with **the field's own analyzer**, then combines the tokens. `operator` is `"or"` (default) or `"and"`, and `minimum_should_match` takes a count, a percentage or a condition such as `"2<75%"`. |
| `multi_match` | The same analysis per field, with per-field boosts. With `tie_breaker` the fields compete through a dis-max; without it the per-field scores add. `kind` is `match`, `phrase` (with `slop`), `phrase_prefix`, `bool_prefix` or `cross_fields`, which looks for each word in any of the fields. |
| `phrase` | Tokens in order, with `slop`. |
| `phrase_prefix` | Every token must match in order; the last matches as a prefix. The search-as-you-type shape. |
| `prefix`, `wildcard`, `regexp` | Pattern queries, each with a `case_insensitive` flag. |
| `fuzzy` | Levenshtein, with length-tiered edit distance. `prefix_length` leading characters have to be exactly right. |

The analysed clauses also take `options`: `analyzer` in place of the field's own,
`zero_terms_query` (`"all"` matches everything when the text comes to no words,
as with nothing but stop words), and `prefix_length` and `transpositions` for
`fuzziness`.

### Analysis

`crates/wagon-analysis/` ships six analyzers, and only those six
(`BUILTIN_ANALYZERS` in `crates/wagon-analysis/src/registry.rs`):

| Name | Chain | Used for |
|---|---|---|
| `standard` | UAX #29 words + lowercase | `text` fields by default |
| `keyword` | the whole value, one term | `keyword` fields |
| `keyword_lower` | the whole value, lowercased | `keyword` with `lowercase: true` |
| `prefix` | words + lowercase + edge n-grams (1–20 chars) | the `._prefix` subfield |
| `shingle_2` / `shingle_3` | words + lowercase + 2- or 3-grams | the `._2gram` / `._3gram` subfields |

**Indic tokenisation is the guarantee this crate exists for.**
`UnicodeWordTokenizer` (`crates/wagon-analysis/src/tokenizer.rs`) implements UAX #29
word segmentation, so vowel signs and viramas stay inside their word instead of
splitting it. A tokeniser that splits on "non-alphanumeric" characters builds a
valid index and returns wrong results for every Indic script without reporting an
error; the crate carries tests in Telugu, Tamil, Kannada, Malayalam and Hindi that
fail if anyone changes this.

Caveats:

- **Stemming covers the eighteen Snowball languages**, under the names
  Elasticsearch uses (`english`, `french`, `german`, ...), so a mapping that
  names one carries over. **There is no ASCII folding.** Stop words are
  dropped only where asked: Elasticsearch's language analyzers drop them
  unprompted and these do not, so by default `the` is a term here and is not
  there. Matching is unaffected; scores differ.
- **An index can define an analyzer**: a base (`standard` or a language) with
  `stopwords`, `synonyms` or both, as `analyzers` in a native schema or
  `settings.analysis` in an Elasticsearch one. Stop words are single words or a
  whole list by name (`_english_` and twelve others), dropped when writing and
  when searching. A phrase keeps the gap: `state of the art` does not match
  `state art`. They are part of the index, so changing them means reindexing,
  where changing synonyms does not. A `search_as_you_type` field refuses them.
  An Elasticsearch definition using any other tokenizer or filter is reported
  in `wagon_notes` on each field naming it, with the reason, and that field
  falls back to `standard`.
- Naming an analyzer that neither the engine nor the index has is an error at
  query time, not at index creation: schema validation only checks that the name
  is non-empty.
- Replacing a registered analyzer does **not** re-analyse anything already indexed.
  The code logs a warning; treat it as a reindex.

### Fuzzy

`Fuzziness::Auto { low: 5, high: 10 }` is the default: 0 edits below 5 characters,
1 below 10, 2 at or above (`crates/wagon-core/src/query.rs`). Length is counted in
**characters, not bytes**, so Indic scripts tier the same way Latin ones do. An
explicit `Fuzziness::Exact(n)` is capped at 2, which is Tantivy's automaton limit.

**The `fuzzy` query does not analyse its input.** `compile_fuzzy`
(`crates/wagon-query/src/compile.rs`) builds `Term::from_field_text(field, value)`
from the raw string. On a `text` field indexed with `standard` — which lowercases —
a query for `"Anitta"` is looked up as the literal term `Anitta` and matches
nothing, while `"anitta"` matches. The `match` query *does* analyse, and applies
fuzziness per resulting token, so `{"type":"match", "fuzziness":...}` is usually
what you want. There is a second trap in the same place: because the tier is
computed from the term length, a 4-character typo gets 0 edits and finds nothing —
`fuzziness_tiers_by_term_length` in `crates/wagon-query/src/tests.rs` pins exactly that.

### Search-as-you-type

A field declared `"search_as_you_type": true` gets three derived subfields:
`._2gram`, `._3gram` and `._prefix`. `phrase_prefix` routes to them by how many
*complete* tokens the query has (`sayt_phrase_prefix` in
`crates/wagon-query/src/text.rs`):

| Complete tokens | Field used |
|---|---|
| 0 | none — the single token is the prefix |
| 1 | the root field |
| 2 | `._2gram`, one shingle |
| ≥ 3 | `._3gram`, every consecutive triple, all required |

Caveats:

- **A shingle analyzer emits nothing when a value has fewer tokens than the shingle
  size** (`crates/wagon-analysis/src/filters.rs:277`). A two-word title has no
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
  (schema rule 8, `crates/wagon-schema/src/validate.rs`).

### Pattern queries

- Patterns are length-capped at 1024 bytes before they reach the automaton compiler
  (`MAX_PATTERN_LEN`, `crates/wagon-query/src/patterns.rs`), and Tantivy rejects a
  pattern whose DFA would exceed its size budget. A hostile pattern is an error,
  not a hang. There is a test asserting that nested-repetition patterns like
  `((a*)*)*b` resolve in under ten seconds (`pattern_queries_*` in
  `crates/wagon-query/src/tests.rs`).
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
| `terms` | Any of the values. **An empty list matches nothing**, not everything. Lists longer than `TERMS_BITMAP_THRESHOLD` become a constant-score bitmap membership test (`crates/wagon-query/src/terms_bitmap.rs`); shorter ones are a scoring disjunction. |
| `range` | `gte` / `gt` / `lte` / `lt`. Setting both of a pair, or neither bound, is a 400. |
| `exists` | — |
| `bool` | `must`, `should`, `filter`, `must_not`, `minimum_should_match`. |
| `const_score`, `boost` | Wrap a query. |
| `ids` | Any of the given document ids. Translated to `terms` on `_id`. |

**`_id` names the schema's id field** in any query, sort or aggregation that
takes a field name. A schema calls that field whatever it likes — `id`,
`doc_key`, a primary key's name — and a client does not know which: an `ids`
query is defined in terms of `_id`, and pinning one document to the top of a
feed is `{"term": {"_id": ..}}`. The alias is resolved in the query layer, so
a document that arrives *carrying* a field called `_id` is still naming a
field the schema does not declare, and is still refused.

Caveats:

- **Keyword ranges compare lexicographically**, byte by byte over the UTF-8 of the
  term — not numerically and not by collation. `{"gte": "9"}` excludes `"10"`, and
  `"Z"` sorts before `"a"`. Declare the field numeric if you need numeric order.
  (`compile_range`, `crates/wagon-query/src/compile.rs`.)
- **Indexed date terms are truncated to whole seconds.** Tantivy's
  `DATE_TIME_PRECISION_INDEXED` governs the inverted index whatever the field asks
  for. A range bound is floored to the start of its second, so `{"lt": 1500}`
  behaves as `{"lt": 1000}`. Sub-second date *ranges* are not expressible.
  Meanwhile `wagon-index` keeps the **fast field at milliseconds**, so an expression
  reading `field("created_at")` sees the full millisecond value. The two are
  deliberately different granularities and the mismatch catches people out.
- **An integer offered to a keyword field matches the keyword `"123"`.** The
  coercion is deliberate and symmetric: the indexing side applies the same rule
  (`crates/wagon-query/src/coerce.rs`).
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

The default. **IDF is global, not per shard.** On an unsharded index that costs
nothing: one copy, one set of collection statistics. On a sharded index, and on
one spread across machines, the statistics of every shard are summed and every
shard scores against the total, so a term is weighed against the whole corpus
and hits from different shards can be merged by score. Across machines that
costs a round trip, and `search_type=query_then_fetch` is how to decline to pay
it — see [Sharding and distribution](#sharding-and-distribution). Either way
absolute scores differ from an engine that scores each shard on its own
statistics. See
[Migrating from OpenSearch](docs/opensearch.md#migrating-an-index) and
`docs/adr/0001-single-machine-full-copy.md`.

### `script_score` and `script_filter`

`script_score` wraps an inner query and runs a compiled expression over every
document the inner query produces. `mode` combines the expression's result with
the inner BM25 score: `replace` (the default), `multiply`, `sum`, `min`, `max`.
`min_score` drops documents below a threshold.

`script_filter` keeps documents for which the expression is truthy. **Matching
documents score 0** — a `script_filter` contributes nothing to ranking.

What an expression can see (`EvalContext`, `crates/wagon-core/src/store.rs`):

- `field("name")` — a **fast field** on the current document. A field that is not
  declared `fast` reads as `Value::Null`, silently; it is not an error
  (`crates/wagon-query/src/script.rs`, `SegmentEval::field_value`).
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

`crates/wagon-expr/`. Compiled once per query into an AST walked by an evaluator;
`Expr` is `Send + Sync` and shared across scoring threads.

- **Literals:** numbers, strings, booleans, `null`, array literals.
- **Operators:** `+ - * / %`, `== != < <= > >=`, `&& || !`, ternary `? :`.
- **Functions** (the complete list, from `Func::from_name` in
  `crates/wagon-expr/src/funcs.rs`): `min`, `max`, `abs`, `exp`, `ln`, `log10`,
  `sqrt`, `pow`, `floor`, `ceil`, `round`, `size`, `contains`, `sum`, `any`,
  `intersects`, `coalesce`, `now`, `saturation`, `log_feature`, `sigmoid`,
  `linear`.
- **Rank features:** `saturation(x, pivot)` = `x/(x+pivot)`;
  `log_feature(x, scaling)` = `ln(scaling + x)`;
  `sigmoid(x, pivot, exp)` = `x^exp/(x^exp + pivot^exp)`; `linear(x)` = `x`.

Null semantics are fixed, documented and individually tested
(`crates/wagon-expr/tests/null_semantics.rs`). The ones that catch people:

| Form | Result |
|---|---|
| `null == null` | **`true`** |
| `null == 0`, `null == ""`, `null == false` | `false` |
| any arithmetic touching null | `null` |
| any **ordered** comparison with null (`null < 1`, `1 <= null`) | **`false`** |
| null in a boolean or ternary condition | false |
| `!null` | `true` |
| `size(null)` | `0` |
| `contains(null, x)`, `any(null, x)`, `intersects(null, xs)` | `false` |
| `min(1, null)`, `max(null, 2)`, `saturation(null, 2)` | `null` |
| `sum([1, null, 2])` | `3` — nulls contribute nothing |
| division or `%` by zero | `null`, never a panic and never infinity |
| any non-finite arithmetic result | `null`; the four rank features instead yield `0.0` |

Two more:

- `contains` is strict `Value` equality, so `contains([1], 1.0)` is **false**
  (`I64(1) != F64(1.0)`). `any` uses the language's `==`, which compares across
  numeric widths. They are not interchangeable.
- `intersects(a, b)` is true when the two share any value, comparing like `any`.
  It is the multi-valued form of the question `any` answers for one value: *does
  this document's list of ids meet the list this request carries*. Without it
  that needs a loop, and an expression has no loop — see **Porting a scripted
  ranker** below.
- Arithmetic on a value that is neither numeric nor null — a string, an array, a
  bool — is an **error**, not a silent coercion. Between two literals it is caught
  at compile time.

### Porting a scripted ranker that loops

A Painless ranker over a multi-valued field is usually written as a loop:

```java
double C = 0;
for (circleId in doc['circle_ids']) {
  if (params.a.contains(circleId)) { C = 4; break; }
  else if (params.b.contains(circleId)) { C = 3; break; }
  else if (params.c.contains(circleId) && C < 0.5) { C = 0.5; }
}
```

Wagon compiles a script to one expression per document and refuses the loop by
name. The rewrite is `intersects` and `max`:

```
max(intersects(field("circle_ids"), param("a")) ? 4 : 0,
    intersects(field("circle_ids"), param("b")) ? 3 : 0,
    intersects(field("circle_ids"), param("c")) ? 0.5 : 0)
```

**These are not the same function, and the difference is easy to miss.** The
loop `break`s on the first matching value in doc-values order, which is sorted
ascending, so a document matching two break-tiers takes the tier of its
*lowest id* — not its best tier. The rewrite takes the best tier. For
`circle_ids = [5, 900]` with `5` in tier 1 and `900` in tier 4, the loop scores
1 and the rewrite scores 4.

They agree whenever a document cannot match two break-tiers at once, which is
the usual case and often an invariant of the data. Check that it holds before
porting: if it does the rewrite is exact, and if it does not, the rewrite is a
decision about what the rule should mean.

A bool is not a number here: `4 * intersects(...)` is an error rather than
`4 * 1`. Write the tier as a ternary, as above.

A scoring expression that errors yields a score of 0.0 (`Expr::eval_score`); a
filter expression that errors yields `false` (`Expr::eval_bool`). Nothing panics on
user input; parser recursion is capped by `MAX_DEPTH`.

### Sorting

`sort` is a list of keys compared in turn, and `wagon-collect` appends one more the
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
  (`crates/wagon-collect/src/sort.rs:12`).
- **You cannot sort directly on a counter name.** `validate_sort_key`
  (`crates/wagon-schema/src/validate.rs:355`) accepts `_score`, `_expr`, or a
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
plus the next `n` within each group. `crates/wagon-collect/src/collapse.rs`.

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
  (`crates/wagon-collect/src/collapse.rs:75`) but `SearchResponse` has no field for
  it, so it never reaches a client. If you need "how many authors matched", run a
  `cardinality` aggregation on the collapse field.
- The collapse field must be declared `fast`.

---

## Aggregations

`crates/wagon-collect/src/aggs.rs`. Computed directly over columnar fast fields;
Tantivy's own aggregation engine is deliberately not used.

| Aggregation | Output |
|---|---|
| `terms` | `{"buckets": [{"key": k, "doc_count": n}, ...]}` |
| `range` | `{"buckets": [{"key": s, "from": f, "to": t, "doc_count": n}, ...]}` |
| `date_histogram` | `{"buckets": [{"key": ms, "doc_count": n}, ...]}` |
| `cardinality` | `{"value": n}` |
| `value_count` | `{"value": n}` |
| `stats` | `{"count", "min", "max", "sum", "avg"}` |
| `filter` | `{"doc_count": n, "<sub-agg>": {...}}` — nests |
| `filters` | `{"buckets": {"<key>": {"doc_count": n, ...}}}`, or a list for the anonymous form — nests |
| `top_hits` | `{"hits": {"total": {...}, "max_score": s, "hits": [{"_id", "_score", "_source"}]}}` |

Caveats:

- **`top_hits` orders by score and nothing else.** An explicit `sort` is
  **refused with a 400**, not accepted and ignored. Everything else unread in
  an aggregation body is reported through `wagon_notes` and dropped, because
  refusing would break migrations over parameters that only affect
  presentation; `sort` and `from` choose *which documents come back*, so
  accepting them silently would answer a different question than the one
  asked. The order is the one a search with no `sort` uses — score
  descending, document id breaking ties — and it is the same compiled sort,
  so a bucket's documents and the response's own hits cannot disagree.
  `size` defaults to **3**, as in Elasticsearch, and the cost limiter counts
  a `top_hits` as `size` rather than as one metric: `size: 100` under a
  `terms` of 1000 is 100,000 documents held during collection.
- **`top_hits` bodies are filled after the aggregation runs.** The collectors
  see columns, not documents, so they render `_id` and `_score` and the
  engine fills `_source` in one bulk read for the whole tree — not one per
  bucket, which is the N+1 this aggregation exists to avoid. A document the
  store cannot produce comes back without `_source` rather than with an empty
  one.
- **`filters` buckets are independent, not a partition.** Each is its own
  predicate run over every matching document, so a document answering two of
  them is counted in both and the counts need not sum to the number of
  matches. That is the difference from `terms`, where each document picks one
  bucket. Each bucket carries its own copy of the sub-aggregations, and the
  request's bucket limit counts one per bucket rather than one for the whole
  aggregation.
- `filters` has two spellings in Elasticsearch and both work. A map of named
  queries answers with an object keyed by those names; a list of queries
  answers with a list in the order given, because position is the only name
  those buckets have.
- **`other_bucket` is not supported** and says so. "Everything else" is only
  well defined when the buckets partition the matches, which these do not: it
  would have to be a `must_not` of every filter, which is clearer written out
  as its own bucket.

- **`cardinality` is exact, not approximate.** It is a real distinct count backed
  by a hash set, not HyperLogLog. Wagon holds the whole dataset locally, so an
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
- Every aggregation with buckets nests: `terms`, `range`, `date_histogram`,
  `filter` and `filters`. A `filter` inside a `terms`, `range` or
  `date_histogram` bucket is refused by name, because a bucket's accumulators
  are built after the segment reader is gone and a `filter`'s predicate is
  compiled against it -- invert it, or ask alongside. A `terms` or
  `date_histogram` with sub-aggregations opens at most 65,536 buckets a segment
  and refuses past that, rather than running the process out of memory quietly.
- An empty `date_histogram` bucket, filled in because `min_doc_count` is 0,
  carries its sub-aggregations too, with the answers they give over nothing.
- No nested/reverse-nested, no pipeline aggregations.
- Aggregations honour the request deadline; a search cut short returns partial
  aggregation results alongside `timed_out: true`.
- **An index with several shards aggregates over all of them, exactly.** Each
  shard collects its own fruits, the fan-out merges those and renders once.
  Merging shards' *finished* results would not be exact: by then a `terms`
  result has been cut to `size`, and a bucket that missed one shard's cut can
  still belong in the global answer -- that is the approximation Elasticsearch
  ships and reports as `doc_count_error_upper_bound`. Wagon does not take it;
  the fruits it merges are uncut. `crates/wagon-api/tests/sharded_aggs.rs`
  checks every shape against the one-shard answer, which is exact by
  construction. The cost is that a shard holds its whole term map until the
  merge, so memory scales with distinct values, not with `size`.
- Aggregations and a `routing` key are independent: routing narrows a search to
  one shard and is faster when a query has a key, but an aggregation over the
  whole corpus no longer needs one.

---

## Documents and the key-value store

### Three stores per index

| Store | Crate | Holds | Visibility |
|---|---|---|---|
| Tantivy index | `wagon-index` | text, filters, columnar fast fields | after the next commit (default 1000 ms) |
| Counter store | `wagon-counters` | numbers and small int sets, mutated **in place** | immediate |
| Doc store | `wagon-docstore` | versioned records | immediate |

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
  (`crates/wagon-index/src/update.rs`). Only *counters* avoid a reindex.
- **The id field cannot be updated**, and an unknown field name in an update op is
  a 400. The native `/v1` routes have no dynamic mapping: a field the schema does
  not declare is refused rather than guessed at, which is how a typo in a field
  name is a loud error instead of a document that silently matches nothing. The
  Elasticsearch-compatible write routes do infer one
  (`crates/wagon-es/src/dynamic.rs`) and declare it before the document is
  written, because a client that relies on Elasticsearch's dynamic mapping
  cannot otherwise write its first document. A JSON object is still refused;
  there are no nested documents to infer it into.
- **Nested arrays are rejected** at conversion time
  (`crates/wagon-index/src/convert.rs:74`). There are no nested documents and no
  parent/child.
- **Documents are stored twice.** Fields declared `stored: true` (the default) are
  written to Tantivy's stored fields *and* the whole document is written to the
  doc store (`crates/wagon-api/src/tantivy_engine/sink.rs`). `_source` on a hit is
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
  (`crates/wagon-ingest/src/writer.rs`, routing table).
- Counter writes are **visible to scoring immediately**; they never need a refresh.
- `i64_set` is for **small, bounded** sets (viewer ids, recent timestamps). It is
  not a growth structure; use `trim_set` to bound it.
- Read semantics (`crates/wagon-counters/src/lib.rs:80`): an undeclared counter or a
  document with no row reads `Value::Null`; a declared-but-never-written slot reads
  the `CounterDef` default, or null if there is none; an empty `i64_set` reads as an
  empty array, never null.
- `GET /v1/indices/{index}/_counters/{id}` reads the whole record back, through the
  same resolution the scoring loop uses, so the two can never disagree. Before 1.0
  there was no read at all: confirming a counter write meant running a `script_score`
  search or reading an `_explain` tree, both of which answer a different question and
  cost a query to ask. A document with no record is not a 404 — the counter store
  cannot tell "never counted" from "no such document", so the answer is the values a
  query would see with `found: false` beside them.
- A counter write answers `created` the first time a document is counted and
  `updated` after that, the same distinction `_doc` draws. It said `updated`
  unconditionally until 1.0, which hid the one case worth noticing: a bump that
  started a new record when you thought you were adding to an old one is almost
  always a wrong id.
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
`crates/wagon-index/src/lib.rs`).

### Cursors

`cursor: ""` opens a deep iteration, `cursor: "<token>"` continues one. A cursor is
an opaque HMAC-SHA256-signed token carrying the last hit's sort values, its id, the
reader generation and an expiry — client state, not server state, so there is no
scroll context to keep alive. A cursor comes back for as long as the page is full;
an empty page ends the iteration and returns none.

Caveats:

- **A commit invalidates every outstanding cursor.** The reader generation is baked
  into the token and `Inner::commit` increments it
  (`crates/wagon-index/src/lib.rs:353`), so a cursor issued before the commit is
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
  ignored (`crates/wagon-collect/src/lib.rs`, "Totals").
- A search past `timeout_ms` stops where it is and returns **200 with
  `timed_out: true`** and partial results — it does not error. The deadline clock
  is read once every 1024 documents, so it is approximate at that granularity.
  `timeout_ms: 0` is a deadline that has already passed.

---

## Durability and recovery

### The write path

Every mutation becomes a `WriteEvent` on an ordered log and is applied by **one
writer per index**, so no code path in the engine needs retry-on-conflict. By
default the log is a local write-ahead log (`crates/wagon-ingest/src/wal.rs`);
`--kafka-brokers` puts it on a shared one instead, one topic of one partition per
index, so that several nodes can replay the same order. The shards of one index
share a log per write stream: a request is one append run and one flush however
many shards it touched, and a record names the shard it belongs to.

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

A record that does not fit on a full disk is cut off again and its write is
refused, so the log stays readable and takes writes once there is room. After a
**failed fsync** the log refuses writes until the node restarts: the kernel may
have dropped the pages it could not write, and a later fsync that succeeds says
nothing about them.

A power cut can leave the newest snapshot ahead of the log, because snapshots are
synced as they are taken. The log then continues from the snapshot's offset.

`scripts/power-cut/run.py` tests this table. It keeps only what was synced when
it kills a node, starts another on that, and checks every acknowledged write.

`--index-sync` is a different fsync and a different question. A Tantivy
commit both makes documents searchable and flushes them to the device;
`--index-sync on-demand` keeps the first and drops the second, which is the
split Lucene makes between `refresh` and `flush`. It loses nothing, because
nothing is ever recovered from the live index directory: a boot replaces it
from the newest snapshot, and a boot with no snapshot replays the log from
offset zero. What it does cost is that a directory left unsynced is marked
and then **discarded at the next boot whether or not the shutdown was
clean**, so a restart always rebuilds from the snapshot and the log, and
`discarded_unsynced` in the recovery log is not a fault. A shard this node
*follows* ignores the setting and always commits durably: its events are in
another node's log, so its directory is the only record of what it holds.

The default is `every-commit` because the win is a property of the machine.
It is +25.9% at sixteen shards on macOS, where an fsync is `F_FULLFSYNC`,
and +4.2% on a Linux Xeon. See [docs/throughput.md](docs/throughput.md).

### Replay idempotence

Three operations are **not** idempotent: `CounterOp::Incr`, `UpdateOp::Incr` and
`DocPut` with `if_version`. The engine does not pretend replay is harmless; it
guarantees an applied event is never applied twice, with two rules
(`crates/wagon-ingest/src/writer.rs`):

1. **The offset fence.** The writer holds `next_offset`. An event below it is
   dropped untouched; an event *above* it is a gap and is **refused**, because
   silently skipping a lost event corrupts state as badly as applying one twice.
2. **The fence and the store state are durable together, or not at all.** The only
   durable state is a snapshot. With none, the log is replayed onto nothing: what
   the last run left in the live directories is removed first. On boot the three live store directories are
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
(`crates/wagon-snapshot/src/store.rs`).

Caveats:

- **A periodic or on-demand snapshot goes to the local data directory.** Getting
  a copy off the machine is a separate operation against a registered
  repository, which may be a filesystem or S3 — see
  [Backup and restore](#backup-and-restore).
- `--snapshot-retain` (default 3) bounds how many are kept **by wagond**. The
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
`/readyz` turn true. A shard this node leads but held as another node's copy is
not in this node's log, so it starts from what the copy holds, and a snapshot of
it is taken before it accepts a write. Restore-and-replay can take minutes, which is why the
Kubernetes probes are wired the way they are.

---

## Sharding and distribution

### Shards inside one process

An index declares `shards` and a `routing_field` and becomes that many Tantivy
indices under one name, with each document placed by hashing its routing key.
Neither is tuning: both are part of the on-disk layout, because they decide
where every document lives, so changing either means reindexing. `shards: 1`,
the default, is the unsharded engine byte for byte.

A search carrying `?routing=` goes to the one shard that can hold its answers
and is an ordinary single-index search in every respect — it costs what an
unsharded search costs and does everything an unsharded search does. A search
without one asks every shard and merges.

[docs/sharding.md](docs/sharding.md) has the measurements and the reasoning,
including why routing is the mode worth having.

### Shards across machines

An index's `shard_nodes` names the node that holds each shard, and each node is
started with its own `--node-id` and a `--peer id=url` for every other. A node
opens the shards named for it and nothing else: the other shards' directories
are never created on it, so it never holds data another node owns.

Placement lives in the schema rather than in each node's configuration, so
every node reads the same answer. Nodes configured separately could disagree
about where a document belongs, and there is no protocol here for noticing
that they do.

A request can go to any node. One that carries a routing key for a shard this
node does not hold is sent on to the node that does and the answer returned
unchanged, so a client needs a routing key rather than the placement.
Forwarding is one hop: a forwarded request carries the name of the node that
sent it, and a node that receives one answers or refuses rather than passing
it on, so two nodes reading different placements fail saying exactly that
instead of bouncing the request between them.

A bulk request is sorted by node and each node's share sent in one request,
all of them in flight together. Each share is its own run and so its own
atomic unit, which means such a request can half-succeed; the per-item results
say which parts did, and there is no cross-node rollback. A node that cannot
be reached fails its own operations and nobody else's.

### Scatter-gather, and global IDF

A search with no routing key, on an index whose shards are not all on the node
asked, is answered by asking every node and merging
(`scatter`, `crates/wagon-api/src/routes/read.rs`). By default that is two round
trips rather than one: the first asks every node for the document frequencies
of the query's terms, those are summed, and the second hands every node the
same totals to score against (`crates/wagon-core/src/stats.rs`). Without it each
node scores against the fraction of the corpus it happens to hold, and merging
those scores orders the results wrongly — not subtly, either: a term that is
common overall but rare on one node drags that node's documents to the top of
every page, and the shape of the error depends on how documents landed.

Two query parameters on `POST /v1/indices/{index}/_search` control it:

| Parameter | Default | Meaning |
|---|---|---|
| `search_type` | `dfs_query_then_fetch` | The default collects the cluster's term statistics first, so scores from different nodes can be compared. `query_then_fetch` skips that round trip and lets each node score against what it holds — Elasticsearch's default, and wrong in the way above. Any other value is a 400 that says so. |
| `allow_partial_search_results` | `false` | Whether to answer from the nodes that replied when one did not. **Elasticsearch defaults this to true; Wagon defaults it to false.** A search quietly missing a node's documents is a 200 carrying a plausible wrong answer that the caller cannot tell from a right one. When it is set and a shard could not be read, the response is marked `timed_out: true`. |

Caveats:

- **Terms a query cannot name up front are not collected.** A `fuzzy`,
  `regexp`, `prefix` or `wildcard` query finds its terms by walking each
  segment's dictionary while it runs, so there is nothing to ask for in the
  first round trip and those terms fall back to each node's own statistics —
  which is what Elasticsearch does for every term.
- **Both routes scatter.** The Elasticsearch-compatible `_search` takes the same
  path as the native one and reads the same two parameters.
- **Aggregations, a sorted page and `_count` are merged exactly.** Each node
  sends its aggregations before they are cut to `size`, so the merge has every
  bucket. That is more on the wire than an approximate answer would be:
  proportional to the distinct values of the field, per node.
- **Collapse, cursors and scroll still need one shard**, whether the shards are
  on one machine or several, and refuse with an error saying to pass `routing`.
  A collapse can return one group twice, and a cursor describes a position in
  one reader. `search_after` pages deeply across shards.
- **Index statistics, `delete_by_query` and a get by id under a routing field
  still need every shard on the node asked**, and refuse otherwise naming the
  node to ask. "Not found" and "not here" are different answers.

### Replication

A shard can name several nodes — `"shard_nodes": [["a", "b"], ["b", "a"]]` —
and the first of each list leads the shard while the rest hold copies. Every
shard must have the same number of copies and no node may appear twice in one
shard; an index that breaks either is refused at creation rather than
half-placed. The older one-node-per-shard form still works and means one copy.

What a copy promises (`crates/wagon-api/src/replicate.rs`,
[docs/replication.md](docs/replication.md)):

- **An acknowledged write is on every copy that was reachable.** The leader
  ships the write to the others before answering the client, so losing it
  immediately afterwards does not lose the write.
- **Reads go to the leader while it answers**, and fail over to a copy when it
  does not. Wagon does not spread reads over copies by preference: a copy is a
  moment behind, and reading from one would let a search miss a write that had
  already been acknowledged.
- **A write goes to the leader wherever it is sent.** A node holding only a
  copy forwards it rather than applying it, because two nodes applying their
  own writes to one shard would give the copies different histories.
- **`refresh=true` means visible on every copy.** A copy that held the document
  but had not committed it answers a failover search exactly as though the
  write had never arrived.

The protocol is not "here is the write" but "here is the log from where you
are", and the copy answers with the offset it wants next. That one shape covers
the steady state, a copy that missed a push while unreachable, and a copy that
has just restarted. Where the leader's log no longer goes back far enough, or
the copy is of an earlier history of the shard, the leader sends the whole
shard instead.

Caveats:

- **There is no automatic promotion.** If the node leading a shard goes away,
  searches keep working from the copies and writes to that shard are refused
  until an operator changes the placement. A copy that started taking writes
  because it could not reach the leader would be a second leader, and the two
  would diverge; choosing between them safely needs agreement among a majority,
  and Wagon has no component that provides one.
- A copy more than 4,096 events behind is not caught up by one write — an
  unrelated client must not wait for a backlog. The rest is sent in the
  background, and reads keep going to the leader. With credentials on, that
  starts with the next write to the index rather than on its own.
- A node that was replaced while it was down steps down when it comes back and
  can reach the others. If it cannot reach them it takes writes, and they are
  dropped once it can.
- A copy that cannot be reached is logged and skipped. The write is already
  durable on the leader, and failing it would throw away work the client has
  been told nothing about.
- Each copy multiplies the write work and the disk, and a write waits for the
  slowest reachable copy. Searches do not get faster with more copies.

---

## Security

Off by default, and loudly. With no credentials file Wagon authenticates nobody
and permits everything, which is what a laptop and the test suite want; that
mode announces itself at startup, because the failure it invites — a port open
to a network nobody meant to expose — is otherwise silent.

### Authentication

`crates/wagon-auth/`. One JSON credentials file, named by `--auth-file`, holds
users, API keys and roles. It is read at startup and nothing in the server
writes it: a server that can rewrite its own credentials is a server whose
credentials an attacker can rewrite.

| Credential | Presented as | Stored as |
|---|---|---|
| user password | HTTP basic | argon2id |
| API key | `Authorization: ApiKey base64(id:secret)` | SHA-256 of the secret, base64 |

The two are hashed differently on purpose. A password is chosen by a person, so
an attacker holding the file can guess at it and the cost per guess is the
defence. An API key is 256 bits from the operating system's CSPRNG, so there is
no guessing attack to slow down, and argon2 there would buy nothing while
putting a ceiling of a few hundred requests a second on the whole server. Both
comparisons are constant-time.

Caveats:

- **Loading is strict.** A role named by a user but not defined, a password
  hash that does not parse, an empty name: each stops the server from starting
  rather than being skipped, because the alternative is a server running a
  policy nobody wrote.
- A verified password is cached for 60 seconds, which is also how long a
  password removed from the file keeps working.
- Concurrent argon2 verifications are capped, and over the cap the answer is
  429. argon2 is slow on purpose, which makes a flood of distinct wrong
  passwords an efficient way to use every core; the cache cannot help there
  because no guess repeats.
- An API key may carry `expires_at`; absent means it never expires.
- `--anonymous-role` grants a named role to requests that present nothing, for
  a dashboard that cannot hold a secret. Without it, an unauthenticated request
  is refused. It needs `--auth-file`, and saying otherwise is refused at
  startup rather than reading as a restriction and imposing none.
- **`/healthz` and `/readyz` answer without credentials either way.** Kubernetes
  cannot present any, and a probe that 401s takes the pod down. Neither reveals
  anything about documents. `/metrics` is not in that set; it needs `monitor`.

### Authorization

The shape is Elasticsearch's, because people arrive knowing it: a role grants
cluster privileges and index privileges over name patterns, and an identity
holds roles. What is deliberately not Elasticsearch's is the default — nothing
is permitted unless some role permits it, and a request whose required
privilege cannot be worked out is refused rather than waved through.

| Index privilege | Covers |
|---|---|
| `read` | search, count, get, mget, explain, analyze |
| `write` | index, update, delete, bulk, refresh, counters |
| `manage` | create, delete or reshape an index, alias changes |
| `all` | every index privilege, including ones added later |

| Cluster privilege | Covers |
|---|---|
| `monitor` | health, metrics, readiness, listing indices, and listing the named query templates at `GET /v1/q` |
| `manage` | snapshots, repositories, role changes, log level, *index* templates — and `monitor` |
| `all` | both |

The two kinds of template are not the same grant, and the names are close
enough to be worth saying twice. A **named query template** (`/v1/q`) is a
stored query someone runs; listing them is `monitor`, and registering or
deleting one is `manage`. An **index template** (`/_index_template`) decides
the shape of every index yet to be created, so every method on it — `GET`
included — is `manage`.

Checks happen in one middleware in front of every route
(`crates/wagon-api/src/guard.rs`), not in each handler, because a handler that
forgets to check is a hole and there is no way to forget a layer that wraps the
router. The privilege a request needs is derived from its method and path in
one place (`crates/wagon-auth/src/request.rs`); a test reads the router's source
and asserts every registered path reaches an arm there, so adding a route and
forgetting the permissions fails the build rather than the audit.

Caveats:

- **`write` does not imply `read`.** A pipeline that only ships documents
  should not be able to read the index back, and saying so costs one more grant
  in the file.
- **A request that may touch indices its path does not name needs a grant over
  every index.** `/_search` with no index, and `/_bulk` and `/_msearch` whose
  lines each name their own, cannot have their index set worked out from the
  path. Narrowing
  them by reading the body and filtering results is a much larger feature;
  refusing is the answer that cannot leak a document.
- **An index named in the body is checked too, not just the one in the path.**
  On `/{index}/_bulk` and `/{index}/_msearch` the path index is only a
  default: an action line or a search header may name another, and the grant
  the guard checked was for the path. Each index a body actually names is
  checked before it is touched -- including by the dynamic-mapping pass, which
  runs first and would otherwise declare fields on an index the caller may not
  write. In a bulk the refusal is that item's 403 rather than the request's,
  because the lines before it have already been applied. Before Wagon 1.0.1
  this was not checked, and a grant to write one index wrote to any of them.
- A path this build does not serve is a 404 rather than a 403, so a prober
  cannot read "forbidden" as "that route exists".
- There is **no document-level or field-level security** and no OIDC. The
  granularity stops at the index. mTLS is available (`--tls-client-ca`) but
  gates the connection rather than naming a caller: a certificate does not
  map to an identity.

### TLS

`--tls-cert` and `--tls-key` make wagond serve HTTPS itself
(`crates/wagon-server/src/tls.rs`). Plain HTTP is still the default, because a
laptop and a test suite want it and because inside a service mesh the sidecar
already does this job; the flags are for a node reachable across a network you
do not control, and for the traffic between nodes. Giving one flag without the
other is refused at startup, as is a certificate or key that cannot be read or
parsed — a server that boots and then fails every connection is harder to
diagnose than one that refuses to boot and says why.

The rustls crypto provider is chosen explicitly, and it is `aws-lc-rs`: rustls
has deprecated `ring` for having no post-quantum algorithms, and `aws-lc-rs`
offers the X25519MLKEM768 hybrid key exchange, which is what matters for
traffic recorded today and decrypted later.

There is no client-certificate verification: TLS here protects the connection,
and who is calling is still the credentials file's question.

TLS covers the HTTP listener only. The optional socket transport
(`--socket-addr`) has none, so credentials sent to it cross the wire in the
clear unless something else encrypts the path. Everything else about that
transport goes through this same guard -- it is the same router behind it --
but on an untrusted network it needs a tunnel, and the simpler answer is to
leave it off and use HTTPS. [docs/socket-protocol.md](docs/socket-protocol.md).

### Query cost limits

A query can be perfectly valid and still be a denial of service, and a deadline
does not help: it ends the request after the memory has already been taken. So
the shape of a request is checked before any of it runs
(`crates/wagon-core/src/limits.rs`).

| Limit | Default | What it bounds |
|---|---:|---|
| `max_size` | 10,000 | hits returned in one response |
| `max_from` | 10,000 | how far `from` may skip; deep paging collects the whole prefix to discard it |
| `max_clauses` | 1,024 | leaf clauses in the whole query tree |
| `max_depth` | 20 | how deeply queries may nest |
| `max_terms` | 65,536 | values in one `terms` query |
| `max_agg_buckets` | 65,536 | buckets one set of aggregations may produce |
| `max_inner_hits` | 100 | documents per collapsed group |
| `max_pattern_len` | 1,000 | characters in a `regexp` or `wildcard` pattern |
| `max_sort_keys` | 16 | sort keys, each another column read per candidate |

1,024 clauses and 65,536 buckets are Lucene's and Elasticsearch's numbers,
chosen so that a caller porting a working query does not discover a lower
ceiling here. `--max-search-size`, `--max-clauses` and `--max-agg-buckets` move
the three worth moving from the command line; `--no-cost-limits` removes all of
them, for a single-tenant deployment that would rather have the query than the
ceiling. The walk over the query is iterative rather than recursive, because a
recursive walk would overflow the stack while measuring how deeply nested the
query is.

### Rate limiting

A token bucket per caller (`crates/wagon-api/src/ratelimit.rs`), off unless
`--rate-limit-rps` is set. Tokens refill at a steady rate and a request spends
one; `--rate-limit-burst` is what accumulates while a caller is quiet, so a
client that is idle and then sends twenty at once is not punished for the shape
of its traffic, only for its average. The default burst is one second's worth.

The caller is the authenticated user or API key, not the address: behind a load
balancer every request arrives from one address, and a per-address bucket would
be one bucket for everybody. With no credentials file there are no identities
and the address is used. The map of buckets is capped at 65,536 so that a flood
from many keys cannot grow it without end.

A 429 carries `Retry-After`, read out of the refused caller's own bucket rather
than written down as a constant, so the header cannot say one thing while the
limiter does another. It is in whole seconds and rounds up, because a client
that honours it exactly must not come back to a second refusal. With
`--rate-limit-rps` a whole number of requests a second, one token is never more
than a second away, so today the answer is always `1` — the point of deriving
it is that it stays true if the refill ever changes.

There is no per-index and no global limit, and nothing weighs an expensive
request more heavily than a cheap one. The cost limits above are the other half
of that: this bounds how many requests a caller may send, they bound what one
request may do.

---

## Operations and deployment

### wagond

One binary, configured by flags that each have a matching `WAGON_*` environment
variable (the flag wins). The full list is in `crates/wagon-server/src/config.rs`,
and [docs/deployment.md](docs/deployment.md#configuration) documents every one of
them. These are the ones whose behaviour is easiest to get wrong:

| Flag | Env | Default | What it is |
|---|---|---|---|
| `--engine` | `WAGON_ENGINE` | `tantivy` | `mem` selects the in-memory reference engine. It exists so the HTTP contract can be tested against two implementations; it is not a deployment option. |
| `--snapshot-retain` | `WAGON_SNAPSHOT_RETAIN` | `3` | snapshots kept per index |
| `--search-threads` | `WAGON_SEARCH_THREADS` | `1` | threads one search may spread its segments across. `1` gives each query one core and lets throughput come from answering many at once; a higher number cuts one query's latency at the cost of cores other queries would have used, and `0` means one per available core. Left at `1` by default, and by the benchmarks, because the engines Wagon is measured against answer one shard on one thread. |
| `--cursor-secret` | `WAGON_CURSOR_SECRET` | unset | key cursors are signed with. Unset means a process-local key, so a restart invalidates outstanding cursors. Nodes serving one index must share it. |
| `--seed-index` | `WAGON_SEED_INDEX` | unset | which index a bare-array seed file loads into |
| `--node-id` | `WAGON_NODE_ID` | the hostname | this node's name: which shards of a distributed index it holds, and the tiebreak between two nodes promoted at the same log offset |
| `--peer` | `WAGON_PEERS` | none | `--peer b=http://10.0.0.2:9200`, repeatable. Every node a distributed index names must be here, and that is checked when the index opens rather than at the first request that needs it |
| `--auth-file` | `WAGON_AUTH_FILE` | unset | users, API keys and roles. Unset authenticates nobody and permits everything. SIGHUP re-reads it |
| `--audit-log` | `WAGON_AUDIT_LOG` | unset | one JSON line per authorization decision, to this file or to stdout with `-`. Needs `--auth-file` |
| `--tls-client-ca` | `WAGON_TLS_CLIENT_CA` | unset | PEM bundle of the authorities allowed to issue client certificates. Turns on mTLS; needs `--tls-cert` |
| `--tls-client-auth` | `WAGON_TLS_CLIENT_AUTH` | `required` | `required` or `optional`, once `--tls-client-ca` is set |
| `--no-cost-limits` | `WAGON_NO_COST_LIMITS` | `false` | removes every per-request cost limit |
| `--dashboard` | `WAGON_DASHBOARD` | `true` | serve the web dashboard at `/`. The API is unaffected either way |

| Endpoint | Means |
|---|---|
| `/healthz` | the process is up — liveness probe, container `HEALTHCHECK` |
| `/readyz` | snapshot restored, log replayed, serving — readiness and startup probes |
| `/metrics` | Prometheus text format |
| `/openapi.yaml` | the hand-authored spec, served by the binary |

**Never put a liveness probe on `/readyz`.** A replica still replaying is alive and
deliberately not ready; restarting it restarts the replay, which fails the probe
again. That is a crash loop you built yourself.

Metrics (`crates/wagon-api/src/obs.rs`): `wagon_http_requests_total`,
`wagon_http_request_duration_seconds` (labelled by matched route, so cardinality
stays bounded), `wagon_writes_total`, `wagon_searches_total`,
`wagon_search_duration_seconds`, `wagon_search_timeouts_total`.

### wagonctl

A CLI over the same API: index lifecycle, document operations, bulk apply, search,
count, analyze, named-query management, health, snapshot, and `migrate` for
translating an OpenSearch mapping (`crates/wagon-cli/src/main.rs`). Schemas and
search bodies are checked locally before the round trip.

It does **not** cover everything the API does. There is no subcommand for
repositories, for restoring a backup, for roles or for credentials: those are
HTTP calls, except for the two credential helpers, which are subcommands of the
server rather than the client — `wagond hash-password` and
`wagond generate-api-key` (`crates/wagon-server/src/credtool.rs`). Both read the
password from standard input and never from an argument, because an argument is
visible in `ps` to every user on the machine and lands in the shell history.

### Docker

Two-stage build on a pinned `rust:1.100-bookworm` builder and a
`debian:bookworm-slim` runtime carrying `wagond`, `wagonctl`, `ca-certificates` and
`curl`. Runs as uid/gid 65532, `VOLUME /var/lib/wagon`, `EXPOSE 8080`, `HEALTHCHECK`
on `/healthz`. `docker compose up` starts one node seeded with the demo corpus in
`deploy/seed/demo.json` (two indices, seventeen documents, deliberately
multilingual). **The seed is re-applied on every boot** — indices that exist are
left alone, but documents and counter ops are re-applied, bumping versions and
appending to the WAL. It is for demos and schema bootstrapping, not for loading
real data.

### Helm

`deploy/helm/wagon`. A StatefulSet with `volumeClaimTemplates`, a ClusterIP Service
(round-robin is correct for the shape the chart renders, where every ready
replica holds everything; it is also fine for an index spread across nodes,
because any node forwards a routed request and coordinates a scattered one),
a headless Service
with `publishNotReadyAddresses: true`, a ConfigMap, a ServiceAccount with no token
mounted, an optional ServiceMonitor, an HPA that is off by default, and a
PodDisruptionBudget **only when replicas > 1** — at one replica a `minAvailable: 1`
PDB makes every node drain hang forever.

Security posture: non-root, read-only root filesystem, all capabilities dropped,
`seccompProfile: RuntimeDefault`, no privilege escalation. The chart ships **no
Ingress template**, on purpose.

### Kubernetes operator

`operator/`, a separate cargo project with its own lockfile. It watches
`WagonCluster` (group `wagon.sh`, `v1alpha1`) and reconciles each into a ConfigMap, a
ServiceAccount, two Services and a StatefulSet, by server-side apply. It models
none of the engine's shards, placement or leadership, so reconciliation is:
render, apply, read the StatefulSet status, write `status` back. The conditions it
writes are `Available`, `Progressing` and `ReplicationConfigured` — the last of
these False with the reason when `spec.replication` cannot work, and True with a
description of what replication does and does not promise when it can. See
[Not implemented](#not-implemented) for the long list of what it does not do.

### Backup and restore

A **repository** is where backups live, registered in OpenSearch's shape so that
an operator who has run OpenSearch already knows these calls
(`crates/wagon-api/src/routes/repositories.rs`). Two kinds: `fs`, which needs
`settings.location`, and `s3`, which needs `settings.bucket` and optionally
`base_path`.

| Call | What it does |
|---|---|
| `PUT /v1/_snapshot/{repo}` | register a repository. It is checked before it is written, so a repository in the registry is one that worked at least once |
| `GET /v1/_snapshot`, `GET /v1/_snapshot/{repo}` | list them, or one |
| `DELETE /v1/_snapshot/{repo}` | forget it. The backups in it are left alone |
| `PUT /v1/_snapshot/{repo}/{name}` | back every index up into it |
| `GET /v1/_snapshot/{repo}/{name}` | describe that one backup — which indices it holds — or every backup when `{name}` is `_all`. It ignored `{name}` and listed the whole repository whatever was asked for until 1.0, so a client had no way to ask about one backup; `_all` is reserved as a backup name for the same reason |
| `DELETE /v1/_snapshot/{repo}/{name}` | delete a backup |
| `POST /v1/_snapshot/{repo}/{name}/_restore` | restore, optionally naming `indices` |

Both a backup and a restore span the cluster in one call. A node can only back
up the shards it holds, so the node asked passes the request to every peer —
one hop, as for a search — and a node asked by a peer handles its own shards
and stops. A backup that could not reach a node fails the whole call, because a
backup quietly missing a shard is discovered when it is restored, which is the
worst moment to discover it.

Caveats:

- **A restore will not restore over an index that already exists**, and says
  so. Replacing the files an index is serving from means quiescing it, swapping
  them and reopening it, and getting that wrong costs data rather than uptime.
  Creating an index is a problem every boot has already solved. So replacing one
  is two steps: restore under another name and move the alias, or delete and
  restore. Both are things an operator can see the state of at each point.
- **There is no `wagonctl restore`.** Restoring is the HTTP call above.
- **S3 credentials are not accepted in the repository body.** They come from the
  environment, the way every other AWS client reads them, because the registry
  is a plain file in the data directory and `GET /v1/_snapshot` hands its
  contents to anyone permitted to read it.
- **A repository's `retain` is refused, not recorded.** Nothing prunes old
  backups in a repository, and `PUT /v1/_snapshot/{repo}` says so rather than
  accepting a setting it will not honour. `--snapshot-retain` bounds only the
  local snapshots inside the data directory.
- Backing up the volume still works and is still worth doing — a CSI
  `VolumeSnapshot`, or `kubectl exec … tar`. A crash-consistent volume snapshot
  is fine: the data directory is exactly what wagond recovers from after an
  unclean stop, and recovery is the normal path.
- Alert on **snapshot age** either way. If snapshotting silently stops, every
  restore replays more log than the last, and you find out on the worst day.

---

## API surface

Hand-authored OpenAPI at `crates/wagon-api/openapi.yaml`, served at
`GET /openapi.yaml`. Routes are wired in `crates/wagon-api/src/routes/mod.rs`.

Everything below is reachable over HTTP, which is the default and is always
on. It is also reachable, unchanged, over the optional socket transport
(`--socket-addr`, off unless set): a frame carries the method, path, headers
and body of one of these requests and is turned into exactly that request
before the same router answers it, so there is no second list of routes and
no second set of semantics. Frame format and limits:
[docs/socket-protocol.md](docs/socket-protocol.md); the transport is
`crates/wagon-api/src/socket/`.

| Method | Path | Notes |
|---|---|---|
| `GET` | `/v1` | name, Wagon version, API generation; unauthenticated |
| `GET` | `/v1/indices` | list index names |
| `PUT` | `/v1/indices/{index}` | create from a schema; identical re-send is 200, different is 409 |
| `GET` | `/v1/indices/{index}` | schema and stats |
| `DELETE` | `/v1/indices/{index}` | index and everything in it |
| `POST` | `/v1/indices/{index}/_doc` | index a document; `?if_version=` for CAS |
| `POST` | `/v1/indices/{index}/_update` | field-level update, optional upsert |
| `POST` | `/v1/indices/{index}/_counters` | in-place counter ops; `created` the first time a document is counted, `updated` after |
| `GET` | `/v1/indices/{index}/_counters/{id}` | read a document's counters back |
| `GET` | `/v1/indices/{index}/_doc/{id}` | doc-store read, immediately consistent |
| `DELETE` | `/v1/indices/{index}/_doc/{id}` | — |
| `POST` | `/v1/indices/{index}/_bulk` | newline-delimited `WriteOp` objects |
| `POST` | `/v1/indices/{index}/_refresh` | commit now |
| `POST` | `/v1/indices/{index}/_search` | — |
| `POST` | `/v1/indices/{index}/_count` | — |
| `POST` | `/v1/indices/{index}/_analyze` | inspect the analyzer pipeline |
| `POST` | `/v1/indices/{index}/_suggest` | spelling suggestions, word by word |
| `POST` | `/v1/indices/{index}/_explain` | why a document scored what it did |
| `POST` | `/v1/indices/{index}/_mget` | doc-store multi-get |
| `GET` | `/v1/q` | list templates |
| `PUT` | `/v1/q/{name}` | register a template |
| `GET` | `/v1/q/{name}?p=…` | run it |
| `DELETE` | `/v1/q/{name}` | — |
| `POST` | `/v1/_snapshot` | snapshot now, into the local data directory |
| `GET` | `/v1/_snapshot` | registered repositories |
| `PUT`, `GET`, `DELETE` | `/v1/_snapshot/{repo}` | register, read, forget a repository |
| `PUT`, `GET`, `DELETE` | `/v1/_snapshot/{repo}/{name}` | back up, describe, delete one backup; `GET …/_all` lists the repository |
| `POST` | `/v1/_snapshot/{repo}/{name}/_restore` | restore; refuses over an index that exists |
| `GET`, `PUT` | `/v1/_cluster/role` | read or change leader/follower, fenced by epoch |
| `GET`, `PUT` | `/v1/_logging` | read or change the log filter at runtime |
| `GET` | `/healthz`, `/readyz`, `/metrics`, `/openapi.yaml` | — |

Some internal routes exist for one node to ask another and are not part of the
API anyone should call: `/_internal/{index}/_term_stats`,
`/_internal/{index}/_shard_search` and `/_internal/{index}/_suggest` during a
search that spans nodes, `/_internal/{index}/_replicate` and
`/_internal/{index}/_copy/...` for a leader handing its writes, or a whole
shard, to the other copies, and `/_internal/{index}/_fields` for adding fields
where the index is led. The index is in the path so that the ordinary authorization check
applies to them too.

A request body can be up to 100 MB. A larger one is refused with a 413.

There is also an Elasticsearch-compatible surface at the root —
`/{index}/_search`, `/{index}/_bulk`, `/{index}/_doc/{id}`, `/{index}/_mget`,
`/{index}/_mapping`, `/{index}/_delete_by_query`, `/_aliases`,
`/_index_template/{name}`, `/{index}/_rollover`, `/_cluster/health`,
`/_msearch`, `/_reindex`, `/_search/scroll` and their kin. It is a translation layer over the same engine,
not a second implementation, and [docs/opensearch.md](docs/opensearch.md) says
where it differs.

### Suggestions

`POST /v1/indices/{index}/_suggest`, or `suggest` with a `term` suggester in an
Elasticsearch search body, answers "did you mean": for each word of a text, the
terms of a field within one or two edits of it, and how many documents hold
each. A word the index holds is not corrected unless `mode` says to.

- Frequencies are added up over every node before anything is chosen, so a word
  only one node holds is not reported as a mistake.
- Suggestions are terms as the field was indexed. On a stemmed field they are
  stems, so point a suggester at a `standard` field.
- A deleted document counts until its segment merges, as it does in scoring.
- `phrase` and `completion` suggesters are refused by name. For completion, map
  the field as `search_as_you_type`.

### Reindex

`POST /_reindex` copies every document matching a query from one index into
another, synchronously:

```json
{"source": {"index": "old", "query": {"range": {"views": {"gte": 100}}}},
 "dest":   {"index": "new"}}
```

It reads through a scroll, so the copy is of the source as it was when the
reindex began. Writes arriving afterwards are not in it: this is a copy, not
a sync, which is the same guarantee and the same consequence as Elasticsearch's.

What is not here is refused by name rather than ignored, because a reindex
whose `script` was silently dropped produces a copy that looks right and is
not: `script`, `max_docs`, `conflicts`, `source.remote`, a list of source
indices, `dest.op_type`, `dest.version_type`, `dest.pipeline`,
`dest.routing`, and `wait_for_completion=false` — that last needs a task to
report progress against, and there is no task API.

Both indices are named in the body, so neither is the one the authorization
guard checked. The route needs a grant over every index to reach at all, and
then the source is checked for `read` and the destination for `write`:
a caller who may write anywhere but not read an index must not be able to
copy it somewhere they can read.

A document that will not write does not stop the copy, but it is listed in
`failures` with its id. A reindex that reported success over a document it
lost is how a migration loses data quietly.

### Index templates and rollover

Only on the Elasticsearch-compatible surface; there is no `/v1` equivalent.

`PUT|GET|DELETE /_index_template/{name}` and `GET /_index_template` register
what an index matching a pattern should be — shard count, mappings, aliases —
before one exists. The highest `priority` matching an index wins; a tie is
broken by name, the one that sorts first winning. Patterns take `*` and nothing
else. Templates are persisted to `<data-dir>/index_templates.json`.

A template is consulted by `PUT /{index}` when the body declares no `mappings`,
and by a write to an index that does not exist, which then creates it. The two
are not merged: a body with mappings is used as sent. A write to an index *no*
template governs is still `index_not_found_exception` — Wagon does not invent a
schema from whichever document arrived first. The template beats dynamic
mapping for the fields it names, and dynamic mapping still covers the rest.

`POST /{alias}/_rollover[/{new_index}]` resolves an alias to its write index,
evaluates `max_docs`, `max_age` and `max_size`, and if any is met creates the
next index and moves the alias's writes onto it in one atomic alias change. The
response carries `old_index`, `new_index`, `rolled_over`, `dry_run` and each
condition's result. `?dry_run=true` reports without changing anything.

The subset, stated plainly:

- `max_size` is the bytes under `<data-dir>/indices/{index}`, summed at the
  moment of the call — the whole index, not one shard.
  `max_primary_shard_size` and `max_primary_shard_docs` are refused by name
  rather than approximated by it.
- `max_age` is measured from the creation timestamp the filesystem recorded for
  the index directory.
- A measurement that cannot be taken makes its condition **false**, never true.
  An in-memory engine has no directory, and not every filesystem records a
  creation time.
- Rollover needs the write index's shards to be on the node taking the call.
  Measuring one reads its statistics, which no single node reports for an index
  spread across machines. The refusal names the shards it cannot see.
- A template may be `composed_of` component templates
  (`PUT|GET|DELETE /_component_template/{name}`), merged when an index is made:
  in the order listed, the template's own part last, and a field defined twice
  taken whole from the later one. A part that does not exist, that would break a
  template using it, or that is deleted while one still does, is refused.

`PUT /{index}`, an index born from a template, and the index a rollover starts
all go through the same path as `PUT /v1/indices/{index}`: the schema is sent to
every node its placement names, carrying the caller's credentials, before the
index is created locally, and the whole call fails if a named node cannot be
reached or refuses it. Placement and routing reach the Elasticsearch surface
under a `wagon` object — `shard_nodes`, `routing_field` and `id_field`, at the
top level of a create body or under `template` in an index template — because an
Elasticsearch mapping has nowhere to say which machine holds a shard.

An alias over several indices now has one write index, marked with
`"is_write_index": true` on its `add` in `POST /_aliases` or by a rollover.
Reads still fan out over every index the alias names. The on-disk format is the
same `aliases.json` with one more key, absent from files written before this
existed and defaulting to no mark, so an alias over a single index means what it
always did.

Errors are always `{"error": {"type": "...", "message": "..."}}`, with the status
from `WagonError::status_code()`: 404 for not-found, 409 for version conflict and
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
`crates/wagon-api/src/tantivy_engine/mod.rs:554`); `Wal::append_batch` and
`Writer::apply_batch` exist but are used only on the replay path. So `_bulk` saves
HTTP round trips and nothing else — in particular it does not amortise `fsync`
across the batch under `--wal-sync always`. There is no concurrency within a batch
and no partial-batch rollback.

`delete_by_query` has no native route of its own, but it is a `WriteOp`, so it can
be sent as a `_bulk` line (`{"op":"delete_by_query","query":{...}}`); the
Elasticsearch-compatible surface does have `POST /{index}/_delete_by_query`, which
goes the same way. Two things it does not see, deliberately: **counters** (`counter(...)` evaluates to null, because a
counter-dependent delete would not be reproducible on replay) and **request
params** (there is no request behind a replayed event). It forces a commit first,
so it is a retention operation, not a hot path.

---

## Not implemented

Being specific, because "early" on its own is useless. Each item below is a thing
the documentation or the trait surface implies exists and which does not.

### How a schema and a write each reach a second machine

Creating an index now reaches every node its placement names, through both
the native route and the Elasticsearch-compatible `PUT /{index}`, and the
whole call fails if one of those nodes is unreachable or refuses -- so an
index is never half-created across a cluster. `PUT /v1/indices/{index}/_schema`
carries a later placement change the same way, and promotion uses it.

For the writes themselves there are two mechanisms. `EventSource` has a
Kafka/Redpanda implementation
(`crates/wagon-ingest/src/kafka.rs`), exercised in CI against a real broker, so
replicas replaying one shared partition stay in step; and a shard's leader
ships its writes to the nodes holding the other copies
(`crates/wagon-api/src/replicate.rs`). Roles change at runtime through
`PUT /v1/_cluster/role`, fenced by epoch.

This paragraph used to say that `PUT /v1/indices/{index}` was not forwarded to
peers and that an index had to be created by hand on every node. That is no
longer true, and it contradicted the paragraph above it: every route that
creates an index — the native one, the Elasticsearch-compatible `PUT
/{index}`, an index born from a template, and the one a rollover starts —
goes through `create_index_everywhere` in `crates/wagon-api/src/routes/mod.rs`,
which tells every node the placement names *before* creating locally, and
fails the whole call naming the node it could not reach rather than leaving
an index half-created.

What is still true, and is the part to plan around: creating an index is **not
an event on the write log**. The schema is a file each node reads at boot, so
propagation happens once, at the moment of the call, to the nodes named then.
A node that is unreachable makes the call fail rather than silently falling
behind — but there is no catch-up. A node restored from a backup older than
the index, or one brought into a placement by editing a schema file directly
rather than through the API, will not learn about it on its own. Nodes outside
the placement do not learn about it either, which is correct: they hold none
of it.

Automatic failover is also absent: promotion is safe and fenced, but nothing
decides *when* to promote. That is an operator action or an API call. For a
shard with copies, the same applies in a different shape: reads fail over on
their own, and writes to the shard the lost node led are refused until an
operator changes the placement.

### Nothing *decides* to move a shard

This section used to say that nothing moves a shard at all, that nothing
drains a departing node, and that growing a cluster is a reindex. That was
true once and has not been for some time: a shard moves, with its data, and
`crates/wagon-api/tests/relocation.rs` holds eleven tests over real nodes that
say so.

```
POST /v1/indices/{index}/_schema
{"op": "relocate", "shard": 1, "from": "node-a", "to": "node-b"}
```

The copy is the part worth trusting, so it is the part that is tested: a
query is served correctly throughout the move; writes to the moving shard are
refused by name rather than lost; a move interrupted partway leaves no half
shard; every node learns the new placement, and the response names any node
it could not tell; and a move that cannot work is refused before a byte is
copied. Draining a node works the same way — its last shard leaves and the
node lets the index go rather than keeping a placement it cannot open.

What is genuinely absent is the **decision**. Nothing watches a cluster and
rebalances it: no node-added trigger, no disk-usage watermark, no automatic
drain when a node goes away. Each move is one operator call, or one call from
whatever controller you put in front of it. That is a smaller gap than it
sounds for a planned change and a real one for an unplanned failure, where
OpenSearch would have started reallocating on its own.

Two things relocation does not do. It moves a shard; it does not **split**
one, so changing `number_of_shards` is still a reindex. And it moves one
shard per call, so draining a node is a call per shard rather than one
command.

### Restore over a live index

`POST /v1/_snapshot/{repo}/{name}/_restore` restores against a running node and
spans the cluster in one call — see
[Backup and restore](#backup-and-restore). What it will not do is restore *over*
an index that already exists: it refuses and says to delete the index first, or
to restore under another name and move the alias. Swapping the files an index
is serving from means quiescing it, swapping them and reopening it, and getting
that wrong costs data rather than uptime.

So there is no in-place "roll this index back to last night" in one call. The
two-step version is available and an operator can see the state at each point,
which is the trade being made.

### Security: what is there and what is not

Authentication, authorization, TLS, query cost limits and rate limiting all
ship, and [Security](#security) describes each. What is still absent:

- **No document-level or field-level security.** A role grants or refuses a
  whole index. Filtering a result set by who asked is a much larger feature.
- **A client certificate is not an identity, and there is no OIDC.**
  `--tls-client-ca` makes the handshake refuse a client whose certificate no
  authority in the bundle signed, and `--tls-client-auth optional` relaxes
  that while a fleet is rolled over. Who is calling is still the credentials
  file's question, and the file holds passwords and API keys only.
- **Nothing narrows a request whose indices the path does not name.** `/_search`
  with no index and `/_bulk` whose lines name their own are permitted only by a
  grant over every index, rather than being filtered down to what the caller
  may see.
- **The credentials file is not watched.** SIGHUP re-reads it, validates it
  whole and swaps it in atomically, emptying the verification cache so a
  changed password or a withdrawn role takes effect at once; a file that does
  not parse leaves the running credentials untouched and logs at `error`. But
  nothing notices a change on its own, so a rotated Kubernetes Secret needs
  `kubectl exec -- kill -HUP 1` or a sidecar that signals.
- **No per-index or global rate limit**, and nothing weighs an expensive
  request more heavily than a cheap one.
- **The audit log does not carry the request.** `--audit-log` writes one JSON
  line per authorization decision -- principal, privilege, index, allow or
  deny, time -- to its own file or to stdout, and that is enough to
  reconstruct who read what. What it does not carry is the peer address, the
  HTTP method or the path: the hook sits at the authorization check, which is
  given the privilege and the index and not the request. It also needs
  `--auth-file`, since without one no request has an identity.

### Operator gaps

The operator is a separate project under `operator/`, moving on its own
schedule, and [`operator/README.md`](operator/README.md) is the list that
tracks it. Earlier versions of this file carried a copy of that list and the
copy went stale. What is worth repeating here, because it is about wagond rather
than about the controller:

- `spec.snapshot.retain` is rendered into the cluster's ConfigMap and nothing
  prunes against it. wagond's own `--snapshot-retain` bounds the local snapshots;
  nothing bounds backups in a repository.
- The operator renders a StatefulSet of interchangeable full copies. It has no
  model of shards, of `shard_nodes` or of which node leads which shard, so an
  index spread across named nodes is configured by hand and the operator will
  not notice if the placement and the StatefulSet disagree.
- There is no webhook, no CEL validation and no defaulting admission, so a
  `WagonCluster` that cannot work is rejected by the controller writing a
  condition rather than by the API server refusing it.

### Schema evolution: only additions, and only on one shard

Fields can be **added** to an index that already exists, through
`PUT /{index}/_mapping` on the Elasticsearch-compatible surface, and through
dynamic mapping on its write routes. Adding one rebuilds the index from the
documents it holds and publishes the result as a snapshot, so a crash leaves
either the old index or the new one and never a half-converted one. Counters and
document versions are kept. Writes wait while it runs; searches that had begun
finish on the old index.

What is not there:

- **A field cannot be changed or removed.** Re-declaring one exactly as it
  stands is a no-op; re-declaring it differently is refused, because the
  documents already written mean the old thing and rereading them under a new
  type would be a guess. `PUT /v1/indices/{index}` with a different schema is
  still a 409.
- **Adding a field needs a single-shard index.** Each shard has snapshots of its
  own, so a crash between two of them would leave shards of one index under two
  schemas. Doing it properly means publishing every shard's together,
  recoverably. Until then a sharded index is refused.
- **There is no native `/v1` route for it**, only the Elasticsearch-compatible
  one.
- **`_reindex` copies between two Wagon indices**, so moving to a schema that
  is not a pure addition no longer means reloading from the source of truth.
  There is no remote source: it will not read from another cluster.

### Other absences, for the avoidance of doubt

No quantisation of a *stored* vector: a `dense_vector` fast field is `f32`, so a 768-dimension embedding costs 3 KB a document. The HNSW graph over it is quantised to `i8` -- 923 bytes a vector at 768 dimensions rather than 3,190, for 0.000 to 0.013 of recall@10 against the exhaustive scan -- but the column is left alone on purpose, because it is the brute-force oracle that recall is measured against and the exact answer the graph's candidates are rescored with. [docs/vector-search.md](docs/vector-search.md) has the scheme, the tables and what was rejected. The graph is also built on one thread, at 2,800 to 6,200 vectors a second depending on the dimension, so a freshly sealed segment answers `knn` by scanning until it lands.
No phrase or completion suggester. Synonyms are query-time and single-word; a multi-word rule is refused when the index is created. Highlighting
returns one fragment per field rather than several. No nested documents or
parent/child joins. No percolation. No cross-index search — `/_search` with no
index names the indices there are and refuses. No named time zone on a histogram, only a fixed offset. No distributed
tracing export (there are `tracing` spans, but no OTLP exporter).
