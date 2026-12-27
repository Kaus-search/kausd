# Worked examples

Ten things a search engine gets asked to do, each as a request you can run
against a real server, each with a note on why it is shaped that way.

They all run against the same index: `posts-schema.json` and the 60-document
`demo-corpus.json` beside it, which is six languages, six authors and a handful
of tags. Small enough to read, varied enough that the examples return something
interesting.

`scripts/run-examples.sh` runs every one of them and checks the answers. CI runs
it on every change, so an example that stops working fails the build rather than
failing you.

- [Running them](#running-them)
- [The ten cases](#the-ten-cases)
- [Counters, which several of these depend on](#counters-which-several-of-these-depend-on)
- [Coming from OpenSearch](#coming-from-opensearch)

## Running them

All of it at once, which is also the test:

```
./scripts/run-examples.sh
```

Or by hand, which is better for poking at:

```
# start a server on a scratch directory
cargo run --release --bin wagond -- --data-dir /tmp/wagon-demo --addr 127.0.0.1:8080

# create the index
curl -XPUT localhost:8080/v1/indices/posts \
  -H 'content-type: application/json' \
  -d @examples/posts-schema.json

# load the corpus
python3 -c '
import json
for d in json.load(open("examples/demo-corpus.json")):
    print(json.dumps({"op": "index", "doc": d}, ensure_ascii=False))' \
  | curl -XPOST "localhost:8080/v1/indices/posts/_bulk?refresh=true" \
      -H 'content-type: application/json' --data-binary @-

# run any example: each file holds its request under "request"
python3 -c 'import json;print(json.dumps(json.load(open("examples/queries/05-facets.json"))["request"]))' \
  | curl -XPOST localhost:8080/v1/indices/posts/_search \
      -H 'content-type: application/json' --data-binary @-
```

Each file also carries `_case` (what it is for) and `_why` (why it is written
that way). Those two keys are documentation; strip them before sending if your
client is strict, or leave them — the server ignores unknown top-level keys in
the file because you send `request`, not the file.

## The ten cases

| | Case | What it shows |
|---|---|---|
| [01](queries/01-search-box.json) | A search box | `multi_match` across three fields with different weights |
| [02](queries/02-autocomplete.json) | Type-ahead | `phrase_prefix` against a `search_as_you_type` field |
| [03](queries/03-typo-tolerance.json) | The user misspelled it | `fuzzy` with one edit and transpositions |
| [04](queries/04-filtered-listing.json) | A filtered, sorted, paged list | `bool` filters, `sort` on a fast field, `from`/`size` |
| [05](queries/05-facets.json) | Facets with counts | `terms` and `range` aggregations at `size: 0` |
| [06](queries/06-one-per-author.json) | One result per author | `collapse` with `inner_hits` |
| [07](queries/07-trending.json) | A ranked feed | `script_score` over counters, decayed by age |
| [08](queries/08-analytics.json) | A reporting rollup | `cardinality`, `value_count`, `stats`, `terms` in one pass |
| [09](queries/09-exact-lookup.json) | Hydrating a list of ids | `terms` on the id field |
| [10](queries/10-export-scroll.json) | Walking the whole index | `scroll` on the Elasticsearch-compatible endpoint |

Three of them are worth a paragraph.

**04, the filtered listing**, puts every condition in `filter` rather than
`must`. Nothing in a filter is scored, so the engine skips ranking entirely and
the sort does the ordering. If you find yourself sorting by a field and also
scoring, one of the two is wasted work.

**07, the ranked feed**, reads engagement from *counters* rather than fields.
A counter is updated in place and never reindexes the document, which is the
difference between a like being visible immediately and a like costing a
reindex. The expression is compiled rather than interpreted. `saturation()`
keeps one runaway post from owning the feed for ever; the exponential term
halves a score roughly every four days.

**10, the export**, uses scroll rather than a cursor, and the distinction
matters. Wagon's `search_after` cursors are signed and are *refused* once the
index commits underneath them — deliberately, because the page boundaries they
were issued against have stopped meaning anything. That is the right behaviour
for a paging UI and the wrong one for a job walking a live index, which would
hit it on almost every page. Scroll pins a point-in-time reader instead. Use
cursors for users, scroll for jobs.

## Counters, which several of these depend on

`posts-schema.json` declares five counters beside its fields:

```json
"counters": [
  { "name": "likes",    "type": "i64", "default": 0 },
  { "name": "comments", "type": "i64", "default": 0 },
  { "name": "views",    "type": "i64", "default": 0 },
  { "name": "shares",   "type": "i64", "default": 0 },
  { "name": "liked_by", "type": "i64_set" }
]
```

Bump them without touching the document:

```
curl -XPOST localhost:8080/v1/indices/posts/_counters \
  -H 'content-type: application/json' \
  -d '{"id":"p1","ops":[{"kind":"incr","name":"likes","by":1},
                        {"kind":"incr","name":"views","by":1}]}'
```

And read them back, without scoring a search to do it:

```
curl localhost:8080/v1/indices/posts/_counters/p1
```

`i64_set` holds a set rather than a number, which is how you answer "has this
user already liked this post" without storing a list in the document and
reindexing it on every like.

This is the feature most worth knowing about if you are coming from OpenSearch,
where the equivalent is a partial update that rewrites and reindexes the
document, or a separate store you have to join against at query time.

## Coming from OpenSearch

Every example above is in Wagon's own query language, on `/v1/indices/{index}`.
There is also an Elasticsearch-compatible endpoint — `/{index}/_search`,
`/{index}/_bulk`, `/_search/scroll` — which takes the DSL your existing clients
already send. Example 10 uses it, because scroll is where it matters most.

Which to use: the compatibility layer to get moving without rewriting clients,
the native API when you want counters, compiled ranking expressions or
`collapse` with `inner_hits`. The two read the same index and can be used at
the same time.

[docs/opensearch.md](../docs/opensearch.md) covers what the compatibility layer
takes, what it refuses and why, and how to move an index across.
[scripts/migrate-from-opensearch.py](../scripts/migrate-from-opensearch.py)
does the move.
