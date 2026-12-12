# Speaking Elasticsearch

Kaus has its own query language. Every node in it carries a `"type"`, which makes
a request unambiguous to parse, to validate and to give errors about — and which
means nothing already written for Elasticsearch can send one.

That is a real cost. Most of what talks to a search engine talks Elasticsearch:
the official clients, the framework integrations, the tooling people already
have. Asking all of it to be rewritten before Kaus can be tried is asking too
much, so Kaus answers Elasticsearch's API as well, on the same port, at the paths
those clients already use.

```
POST /things/_search          # Elasticsearch's shape
POST /v1/indices/things/_search   # Kaus's own
```

Both reach the same engine. Nothing in the engine knows the translation exists.

## The rule this layer is built on

**It never guesses.** A clause Kaus cannot express is refused by name, with what
it would take to say the same thing where there is a way:

```json
{"error": {"type": "illegal_argument_exception",
           "reason": "`nested` has no Kaus equivalent: nested documents match
                      independently of their parent, and flattening would change
                      which documents match. Index the nested documents as their
                      own index and join in the caller"}}
```

A compatibility layer that drops a filter it did not recognise returns a
plausible page of the wrong documents, and the caller has no way to tell. Every
refusal here exists because the alternative was a silently wrong answer.

## What works

**Index lifecycle** — `PUT /{index}` (an Elasticsearch mapping, translated),
`GET`, `DELETE`, `HEAD`, `GET /{index}/_settings`, `GET /{index}/_mapping`.

**Aliases** — `POST /_aliases`, `GET|HEAD /_alias/{name}`, `GET /{index}/_alias`.
Kaus has no aliases of its own; these exist because reindexing without downtime
depends on them. The swap is atomic, which is the whole point:

```json
{"actions": [{"remove": {"index": "things_v1", "alias": "things"}},
             {"add":    {"index": "things_v2", "alias": "things"}}]}
```

**Writes** — `POST /_bulk` and `POST /{index}/_bulk` (index, create, update,
delete; `?refresh=true`), `PUT|POST|GET|DELETE /{index}/_doc/{id}`,
`POST /{index}/_refresh`, `POST /{index}/_delete_by_query`.

**Reads** — `POST|GET /{index}/_search`, `POST /{index}/_count`.

**Query clauses** — `match_all`, `match_none`, `term`, `terms`, `range`,
`exists`, `ids`, `match`, `match_phrase`, `match_phrase_prefix`,
`match_bool_prefix`, `multi_match` (with `field^boost` and `best_fields` /
`most_fields` / `cross_fields`), `prefix`, `wildcard`, `regexp`, `fuzzy`, `bool`,
`dis_max`, `constant_score`, `boosting`, `function_score`, `script_score`,
`rank_feature`. Parameters: `boost`, `operator`, `fuzziness` (number or `AUTO`),
`fuzzy_transpositions`, `slop`, `minimum_should_match`, `tie_breaker`,
`case_insensitive`.

**Aggregations** — `terms`, `range`, `cardinality`, `value_count`, `stats`,
`min`/`max`/`avg`/`sum`, and `filter` with sub-aggregations.

**Painless** — scoring scripts are compiled into Kaus expressions. Statements and
declarations (`def`, `double`, `long`, `int`, `String`, `boolean`), `return`,
`if`/`else` folded into a ternary, `doc['f'].value` / `.size()` / `.empty`,
`params.x`, `params._source.x`, `_score`, `Math.*`, and
`new Date().getTime()`. See [the compiler](../crates/kaus-painless/src/lib.rs)
for exactly what it takes and what it refuses.

## What is refused, and why

| Asked for | Why not |
|---|---|
| `nested` | Nested documents match independently of their parent. Flattening would change which documents match, not just how they score. |
| `geo_*`, `knn` | Kaus has no geospatial or vector support. |
| `span_*` | Not implemented. `match_phrase` with `slop` covers terms near each other. |
| `more_like_this` | Not implemented. |
| `minimum_should_match: "75%"` | A percentage needs Elasticsearch's rounding rules to mean the same number of clauses. Give a whole number. |
| `rank_feature` with no function | Elasticsearch's default pivot is derived from the indexed data and cannot be reproduced. Name `saturation`, `log`, `sigmoid` or `linear`. |
| `PUT /{index}/_mapping` | A field's type decides how its documents were written; what is on disk cannot be reread under a new one. Build a new index and move the alias — which is what a reindex does in Elasticsearch too. |
| `GET /_search` (all indices) | Kaus searches one index at a time. Searching only the first would be a wrong answer rather than a missing feature. |
| Loops, `+=`, `try` in Painless | A Kaus expression is evaluated once per document and has no mutable state. |

## What is translated, but not exactly

**Dates** travel as epoch milliseconds. Kaus takes nothing else, so an ISO 8601
string is rejected rather than misread. Every date field is reported when the
mapping is translated.

**`rank_feature`** is stored as a fast number. Elasticsearch hides the number
behind a field type so it can store it compactly and apply a saturation curve at
query time; Kaus applies the same curve in an expression, where it is visible and
adjustable. The value crosses unchanged.

**`boosting`** becomes a `should` over a negatively-boosted copy of the negative
clause. Elasticsearch multiplies the score of a matching negative by
`negative_boost`; Kaus has no multiplicative demotion, so this is the nearest
honest arrangement.

**`text` fields are never sortable or aggregatable**, which is also true in
Elasticsearch — it gives `text` no doc values either. Use a `keyword` field, and
copy the value into it when indexing.

**`.keyword` multi-fields** become ordinary fields. Elasticsearch derives them
from the parent; Kaus does not, so an unfilled one aggregates to empty buckets
rather than failing. The translator reports each one.

`PUT /{index}` returns these under `kaus_notes`, named so it cannot be mistaken
for something Elasticsearch sends:

```json
{"acknowledged": true, "index": "things",
 "kaus_notes": [{"field": "location", "type": "geo_point", "dropped": true,
                 "reason": "Kaus has no `geo_point` field type"}]}
```

## Two answers at the root

A browser arriving at `/` wants the dashboard. An Elasticsearch client probing
the same URL wants the version banner, which is how it decides what it is talking
to. Rather than making one of them lose, the handler reads the `Accept` header
the client already sends: HTML to something that asked for HTML, JSON to
everything else.

The banner says `"number": "8.11.0"` because that is the API generation Kaus
answers for and what clients branch on. It also says `"distribution": "kaus"`,
so anything that looks is told plainly what is really there.
