# Coming from OpenSearch or Elasticsearch

Wagon answers the Elasticsearch API on the same port as its own, so an existing
client can be pointed at it unchanged. This page is what that layer accepts, what
it refuses, and how to move an index across.

- [What the compatibility layer takes](#what-the-compatibility-layer-takes)
- [Migrating an index](#migrating-an-index)

---

## What the compatibility layer takes


Wagon has its own query language. Every node in it carries a `"type"`, which makes
a request unambiguous to parse, to validate and to give errors about — and which
means nothing already written for Elasticsearch can send one.

That is a real cost. Most of what talks to a search engine talks Elasticsearch:
the official clients, the framework integrations, the tooling people already
have. Asking all of it to be rewritten before Wagon can be tried is asking too
much, so Wagon answers Elasticsearch's API as well, on the same port, at the paths
those clients already use.

```
POST /things/_search          # Elasticsearch's shape
POST /v1/indices/things/_search   # Wagon's own
```

Both reach the same engine. Nothing in the engine knows the translation exists.

## The rule this layer is built on

**It never guesses.** A clause Wagon cannot express is refused by name, with what
it would take to say the same thing where there is a way:

```json
{"error": {"type": "illegal_argument_exception",
           "reason": "`nested` has no Wagon equivalent: nested documents match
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
Wagon has no aliases of its own; these exist because reindexing without downtime
depends on them. The swap is atomic, which is the whole point:

```json
{"actions": [{"remove": {"index": "things_v1", "alias": "things"}},
             {"add":    {"index": "things_v2", "alias": "things"}}]}
```

An alias over several indices is read across all of them, and writes go to the
one marked `"is_write_index": true` on its `add`. Exactly one index may hold
the mark; marking a second moves it, and an `add` that says nothing about it
leaves it where it was. An alias with no mark and more than one index is still
refused for a write, because there is no answer to give. The mark comes back on
`GET /_alias/{name}` and `GET /{index}`, and only where it is true.

**Suggestions** — `suggest` in a search body, with `term` suggesters:

```json
{"suggest": {"text": "serach engines", "fix": {"term": {"field": "title"}}}}
```

`size`, `suggest_mode`, `sort`, `max_edits`, `prefix_length`,
`min_word_length` and `accuracy` are read. `shard_size` and `max_inspections`
are accepted and change nothing, because every near term is looked at. Any
other option is listed in `wagon_notes`. A body that asks for suggestions and no
query finds no hits, as in Elasticsearch.

**Index templates** — `PUT|GET|DELETE /_index_template/{name}` and
`GET /_index_template`. A template says what an index matching a pattern should
be, before anyone has created one:

```json
{"index_patterns": ["logs-*"], "priority": 100,
 "template": {"settings": {"index": {"number_of_shards": 4}},
              "mappings": {"properties": {"msg": {"type": "text"}}}}}
```

The highest `priority` matching an index wins, and a template with no
`priority` is priority zero. Two templates matching the same name at the same
priority are broken by name, the one that sorts first winning — Elasticsearch
refuses to register the second such template instead, which would leave an
index uncreatable until somebody noticed. Patterns take `*` and nothing else;
`?` is a literal question mark, as it is in Elasticsearch. Templates are
persisted to `<data-dir>/index_templates.json` and survive a restart.

Two things consult a template:

- **`PUT /{index}` with no `mappings`.** The template supplies the shard count,
  the mappings and the aliases. A body that *does* declare `mappings` is used as
  sent and the template is not consulted — the request in front of the server is
  more specific than a pattern written weeks ago. There is no merging of the
  two.
- **A write to an index that does not exist.** It is created from the template
  first. Without a matching template the write is still
  `index_not_found_exception`, exactly as before: Wagon will not invent an index
  from one document, and a mistyped index name should be heard about.

A template beats inference, and inference still fills in what the template does
not name. Declaring `level` as a `keyword` in the template means `level` is a
keyword even though the string `"info"` would have been inferred as analysed
text; a `latency_ms` the template never mentions is inferred from its value as
usual.

**Component templates** — `PUT|GET|DELETE /_component_template/{name}` and
`GET /_component_template`. A piece of a template, registered once and named by
each index template that is made from it:

```json
PUT /_component_template/time   {"template": {"mappings": {"properties": {"at": {"type": "date"}}}}}
PUT /_index_template/logs       {"index_patterns": ["logs-*"], "composed_of": ["time"],
                                 "template": {"settings": {"number_of_shards": 4}}}
```

The pieces are merged in the order `composed_of` lists them, and the template's
own `template` goes on last. Settings merge key by key, mappings merge field by
field, and a field or an alias that two pieces define is the later definition
whole. This happens when an index is created, so changing a piece changes the
next index and none that exist. A name that is not registered is refused unless
`ignore_missing_component_templates` lists it, and a piece cannot be deleted
while a template needs it.

Three Wagon-only keys live under `template.wagon`, named so they cannot be
mistaken for anything Elasticsearch defines: `id_field`, the field holding the
document id; `routing_field`, the field whose value decides a document's shard;
and `shard_nodes`, which machine holds which shard. A `routing_field` the
template's own mappings do not declare is refused, because a field that may
never arrive cannot decide where documents go. The same three keys are taken by
`PUT /{index}` under a top-level `wagon` object:

```json
{"settings": {"index": {"number_of_shards": 4}},
 "mappings": {"properties": {"tenant": {"type": "keyword"}}},
 "wagon": {"routing_field": "tenant", "shard_nodes": ["a", "a", "b", "b"]}}
```

An Elasticsearch mapping says how many shards an index has and never which
machine holds them — there, allocation is the cluster's business. Wagon reads the
placement from the schema, so without these an index created by an
Elasticsearch client could not be spread across nodes at all.

Creating an index through `PUT /{index}` sends the schema to every node its
placement names before creating it here, carrying the caller's credentials, and
fails the whole call if a named node cannot be reached or refuses it — the same
path `PUT /v1/indices/{index}` takes, and the same one an index born from a
template or started by a rollover goes through.

**Rollover** — `POST /{alias}/_rollover` and
`POST /{alias}/_rollover/{new_index}`:

```json
{"conditions": {"max_docs": 1000000, "max_age": "7d", "max_size": "5gb"}}
```

It resolves the alias to its write index, measures it, and rolls if **any**
condition is met — which is what makes `{"max_age": "7d", "max_size": "50gb"}`
mean "weekly, or sooner if it gets big". No conditions at all rolls now. The
response carries `old_index`, `new_index`, `rolled_over`, `dry_run`, and
`conditions` with each condition's own result under Elasticsearch's
`"[max_docs: 1000]"` key, so a retention job can tell "not big enough yet" from
"it rolled".

The new index's name is the current one's trailing counter incremented, keeping
its width: `logs-000001` becomes `logs-000002`, and `logs-999999` becomes
`logs-1000000` rather than wrapping. A write index whose name has no `-NNN`
counter has no successor to derive, and that is an error naming the way out —
pass the name in the path. The new index is built from the template matching its
name if there is one, and otherwise from the current index's schema under the
new name. Creating it and moving the alias's write index onto it is one atomic
alias change, so nothing can land in between. `?dry_run=true` evaluates and
reports with `rolled_over: false` and changes nothing.

What the conditions mean here, exactly:

- `max_docs` is the write index's document count.
- `max_size` is the number of bytes the index's files occupy under
  `<data-dir>/indices/{index}`, summed at the moment of the call. It is the
  whole index, not a per-shard figure, so Elasticsearch's
  `max_primary_shard_size` is not the same thing and is refused by name rather
  than approximated.
- `max_age` is measured from the creation timestamp the filesystem recorded for
  that directory.

A measurement that cannot be taken — an in-memory engine, a filesystem that
keeps no creation time — makes its condition **false**, never true, and the
response says so like any other unmet condition. Rolling over on the strength of
a number nobody has is how an empty index gets replaced every minute.

**Rollover needs the write index's shards to be on the node taking the call.**
Measuring one reads the index's statistics, and no single node reports those for
an index whose shards are on several machines — a partial answer given as a
whole one is the thing this engine refuses everywhere. The refusal names the
shards it cannot see. Templates and the write index are unaffected; it is the
measuring that is local.

**Writes** — `POST /_bulk` and `POST /{index}/_bulk` (index, create, update,
delete; `?refresh=true`), `PUT|POST|GET|DELETE /{index}/_doc/{id}`,
`POST /{index}/_update/{id}`, `PUT|POST /{index}/_create/{id}`,
`POST /{index}/_refresh`, `POST /{index}/_delete_by_query`.

**Several documents by id** — `GET|POST /_mget` and `/{index}/_mget`, with `ids`
or with `docs` naming `_index`, `_id` and `_source`. Anything else on a document
is refused, `routing` included.

An `update` merges: the fields under `doc` are written and the rest of the
document is left alone, including fields that are `stored: false` and so
cannot be read back. An update of a document that is not there is a 404
`document_missing_exception`, unless the line carries `doc_as_upsert: true`,
which creates it from `doc`, or an `upsert`, which it is then created from. The
`upsert` must hold every field of `doc` with the same value, or the request is
refused. There are no scripted updates, so `script` is
refused rather than ignored. Until 1.7.0 an `update` replaced the whole
document, dropping every field it did not name and reporting success.

`create` refuses an id that already exists, with a 409 and
`version_conflict_engine_exception`, and leaves the document alone; `index`
replaces it. `?op_type=create` on `PUT /{index}/_doc/{id}` is the same as
`_create`. A write that creates a document answers 201 and one that changes it
200. `pipeline` is refused, since there are no ingest pipelines. Until 1.7.0 `create` replaced it too, so replaying a bulk file
overwrote whatever had been written since. A `delete` of a document that is
not there is `result: "not_found"` with status 404 and no error, and does
not set the batch's `errors` -- deleting something already gone is the
ordinary outcome of idempotent cleanup.

The same holds for the single-document routes. `GET /{index}/_doc/{id}` for a
document that is not there is a 404 whose body is `{"found": false}`, which
is what a client reads to tell absent from broken, and `DELETE` of one is a
404 carrying `result: "not_found"`. Until 1.7.0 both came back as error
envelopes typed `illegal_argument_exception`, so a client asking whether a
document existed was told its request was malformed.

### Conditional writes

A read-modify-write driven from a client -- read a document, change a field,
write it back -- needs the server to refuse the write if the document moved
in between. Elasticsearch does that with `_seq_no` and `_primary_term`: both
come back on a read and on a write, and you send them back as `if_seq_no`
and `if_primary_term` on the next write.

Wagon reports both and honours both, on `PUT|POST /{index}/_doc/{id}`,
`POST /{index}/_update/{id}`, `DELETE /{index}/_doc/{id}`, and on a bulk
action line. A write whose precondition does not hold is a 409
`version_conflict_engine_exception` and changes nothing; in a bulk request
it fails its own item and leaves the rest of the batch alone.

`_seq_no` rises with every write to a document, and a document that is deleted
and made again starts above every number the one before it had. A writer that
read the old one is therefore refused. (The numbers come from the shard's write
log. If another node takes the shard over between the delete and the new
document, its log may be shorter, and the same number could in principle come up
again.) `_version` counts the writes since the
document was made, and starts from 1 each time. The two are the same only for
the first document of an index. A document written before this keeps its count
as its `_seq_no`. `_primary_term` is always `1`: a primary term counts how many
times a shard's primary has been reassigned, and nothing here reassigns one.
A request that sends any other term is guarding against a handover that
cannot have happened, so it gets the conflict.

The two must be sent together, as Elasticsearch requires, and `create`
cannot carry them -- it already requires the document to be absent, so a
request asking for both is a mistake rather than a stricter request. Both
are refused with a 400 rather than applied in part.

`version` and `version_type` (external versioning) are **not** supported and
are refused with a 400. A client that drives versions from a source database
uses them to decide which of two writes wins; accepting the parameter and
ignoring it would make the last writer win instead, which is the outcome it
was avoiding.

Until 1.7.0 all of this was parsed and dropped. `if_seq_no` and
`if_primary_term` had no effect, no route reported `_seq_no` or
`_primary_term` at all, and a stale writer holding a version two revisions
old overwrote the document and was answered `200 "result": "updated"` --
indistinguishable from the response it would have got if its precondition
had held. `version` and `version_type` were ignored the same way.

`?refresh` takes `true`, `false` or `wait_for` on these routes, and anything
else is a 400. Until 1.7.0 the single-document routes tested only whether
the parameter was present, so `?refresh=false` committed and a typo in
`wait_for` silently stopped waiting.

**Reads**
 — `POST|GET /{index}/_search`, `POST /{index}/_count`.

### Search parameters on the query string

`size`, `from` and `sort` are read from the URL as well as from the body,
and the body wins where it sets the same thing. `sort` takes Elasticsearch's
URL spelling: `field`, `field:asc` or `field:desc`, comma-joined.

`q` is **not** supported. It is a Lucene query string, which Wagon does not
parse -- `query_string` in the body is refused by name for the same reason
-- so `?q=` is a 400 pointing at the body instead.

A query-string parameter Wagon does not read is reported under `wagon_notes`
rather than passed over in silence, the same way an unread top-level key in
the body already was. A misspelt `size` returns the default page and a
misspelt filter returns everything, and both look like ordinary results.

Until 1.7.0 the query string was read for `routing`, `scroll`, `search_type`
and the two `_source` lists only. Everything else was dropped: `?size=100`
returned ten, `?from=` never paged, `?sort=` left the order to scoring, and
`?q=title:something` returned every document in the index.

`track_total_hits` is accepted and the total is always exact, so asking for
it changes nothing and asking to skip it only saves time Wagon does not
spend. `terminate_after` is accepted and ignored; it can only make an answer
less complete, never wrong.

`_count` refuses `?q=` the same way and reports an unread parameter the same
way. Until 1.7.0 it read no query-string parameter at all, so `?q=` counted
the whole index -- and a count is read as an answer, not as a list you might
notice was too long. `_delete_by_query` refuses `?q=` by name too, where it
used to fail on the empty body with a JSON parse error that said nothing
about the query the caller thought they had sent.

`_bulk` validates `?refresh` the same way, and does it before the first
write so a batch is never applied and then refused over its query string.
Until 1.7.0 the value was matched against the three spellings that mean
"refresh" and anything else fell through to no refresh: `?refresh=ture`
wrote the batch, left it unsearchable, and answered 200.

On `GET /{index}/_doc/{id}`, `?_source=false` leaves `_source` out of the

reply and `?_source=a,b` narrows it, as `_source_includes` already did.
Until 1.7.0 the short spelling did nothing: `?_source=title` returned every
field and `?_source=false` returned the body a caller had just asked not to
be sent, while the long spelling beside it worked.



**Query clauses** — `match_all`, `match_none`, `term`, `terms`, `range`,
`exists`, `ids`, `match`, `match_phrase`, `match_phrase_prefix`,
`match_bool_prefix`, `multi_match` (with `field^boost` and all six types),
`prefix`, `wildcard`, `regexp`, `fuzzy`, `bool`, `dis_max`, `constant_score`,
`boosting`, `function_score`, `script_score`, `rank_feature`. Parameters:
`boost`, `operator`, `minimum_should_match`, `analyzer`, `zero_terms_query`,
`fuzziness` (0 to 2, `AUTO` or `AUTO:low,high`), `prefix_length`,
`fuzzy_transpositions`, `slop`, `tie_breaker`, `case_insensitive`, and
`time_zone` and `format` on a `range`. A parameter a clause does not have is an
error; see [below](#a-query-clause-is-refused-not-noted).

`cross_fields` finds the documents Elasticsearch finds: the words are looked for
across all the fields that share an analyzer, and `operator` and
`minimum_should_match` count words and not fields. Scores differ, because
Elasticsearch also blends how rare each word is across those fields and Wagon
takes the best field's own.

**Aggregations** — `terms`, `range`, `cardinality`, `value_count`, `stats`,
`min`/`max`/`avg`/`sum`, `date_histogram`, `histogram`, `percentiles`,
`percentile_ranks`, `top_hits`, `filter` and `filters`. Those with buckets take
sub-aggregations.

**Dynamic mapping** — a field Wagon has never heard of is added to the schema
from the value the document carries, the first time one arrives, exactly as
Elasticsearch does. A client that declares a dozen fields and sends fifty is
doing something completely ordinary, and without this it could not write its
first document.

Adding a field rebuilds the index from the documents it holds, so a bulk batch
declares everything it needs in one pass: a thousand documents introducing
thirty fields cost one rebuild, not thirty. The type comes from the value —
`true` is a boolean, `42` a whole number, `7.0` and `1.5` numbers, a string
analysed text, an array the same type held many times. An object is refused
rather than flattened, because Elasticsearch would spread it into `a.b` names
and Wagon has no nested documents, so flattening would change what a query for
`a` means. A `null` infers nothing and is dropped: there is no evidence in it,
and Elasticsearch does not map a field whose every value has been null either.

**Multi-fields** — `"title": {"type": "text", "fields": {"keyword": {...}}}`
becomes two fields, `title` and `title.keyword`, which is how queries already
name them. The document still arrives carrying `title` alone, and every view the
mapping asked for is filled from it on the way in.

**Mapping updates** — `PUT /{index}/_mapping` adds fields to an index that
already exists, documents and all. Redefining an existing field differently is
refused: what is already written means the old thing, and rereading it under a
new type would be a guess.

**Type coercion** — Elasticsearch coerces a value to the field's declared type,
and that is part of the wire contract rather than an accident: a `keyword` field
sent `true` is indexed as `"true"`, a `long` field sent `"42"` as `42`, and a
`date` field sent an ISO 8601 string as the instant it names. Only lossless,
unambiguous conversions are made — `"forty-two"` in a numeric field is an error
naming the field, because guessing would store a number nobody sent.

**`function_score`** — `weight`, `field_value_factor`, `script_score` and a
filter on any of them, with every `score_mode` and `boost_mode`, and
`max_boost`. A filtered weight is "multiply the score by 2 where this is
true", which is arithmetic over values the document holds, and that is exactly
what Wagon scores with: it becomes `any(field("active"), true) ? 2.0 : 1.0`. Not
an approximation — the same arithmetic on the same values. A filter that is a
full-text query is refused by name, because it asks which documents *match*,
which an expression cannot answer.

Note that `function_score` multiplies the query's score by its functions'
result, while `script_score` replaces it. Wagon keeps both defaults, because
taking one for both would quietly discard the text relevance of every query of
the other kind.

**Date math** — `now`, `now-3d`, `now+1h`, `now-1M/d`, `2026-01-01||+1y/M`, with
the units `y M w d h m s`. Wagon dates are epoch milliseconds and have no
calendar, so these are resolved during translation: `now` is read once per
request, the arithmetic is UTC, and months and years go through the calendar so
that 31 March minus one month is 28 February rather than 3 March.

A date is searched and sorted to the nanosecond in 64 bits, which reaches from
1677 to 2262. One outside that counts as the nearest end, so a "never expires"
of year 9999 sorts after every real date, and two dates past the same end are
equal. `_source` keeps the date that was sent.

The rounding is not symmetric, and that matters. `/h` means "rounded to the
hour", and which end depends on which bound it is: `"gte": "now/h"` is the first
millisecond of this hour, `"lte": "now/h"` is its last. Written together they
mean the whole hour, which is what they mean in Elasticsearch.

**Part of a date** — on a `date` field, `"2024-01-31"` is that whole day. As a
`lte` or in a `gt` it stands for the day's last millisecond, as a `gte` or `lt`
for its first, and a `term` finds everything in between. `"2024-01"` and
`"2024"` are the first day of the month and of the year, as they are in
OpenSearch: for all of 2024 write `"gte": "2024", "lt": "2025"`, or
`"lte": "2024||/y"`.

**Wildcard field names** — `"fields": ["*.analyzed"]` is expanded against the
schema when the query is compiled, because that is where the field list is
known. A pattern matching no analysed field is an error rather than an empty
search: a search over no fields returns nothing and looks exactly like a search
that found nothing.

**`minimum_should_match`** in every spelling — a count, a negative count ("all
but this many"), a percentage, a negative percentage, and conditions such as
`"2<75%"`. In a `bool` it counts clauses; in `match`, `multi_match` and
`match_bool_prefix` it counts the words the analyzer finds, a word and its
synonyms being one. The rounding is Elasticsearch's: down, so `"75%"` of three
is two. More than there are matches nothing, and a `match` of a single word
ignores it, both as they are there.

**Painless** — scoring scripts are compiled into Wagon expressions. Statements and
declarations (`def`, `double`, `long`, `int`, `String`, `boolean`), `return`,
`if`/`else` folded into a ternary, `doc['f'].value` / `.size()` / `.empty`,
`params.x`, `params._source.x`, `_score`, `Math.*`, and
`new Date().getTime()`. See [the compiler](../crates/wagon-painless/src/lib.rs)
for exactly what it takes and what it refuses.

## What is refused, and why

| Asked for | Why not |
|---|---|
| `nested` | Nested documents match independently of their parent. Flattening would change which documents match, not just how they score. |
| `geo_*` | Wagon has no geospatial support. |
| `span_*` | Not implemented. `match_phrase` with `slop` covers terms near each other. |
| `more_like_this` | Not implemented. |
| `phrase` and `completion` suggesters | Not implemented. A `term` suggester corrects each word, and a `search_as_you_type` field completes them. |
| `rank_feature` with no function | Elasticsearch's default pivot is derived from the indexed data and cannot be reproduced. Name `saturation`, `log`, `sigmoid` or `linear`. |
| `GET /_search` (all indices) | Wagon searches one index at a time. Searching only the first would be a wrong answer rather than a missing feature. |
| `max_primary_shard_size`, `max_primary_shard_docs` on a rollover | Wagon measures the whole index, not one shard of it. Use `max_size` and `max_docs`, which mean the index. |
| A write to an index no template governs | Wagon will not invent a schema from whichever document arrived first. Create the index, or register a template that covers the name. |
| Loops, `try`, `throw` in Painless | A Wagon expression is evaluated once per document and has no mutable state. `+=`, `++` and `--` as whole statements *are* taken: each one rebinds a name, which is something an expression can say. |
| A `function_score` filter that is a full-text query | Scoring is arithmetic over values the document holds; a `match` clause asks which documents match, which no expression can answer. Move it into the `query`. |
| An object where a field is inferred | Elasticsearch would map `{"a": {"b": 1}}` as a field named `a.b`; Wagon has no nested documents, so flattening would change what a query for `a` means. Declare the field, or flatten it first. |

## What is translated, but not exactly

**Dates** are epoch milliseconds inside Wagon. An ISO 8601 string is converted on
the way in rather than rejected, for a document and for a query alike, so
nothing has to be rewritten to cross. What cannot be read is an error naming the
field, never a date quietly set to the epoch.

A date with an offset, such as `+05:30`, is converted to UTC. A date that does
not exist, such as 30 February, is an error. A `range` takes a `time_zone` for
dates that carry none, as a fixed offset: named zones are refused, because most
have two offsets a year.

**`rank_feature`** is stored as a fast number. Elasticsearch hides the number
behind a field type so it can store it compactly and apply a saturation curve at
query time; Wagon applies the same curve in an expression, where it is visible and
adjustable. The value crosses unchanged.

**`copy_to`, `normalizer`, `similarity` and `null_value`** in a mapping are not
carried over, and each one is reported when the index is created. In place of a
`copy_to`, search the fields together with a `multi_match` of type
`cross_fields`. Everything else a mapping may say is either read, makes no
difference to an answer, or is reported too.

**`text` fields are never sortable or aggregatable**, which is also true in
Elasticsearch — it gives `text` no doc values either. Use a `keyword` field, and
copy the value into it when indexing.

**`.keyword` multi-fields** become ordinary fields. Elasticsearch derives them
from the parent; Wagon does not, so an unfilled one aggregates to empty buckets
rather than failing. The translator reports each one.

`PUT /{index}` returns these under `wagon_notes`, named so it cannot be mistaken
for something Elasticsearch sends:

```json
{"acknowledged": true, "index": "things",
 "wagon_notes": [{"field": "location", "type": "geo_point", "dropped": true,
                 "reason": "Wagon has no `geo_point` field type"}]}
```

## `_source` filtering

All four of Elasticsearch's spellings work, and `excludes` is applied after
`includes`, so a field named in both is left out:

```json
{"_source": {"includes": ["title", "secret"], "excludes": ["secret"]}}
```

```
?_source_includes=title&_source_excludes=secret
```

The query-string forms take a comma-separated list and work on a search and
on `GET /{index}/_doc/{id}`.

Before 1.6.5, `excludes` was parsed and discarded and the query-string forms
were not read at all, so a request that excluded a field was answered with
that field present. If you are on an earlier version and rely on excluding
something, check what you are actually receiving.

`_source` filtering decides what a response carries, not what a caller may
read. It is not an access control in Wagon and it is not one in Elasticsearch
either; there is no field-level security here, as FEATURES.md says plainly.

## `_source` is the document you wrote

As in Elasticsearch: every field, including the one the schema's `id_field`
names, with the id also on the hit as `_id`.

```json
{"_id": "A1", "_source": {"id": "A1", "title": "Red Shoe"}}
```

`GET /{index}/_doc/{id}` and a search answer the same `_source` for the same
document. Before 1.6.3 they did not — search dropped the field called `id`,
so `hit._source.id` was empty while `get._source.id` was not, and on an index
keyed on something else an ordinary field named `id` went missing from search
results entirely.

## A search body Wagon does not fully read

Elasticsearch refuses a search body carrying a key it does not know. Wagon
answers it instead, and says what it skipped:

```json
{"hits": {...},
 "wagon_notes": [{"key": "explain", "ignored": true,
                 "reason": "Wagon does not read `explain` in a search body; it had no effect"}]}
```

Refusing would mean refusing every body that carries a field Wagon has not
implemented yet, which turns each gap in this document into a hard stop for a
caller that merely sends the field and does not depend on it. Reporting costs
the caller nothing and closes the hole that matters: a misspelt `query` is one
letter from searching the whole index, and without the note it looks exactly
like a search that worked.

The keys Wagon reads are `query`, `from`, `size`, `_source`, `sort`, `aggs`
(or `aggregations`), `timeout`, `highlight`, `track_total_hits`,
`search_after`, `min_score`, `post_filter` and `suggest`. Anything else is listed in the
note, with one exception.

**Options that change which documents come back are refused.** `collapse`,
`rescore`, `knn` beside `query`, `retriever`, `rank`, `slice`, `pit`,
`indices_boost` and `search_pipeline` are a 400 that says what to send instead.
Without them the hits look ordinary and answer another question.

**`_count`, `_delete_by_query` and `_reindex` refuse every key they do not
read**, `max_docs` among them. A number, a deletion and a copy leave nothing to
compare a note with.

`post_filter` with aggregations is two searches, one narrowed and one not, run
at the same time. A commit that lands between them can show in one and not the
other. `search_after` holds no point in time either, as in Elasticsearch: end
the `sort` with `_id` so that no two documents share a position.

The same note covers a key inside an aggregation, named by its path:

```json
{"wagon_notes": [{"key": "aggs.byCat.terms.siz", "ignored": true, ...}]}
```

A typo there is the same trap in a smaller place: `siz` leaves the bucket
count at its default of ten rather than the one that was asked for, and
`form` in place of `from` opens a range bucket at the bottom instead of
closing it. Neither empties the result, so both look like numbers.

## A query clause is refused, not noted

Unknown keys inside a query clause are an error, and so is a `sort` parameter
Wagon does not read. A misspelt key is not an extra — it is a condition that was
dropped:

```
{"bool": {"mst": [...]}}
```

`mst` is one letter from `must`. Every list comes out empty, and a `bool` with
nothing in it matches the whole index. Answering that with results and a note
would mean returning every document you own and calling it a success, so it is
a 400 instead.

The same goes for a setting that is spelled right and not implemented: `slop` on
a `match_phrase_prefix`, or a `format` Wagon cannot read.

A few settings are accepted without being acted on, because none of them can
make the answer wrong: `adjust_pure_negative`, `rewrite`, `fuzzy_rewrite`,
`max_expansions`, `cutoff_frequency`, `lenient` and
`auto_generate_synonyms_phrase_query`. The rewrites and
limits trade completeness for speed, and Wagon always finds every match. `_name` is accepted and noted:
`matched_queries` is not returned. `sort` reads `order` and `missing`, where
`_last` is the default and `_first` goes with an ascending sort. `mode` and any
other `missing` would change which documents come first, so they are refused
rather than accepted and ignored.

## Checked against OpenSearch itself

CI starts an OpenSearch and asks both the same few thousand random searches with
[`scripts/compare-opensearch.py`](../scripts/compare-opensearch.py): queries,
sorts, aggregations and scores. The answers have to be the same. What it knows
to be different, and leaves out:

- **Every match of a `fuzzy`, a `match` with `fuzziness` or a
  `match_phrase_prefix` scores the same.** The same documents are found, but the
  exact word does not come before a misspelt one. Put a plain `match` beside it
  in a `should` to have that.
- A phrase with `slop` finds the same documents, and scores them by a formula
  that is close to OpenSearch's without being equal to it.
- Highlighting marks the words that were typed. It marks those of a phrase also
  where they stand outside it, and leaves out what a `prefix`, `wildcard` or
  `regexp` found and the words of a `filter`.
- Percentiles are estimates in both, and over few documents the two estimates
  are not equal.

## Which client to use

Any **OpenSearch** client, unmodified. CI drives `opensearch-py` through
[`scripts/check-clients.py`](../scripts/check-clients.py): create, index, bulk,
search, page, scan, update and delete.

Of the **Elasticsearch** clients, `elasticsearch-py` 7.17 passes the same
script. `elasticsearch-py` 8 does not start: it looks for a response header
that says the server is Elastic's product and raises `UnsupportedProductError`
without it. Wagon does not send that header, because it is not. Moving is usually
the import line, since the OpenSearch clients are forks of the 7.x ones:

```python
from opensearchpy import OpenSearch   # was: from elasticsearch import Elasticsearch
client = OpenSearch(["http://localhost:8080"])
```

A document sent without an id is given one, on `POST /{index}/_doc` and in
`_bulk`, and the answer carries it. `sort: ["_doc"]`, which every client's
`scan` helper sends, is answered in id order.

## Two answers at the root

A browser arriving at `/` wants the dashboard. An Elasticsearch client probing
the same URL wants the version banner, which is how it decides what it is talking
to. Rather than making one of them lose, the handler reads the `Accept` header
the client already sends: HTML to something that asked for HTML, JSON to
everything else.

The banner says `"distribution": "wagon"`, plainly, so anything that looks is
told what is really there. The version it reports is `7.10.2`, which is the API
generation implemented here -- down to `hits.total` being an object rather than
a bare number.

That number is not chosen to slip past anything. A strict client checks it:
`opensearch-ruby` accepts any distribution on a 7.x version and refuses anything
newer that is not OpenSearch itself, because a later number would promise
features that are not here -- runtime fields, the point-in-time API, kNN.
Claiming 8.x would be both a lie and a worse experience, because the client would
start sending requests Wagon has to refuse.

Wagon's own version is in the same banner, as `version.wagon_version`, but a
native client should not have to know that: `GET /v1` answers with the name,
the Wagon version and the API generation, in a shape that owes Elasticsearch
nothing. It is unauthenticated, like the probes — a client reads it to decide
what to send, which includes deciding how to authenticate.

---

## Migrating an index


Two things are true at once, and the second is the reason this page is long:

- Moving an index to Wagon is mechanical and the tooling does most of it.
- An OpenSearch snapshot cannot be loaded into Wagon, and no amount of work here
  would change that.

## Why a snapshot cannot be restored

An OpenSearch snapshot is a copy of Lucene's own files. Listing one shows
`.cfs`, `.cfe`, `.si`, `.fnm`, `.dvd`, `.dvm`, `.tim`, `.tip`, `.pos`, `.kdd`,
`.kdi`, `.kdm`, `.nvd`, `.nvm` — every one a Lucene codec format: BlockTree term
dictionaries, BKD trees for numerics, Lucene's doc-values columns, its compound
segment container.

Wagon stores postings and dictionaries through Tantivy, which uses sstable term
dictionaries and a different columnar layout, and shares none of those formats.
Reading a snapshot would mean implementing the Lucene codecs — a project the size
of the rest of this engine, which would then need to track Lucene's format
revisions forever. It is not planned.

What that rules out is restoring a backup. It does not rule out moving an index,
because the documents are readable from a running cluster.

## The move

### 1. Translate the mapping

```
curl -s localhost:9200/my-index/_mapping > mapping.json
wagonctl migrate schema mapping.json --name my-index --id-field id --out schema.json
```

The schema goes to standard output (or `--out`); the report goes to standard
error, so redirecting one cannot swallow the other. Pass `--strict` to exit
non-zero unless every field translated exactly.

The report is the point. It names every field that will not survive the move and
every one that survives with a difference. Nothing is guessed and nothing is
dropped silently, because a mapping translator that quietly approximates gives
you an index that builds, queries, and is wrong months later.

```
wagonctl index create my-index schema.json
```

### 2. Know what the report is telling you

**Dropped — these fields will not exist.**

| OpenSearch | Why |
|---|---|
| `nested` | Nested documents match independently of their parent. Flattening would change which documents match, silently. |
| `geo_point`, `geo_shape` | No geospatial support. |
| `ip` | No IP type; a `keyword` would not give you range or CIDR matching. |
| `dense_vector`, `knn_vector` | Supported. `dims` or `dimension` carries over, as does `similarity` (cosine, dot_product, l2_norm). `index_options` is reported as an approximation: Wagon builds one HNSW graph per sealed segment with fixed parameters, and the only knob is `num_candidates` on the query. |
| `*_range` | Range fields hold an interval per document; Wagon holds a value. |
| `completion` | Wagon does search-as-you-type with `search_as_you_type` on a text field instead, which you declare yourself. |

**Approximated — these exist, with a difference you must act on.**

*Dates.* Wagon takes epoch milliseconds and nothing else. OpenSearch returns
whatever was indexed, ISO 8601 by default. **Every date field needs converting as
the documents move**, which is why every date field is reported whatever its
mapping says.

*Analyzers.* Only analyzers registered with Wagon exist. A field mapped to
`english` or any other unregistered analyzer is translated to `standard`, and
tokenisation will differ — stemming in particular. Register a matching analyzer
before loading documents if recall matters.

*Multi-fields.* `title.keyword` is derived automatically in OpenSearch. Wagon has
no multi-fields, so it becomes an ordinary field, and **the migration has to fill
it with a copy of the parent's value**. Skip that and nothing fails: the field is
simply empty, and aggregating or sorting on it returns no buckets.

*Objects.* `author.name` stays `author.name` — dotted, flat, the same name your
existing queries already use.

### 3. Move the documents

```
./scripts/migrate-from-opensearch.py \
    --from http://localhost:9200/my-index \
    --to   http://localhost:8080/v1/indices/my-index \
    --schema schema.json --dry-run
```

`--dry-run` reads one batch, prints the first converted document and writes
nothing — run that first and look at what it is about to send. Drop the flag to
move the index; it scrolls the source, converts, writes through `_bulk`, and
compares the counts at the end. It writes nothing to the source, and
re-indexing a document is idempotent, so a run that stops half way is safe to
repeat.

Any scrolling client will do instead. What matters is what happens between
reading and writing, and it is what that script does:

- Send the id as `"id"` in the document body. Wagon writes it into whatever field
  the schema's `id_field` names, so a source index keyed on `sku` still works —
  the value travels as `id`.
- Convert every date to epoch milliseconds.
- Copy each text field into its `.keyword` twin.
- Drop the fields the report said were dropped, or the write is rejected.

```
{"op":"index","doc":{"id":"A1","title":"Red Shoe","title.keyword":"Red Shoe","created":1768471200000}}
```

One line per operation. `?refresh=true` makes the batch searchable immediately;
leave it off for a bulk load and commit at the end.

Before you move anything, size the machine you are moving onto:
[sizing.md](sizing.md) has the memory, disk and CPU measured against
OpenSearch on the same corpus.

### 4. Check before cutting over

Index both, query both, compare. `scripts/parity/run.sh` does exactly this — it
is how this engine is tested against OpenSearch, and it is the same question you
are asking. See [CONTRIBUTING.md](../CONTRIBUTING.md).

## What you give up, and what you gain

Giving up: nested documents; geospatial; vectors; Painless beyond what a
scoring script can say (no loops, no mutable state — the table above has the
list); and the parts of the query DSL [FEATURES.md](../FEATURES.md) lists as
absent. Outside Kubernetes you also give up automatic failover: the engine
will not promote a copy on its own, and only the operator may (see
[replication.md](replication.md)).

Gaining: one process to run, counters that update in place without a reindex,
ranking expressions compiled rather than interpreted, and the latency in
[benchmarks.md](benchmarks.md).

Whether that trade is a good one depends entirely on whether the list above
contains something you use. Read the report the translator gives you — it is
the honest answer for your mapping, which this page cannot be.
