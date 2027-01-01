# Changelog

Versions are about what the engine can be trusted to do, not how much was
written. Each entry says what changed, what it costs, and what is still not
there — the last of those being the part a version number alone never tells
you.

## 2.0.1 — 2026-12-30

Repairs only. **Upgrade if you keep copies of an index on other nodes**: 2.0.0
could lose acknowledged writes there while fields were being added. Nothing on
disk changes, and nodes can be upgraded one at a time.

Requests with options that were ignored may now be answered 400. Each of them
was getting something other than what it asked for.

### Writes that a copy missed, or that were lost with their leader

Found by killing nodes while documents were adding fields to an index of one
shard. All of these need an index with copies, so a single node is not affected.
Each has a test that fails without its fix.

- **Adding a field threw away log that the copies had yet to be sent.** They
  were then sent the whole shard, and until it arrived, acknowledged writes were
  on the leader alone. Killed in that moment, it took them with it. The leader
  now keeps its log until every copy that answers has it.
- **A copy could go back to older fields**, when two pushes from its leader
  overtook each other. It then dropped documents with the newer field and
  counted them as applied, so nothing noticed. A copy no longer goes back, and
  checks the fields at the moment it applies a write.
- **A document fetched by id came from the copy on the node that was asked**,
  even with the leader up, and so did `_mget`, counters and a search with a
  routing key. A copy that was behind answered with an older version. They go
  to the leader now, and to a copy when it does not answer.
- The first writes to a new index, sent side by side, could fail on a copy with
  "No such file or directory" while the client was told they were done.
- While an index was being opened again for a new field, it was missing from the
  list of indices. A node told to take over for another at that moment answered
  404.

**If you added fields to a replicated index under 2.0.0 or earlier**, a copy may
have dropped documents, and upgrading does not find out. Restore certainty by
replacing the copies: stop a node that only holds copies of the index, move
`indices/{index}` in its data directory out of the way, and start it again. It is
sent everything from the leader.

### A delete that was told to stop early, and did not

**`_delete_by_query` ignored `max_docs`** and `routing`, in the body and on the
URL, and deleted every document the query matched. It now refuses whatever it
does not read, before it deletes anything, and honours `refresh`. Options that
only say how fast to go, such as `slices` and `scroll_size`, are still taken.

The same for two more routes. `_reindex` copied whole documents when asked for
part of them with `source._source`, and all of them for one `slice`. `_count`
counted the whole index where `query` was misspelt.

### Search options that change which documents come back

**`collapse`, `rescore`, `knn` beside `query`, `slice`, `pit`, `retriever`,
`rank`, `indices_boost` and `search_pipeline` in an OpenSearch search body** were
skipped with a note in `wagon_notes`, and the hits looked ordinary. They are
refused by name, with what to send instead. Other keys Wagon does not read are
still answered with the note.

## 2.0.0 — 2026-12-29

The first release under the name Wagon, and nearly all of the rest is repair:
writes that could be lost, copies that were not copies, requests that stopped
the server, and searches that OpenSearch answers differently. Major rather than
minor because names you depend on changed, some correct requests get another
answer, and settings that used to be ignored are refused.

Before upgrading, take a backup and read
[Kaus is Wagon now](#kaus-is-wagon-now) and
[Upgrading with Helm](#upgrading-with-helm). An index does not have to be built
again, except where it holds dates before 1677 or after 2262.

### Writes that were acknowledged and then lost

Found by cutting the power under a node repeatedly, by filling its disk, and by
changing who leads a shard. Each has a test that fails without its fix.

**Adding a field wiped every counter in the index** and set every document back
to version 1. It happened through `PUT /{index}/_mapping`, and through any
document sent to an Elasticsearch route with a field the index did not have.
Writes that arrived during the rebuild were lost too, and so were documents a
capped document cache had evicted. Counters lost this way are not recoverable
from the index; a backup from before the change has them.

**After a power cut:**

- An index created shortly before could be gone, documents and all.
- A snapshot could cover writes the log had not yet synced. New writes then took
  the offsets of the lost ones, were acknowledged, and were dropped.
- The alias and template files could come back empty.

**On a full disk**, half a record was left in the log and every record after it
was unreadable at the next start. A write that does not fit is now refused and
leaves nothing behind. After a failed fsync the log takes no more writes until
the node is restarted, because the kernel may have dropped what it could not
write.

**When a shard changed leader:**

- A copy that was promoted lost the shard's counters, and its documents could be
  found and not fetched by id.
- A copy whose own log had already been trimmed could not be promoted at all.
- A node leading a shard for the second time replayed its first leadership over
  what had been written since.
- With replication through a bucket, a new leader's generations could sort below
  the old leader's, and readers of the bucket ignored them.

**Otherwise:**

- A snapshot copied the index directory while merges went on changing it. Now
  and then it failed with "No such file or directory", and it could name a
  segment it did not hold, which nobody would see before restoring it. It now
  takes the files of one commit and nothing else.
- An on-demand snapshot or backup of a sharded index released log that other
  shards still needed.
- A restored backup whose name sorts after `snap-`, such as `weekly`, came back
  over everything written since at each restart.
- `delete_by_query` left the counters of what it deleted, for the next document
  with the same id. Replayed, it read `now()` as the time of the replay.
- An `update` with an `upsert`, replayed with no snapshot, was applied twice.
- A `_bulk` on an index with a routing field ran deletes by id last, whatever
  their place in the request.

Deleting an index is now all or nothing across a crash, and no longer races with
the merges it interrupts. A damaged alias or template file is reported and set
aside, where it used to be read as empty in silence and then overwritten.

### Copies that were not copies

Found by killing the nodes of a three-node cluster one after another while
clients write, which `scripts/failover.py` does and CI now runs.

- **A document that added a field was dropped by every other copy**, in silence.
  The field was added on the node that was asked and nowhere else, so the
  document was gone if the leader was. Fields are now added where the index is
  led, and the copies have them before the document.
- **Taking over one shard lost recent writes to the others.** The node opened
  the whole index again, and what its other copies had been sent since their
  last snapshot was in no log of its own.
- **A node that was replaced while it was down came back leading.** It took
  writes and acknowledged them, and no other node saw them. It now asks before
  its first write, and steps down.
- **A copy that missed more than the leader's log goes back never caught up.**
  The same was true of a node that had led the shard before, and of a copy of an
  index that was deleted and made again. The leader now sends the whole shard,
  in the background and without waiting for a write.
- A promotion could fail, or go back to an old log, when a scheduled snapshot
  came at the wrong moment.
- A reader of a replication bucket closed the index, and left it closed, when
  the leader added a field.
- `POST /v1/_cluster/promote` did not pass the caller's credentials on, so with
  credentials on the other nodes were never told.

The first start of this version sends every copy again, once. An older leader
gave no sign of having a copy that had dropped documents.

### Moving a shard

Found by moving shards between three nodes while clients write and nodes are
killed, which `scripts/move_shards.py` does and CI now runs.

- **Two moves of one index at once could undo each other.** Both answered 200,
  and the shard whose move was forgotten went back to the node that had given it
  up, without what was written meanwhile. The second is now refused with a 409,
  and so is a promotion while a move runs.
- **A shard that returned to a node was given its old writes again**, if the
  node had only copies of other shards in between. Counters counted twice.
- **No shard that took more than 30 seconds to copy could be moved.** The node
  driving the move stopped waiting. It now waits for as long as the other one is
  up.
- A move could not finish if the node it was to went on taking many writes to
  its other shards during the copy.
- A move given up after the copy left an index on the target that said it led
  the shard, and other nodes could come to believe it.
- A copy that ran for over ten minutes outlasted the refusal of writes on the
  source, and what was written after that was not in it. The refusal now lasts
  as long as the move, and is checked before the shard changes hands.
- If the node driving a move was stopped, or its client hung up, writes were
  refused for ten minutes. The source now asks, and takes them again in seconds.
- A node that was down while its last shard was moved away came back leading it,
  and took writes that no other node saw.

Every node has to run this version before a shard can be moved.

### Search hits without a document

**A document deleted since the last refresh was found and came back without its
`_source`**, which breaks a client that reads it. It now comes with the fields
the index stores.

### Requests that stopped the server, and answers that were wrong

Found by `scripts/malformed.py`, which sends requests that are almost right and
which CI now runs. A request that goes wrong inside the server is now answered
with a 500 and blocks nobody else, where one such failure used to close the
connection and could leave a lock that no later request got past.

- **An index with a mistyped `number_of_shards` took the whole process down.**
  An index can now have 1,024 shards, as in OpenSearch. One that already has
  more still opens.
- **An index template whose `settings`, `mappings` or `aliases` was not an
  object** was accepted, and no index could be created until the next restart.
- **A date before 1677 or after 2262 sorted and matched as some other date.** A
  "never expires" of year 9999 came out as 1816. It now counts as the nearest
  date the index can hold, so it sorts last. `_source` was right all along.
  Documents already in an index have to be sent again.
- A date thousands of years away, or a histogram over numbers near the largest a
  `long` can hold, could be answered wrongly or never.
- `exists` on `_id` was a 500. It matches every document.

### The same answers as OpenSearch

Found by `scripts/compare-opensearch.py`, which asks Wagon and a real OpenSearch
the same random searches. CI runs it now, and the answers have to be equal. Each
of these was answered without a word and differently.

- **Which documents are found.** `"gte": 1.5` on a whole-number field was read as
  1, and so was `"term": 1.5`. `"gt": "2024"` on a date skipped the whole year,
  where OpenSearch takes a year or a month alone for its first day. `AUTO`
  fuzziness allowed a typo in words of two letters, and `fuzzy` did not default
  to it. A `term` on an instant of a date found the others of its second too, and
  a `regexp` took `<`, `&`, `~`, `@`, `#` and `"` for plain characters where they
  are operators of Lucene's. Those are refused now unless escaped or turned off
  with `"flags": "NONE"`. A `range` on a boolean field was a 500.
- **What comes first.** Documents without the field came first in an ascending
  sort; they come last, or first with `"missing": "_first"`, which was refused.
- **Scores.** A `term` on a number or a date and `terms` on anything are worth 1
  however rare the value is, and a `bool` with only `must_not` is worth 0. The 1
  of a clause that every document matches was lost beside other clauses. A
  `boost` around a `script_score` or `rank_feature` was ignored. A
  `function_score` with a single `weight` and `score_mode: avg` came to 1.
- **Shape.** `_score` is null where hits are sorted by something else. Buckets
  carry `key_as_string` for dates and booleans, whose key is 0 or 1, and `terms`
  says how many documents its buckets leave out in `sum_other_doc_count`.
  `_source` takes patterns such as `o.*`.
- **Histograms.** Values below zero fell in the bucket above theirs, and an
  `interval` with a fraction was cut to a whole number. It is refused.

- **Writes.** `PUT /{index}/_doc/{id}?op_type=create` replaced the document it is
  there to protect, and so did `op_type` on a bulk line. A mapping that gave a
  field another type was acknowledged and changed nothing; it is refused. An
  `upsert` beside `doc` in an `_update` was ignored, and the update answered 404.
  `pipeline`, and `version` on a bulk line, were read past and are refused. A
  write that creates a document answers 201, and a delete carries its `_version`
  and `_seq_no`, which some typed clients require.

- **Conditional writes.** A document that was deleted and made again started its
  numbers over, so a writer that had read the first one matched the second with
  `if_seq_no` and overwrote it. `_seq_no` now never comes back to a number it had
  and is no longer the same as `_version`. Send back the `_seq_no` you read.
  `if_version` on `/v1` still compares the count of revisions, which does start
  over.

The scoring and the fractions hold for `/v1` as well. An index does not have to
be built again.

### Stopping

- **One client could keep a node from stopping**: by sending half a request, or by
  not reading its answers, over HTTP or the socket transport. The node was then
  killed without its last commit and snapshot, which made the next start slower.
  Connections now have 30 seconds to finish.
- **With TLS, requests that were running were cut off** when the listener closed.
  They are let finish, as they are without it.
- The socket listener took a whole core for as long as the node was out of file
  descriptors.

### Upgrading with Helm

**`helm upgrade` to a new chart version was refused**, because the volume claims
carried the version as a label and Kubernetes does not let a claim template
change. The label is gone. Going from an earlier version to this one, delete the
StatefulSet first with `kubectl delete statefulset <name> --cascade=orphan`,
which leaves the pods and their data running, and then upgrade.

### Large requests

**A request body over 2 MB was refused** with a 413 on every route, `_bulk`
included. The limit is now 100 MB, which is what OpenSearch has.

### OpenSearch settings that were accepted and ignored

Many settings of an OpenSearch query were read past in silence, and the request
was answered with the documents of a different query. Each is now honoured or
refused by name.

**Honoured:** `minimum_should_match` in `match` and `multi_match`, and its
conditional form; `multi_match` of type `phrase`, `phrase_prefix`,
`cross_fields` and `bool_prefix`; `analyzer`, `zero_terms_query`,
`prefix_length`, `fuzzy_transpositions` and `AUTO:low,high`; `time_zone` and
`format` on a `range`; `max_boost`, every `score_mode` and `boost_mode`, and
more than one function beside a script in a `function_score`; `boost` on
`exists`, `ids`, `knn` and `match_all`. The native query language has the same,
under `minimum_should_match`, `kind`, `slop` and `options`.

**These answers change:**

- `"lte": "2024-01-31"` on a date includes the 31st, and `"gt"` starts after it.
  Both used to mean its first millisecond. A `term` on a date finds the whole
  day. The native API still reads a date as the instant it starts.
- A range over a fast date field is exact to the millisecond. Bounds were cut to
  the second.
- `boosting` multiplies by `negative_boost`, which it now requires. It used to
  *add* to the score of what it was meant to demote.
- `score_mode: first` takes the first function whose filter passes, and not the
  first in the list. With `sum`, a document no filter passes keeps its score
  and is not given 0.
- In a `function_score` filter, a field with several values matches on any of
  them, and a `should` beside a `must` is optional.
- `minimum_should_match` above the number of clauses matches nothing.
- `operator: and` counts a word and its synonyms as one word.
- A date with an offset such as `+05:30` is converted and no longer refused, and
  one that does not exist, such as 30 February, is refused.

**Refused:** any setting a clause does not have, so a misspelt one is a 400. If a
query of yours starts failing, it was not doing what it said.

**Reported** when an index is created: `copy_to`, `normalizer`, `similarity`,
`null_value` and any other mapping setting that is not carried over.

### Kaus is Wagon now

The project, its server and everything around them are renamed. `kausd` is
`wagond`, `kausctl` is `wagonctl`, the images are `ghcr.io/wagonse/wagond` and
`ghcr.io/wagonse/wagon-operator`, the chart is `wagon`, and the repository is
[wagonse/wagon](https://github.com/wagonse/wagon). Releases up to 1.7.0
below are left as they were written.

**A data directory from 1.7 opens as it is.** The write-ahead log, the vector
graphs and two internal columns keep the old name on disk, because renaming
them would have orphaned every existing index. These are still accepted too:

- `KAUS_*` environment variables, with a warning naming the ones that were
  read. A `WAGON_*` variable wins where both are set.
- `kaus` as the key for `id_field`, `routing_field` and `shard_nodes` in an
  Elasticsearch create body or an index template, including templates already
  stored, and as a script `lang`.
- the header nodes mark forwarded requests with, so a cluster can be upgraded
  one node at a time.

**What needs a change on your side:**

- Images up to 1.7.0 are at `ghcr.io/wagonse/kausd` and
  `ghcr.io/wagonse/kaus-operator`. The `ghcr.io/kaus-search/` address is refused,
  so change it even if you are not upgrading yet.
- Container volumes mount at `/var/lib/wagon`. If the only data is at
  `/var/lib/kaus`, `wagond` refuses to start and says so, instead of coming up
  empty.
- Metrics are `wagon_*`. Dashboards and alerts need the new prefix.
- `kaus_notes` in responses is `wagon_notes`, and `version.kaus_version` and
  `version.distribution` in `GET /` follow.
- With a shared Kafka log and no `--kafka-topic-prefix`, the default is now
  `wagon`. Set it to `kaus` to keep reading the topics you have.
- Log filters name crates: `kaus_api=debug` is `wagon_api=debug`.
- The operator's kind is `WagonCluster` in the group `wagon.sh`. It does not
  see `KausCluster` objects.

[Moving from Kaus](docs/deployment.md#moving-from-kaus) has the steps for
Docker, Helm and the operator.

### Revenue per month, and `sum` where a client looks for it

`range` and `date_histogram` buckets hold aggregations of their own, as `terms`
buckets do, so a total or an average per month is one request. A month with no
documents carries them too. A `filter` inside such a bucket is refused, as it is
inside `terms`; put it outside.

`min`, `max`, `avg` and `sum` on the Elasticsearch surface answer with a
`value`. They answered with a whole `stats` and no `value`, which is the only
key a client reads. The `stats` keys are still there.

A document is counted once in a bucket, however many of its values fall there.
`range` counted every value, and `terms` and `date_histogram` counted a document
twice when it left a bucket and came back, as `["a", "b", "a"]` does. **Counts
over multi-valued fields can be lower than before.**

Sub-aggregations under a metric, such as `stats` or `value_count`, are refused.
They were dropped without a word.

### Buckets of a month, and which percentile a value is

`date_histogram` takes `calendar_interval`: a minute, hour, day, week, month,
quarter or year. It was refused because a month has no fixed width and Wagon was
said to have no calendar, which it did, for date math. `time_zone` takes `UTC`
or a fixed offset. A named zone is still refused, because most have two offsets
a year.

`percentile_ranks` answers which percentage of values is at or below each of
those given. The migration guide already listed it.

`percentiles` wrote its keys to one decimal place, so asking for 99.99 and 100
returned one answer under `100.0`. Keys are the number in full now.

### Stop words, and analyzers from `settings.analysis`

An index can define an analyzer that drops stop words: `stopwords` beside
`synonyms` in the native schema, holding words or a list by name
(`_english_`). It is opt-in. The built-in language analyzers still keep every
word.

`settings.analysis` in a create-index body was ignored, so a field naming its
own analyzer got `standard` and a note that did not say why. Definitions made
of the `standard` tokenizer, lowercasing, stop words, a stemmer and
single-word synonyms are built now. Any other says what stopped it.

`_analyze` refused an index's own analyzers as unknown. It runs them.

### "Did you mean"

`POST /v1/indices/{index}/_suggest`, and `suggest` with a `term` suggester in an
Elasticsearch search body, return the terms an index holds within one or two
edits of each word of a text. On an index spread across nodes the frequencies
are added up first. `phrase` and `completion` suggesters are refused by name;
`suggest` used to be ignored with a note.

### Templates made of parts, and a shard count that was ignored

`/_component_template` registers a piece of an index template, and
`composed_of` names the pieces one is made from. `composed_of` used to be
accepted and ignored, so an index born from such a template was missing
whatever its pieces declared. A name that is not registered is an error now.

`{"settings": {"number_of_shards": 4}}` made one shard. Only the spellings with
`index` in them were read. All three are.

### `/readyz` said recovery was covered when it was not

`checkpoint` in `GET /readyz` was the writer's live offset and the current
time. Both look like a snapshot's offset and age, so an index that had never
been snapshotted reported a snapshot taken a moment ago that covered
everything, and the dashboard repeated it as fact (#50).

It is now what the last published snapshot of each shard covers. `taken_at` is
the oldest of those, and `null` when there is none; a new `replay` counts the
events a restart would read back from the log. **A client that parses
`taken_at` as a plain integer has to accept `null`.**

`wagon_search_duration_seconds` was recorded from a whole number of
milliseconds, so a search faster than one was recorded as zero (#51). It is
the measured time now, taken on the node that answered the request.

An index whose `id_field` is not `id` refused the documents its own schema
describes on the native write routes: `{"sku": "s1"}` was "missing field
`id`". `_doc`, `_bulk` and `_update`'s `upsert` accept the declared field, and
still accept `id`.

### The dashboard rendered cleanly and said things that were not so

Eight of them, found by one person using it (#52 to #59): token slices cut by
UTF-16 unit instead of byte, which garbled every non-ASCII sample; two views on
the page at once after a quick tab switch; Overview polling forever after it
was left; editors holding the previous index's document; a ranking run compared
with a run that did not exist, and not compared when the mode changed; an `id`
field invented for an index that calls it something else; a caption outside its
card; and a footer that said "single node" whatever the deployment. The footer
now gives the selected index's placement.

The dashboard had no test of any kind. `scripts/dashboard-check.mjs` drives it
in a browser in CI, and every check in it fails against the previous dashboard.

### An aggregation across nodes came back empty

A search over an index split between nodes merged the hits of every node and
nothing else, so its aggregations were missing from a 200. An explicit sort and
`_count` were refused, with an error saying they could not be merged correctly.

All three are answered now, and exactly: `terms` over four shards on two
machines gives byte for byte what one shard gives. Each node sends its
aggregations before they are cut to `size`, which costs bandwidth in proportion
to the field's distinct values. **While a cluster is being upgraded**, such an
aggregation is an error until every node runs this version. Collapse, cursors
and scroll still need a routing key.

Found on the way: `top_hits` inside an aggregation reported as its total however
many documents a buffer held, had no `_source` on a sharded index, and ranked by
nothing when the search was sorted by a field. A node that refused a request as
malformed was treated as a node that was down. Named queries on a cluster with
credentials did not pass them on.

### A request about one document worked on one node

Bulks and searches were sent to the nodes holding the shards. A write, read,
update or delete of a single document was not, on either surface: on an index
split between two nodes about half of them were refused, by the id. They go to
the right node now and its answer comes back unchanged.

Four more things were behind it, all on an index spread between nodes:

- **A single write sent to a node holding a replica was tried on the replica**
  and came back as a 500 about a gap in the write log. It goes to the primary
  now, as do the lines of an Elasticsearch `_bulk`, and a replica refuses a
  write that reaches it anyway, naming the node to ask.
- **A forwarded `_bulk` line lost its `if_seq_no`**, so a write meant to be
  refused if the document had moved was not. A forwarded `update` line lost the
  wrapper round its document and was refused.
- `_refresh` refreshed the node it was sent to and no other.
- The native `_mget` panicked on a node holding some of the shards.

An index with a `routing_field` still refuses a read, update or delete by id
alone, because the id does not say where the document is.

`GET|POST /_mget` and `/{index}/_mget` are on the Elasticsearch surface, where
the site already said they were.

### The sample feed emptied itself after a month

`examples/home-feed-query.json` decayed scores by age and dropped anything under
`min_score: 1e-06`, and the demo corpus has fixed dates. In late
December 2026 its oldest posts began to fall under that floor, and in time all of them would
have: the first query a newcomer runs would have answered with nothing. The
floor is gone from both feed examples, since the sort already puts old posts
last.

### Three search keys that did nothing

`search_after`, `min_score` and `post_filter` were read by nothing and
mentioned in `wagon_notes`. A walk with `search_after` got the first page for
ever; the other two got documents they had excluded. They work, on both
surfaces, on one shard and across nodes.

`min_score` on a native `script_score` had the same fault in a smaller place: a
search sorted by a field does not compute scores, so the floor was compared with
a number that was not the document's score, and let everything through.

### Clients work as they come

`POST /{index}/_doc` and `_bulk` give a document an id when it has none, as
OpenSearch does; they were a 400. `sort: ["_doc"]`, which the `scan` helper of
every client sends, was a 400 too, so nothing that exported an index with one
ran. `scripts/check-clients.py` drives `opensearch-py` through the calls an
application makes first, in CI. [docs/opensearch.md](docs/opensearch.md) says
which clients to use, and why Elastic's 8.x Python client refuses.

`docker compose up` pulls the published image, as the README always said. It
used to compile the engine. `docker-compose.build.yml` still does.

### The Helm chart installed a wagond seven releases old

`helm install wagon deploy/helm/wagon`, the command `docs/deployment.md`
gives, rendered `ghcr.io/wagonse/wagond:1.0.0`. `values.yaml` leaves
`image.tag` empty and the template reads
`default .Chart.AppVersion .Values.image.tag`, so the chart's `appVersion`
alone decides the tag, and it had sat at 1.0.0 since it was written while
the engine went to 1.6.7.

The install did not fail, which is the worst part. 1.0.0 is a real
published tag, so the pods came up, the cluster answered searches, and the
engine serving them was seven minor releases behind -- without the write
path fixes in 1.7.0, so a documented Helm install was running the three
data-loss bugs this release exists to fix.

Nothing could have caught it. `scripts/check-operator-image-tag.sh` checks
the operator Deployment, the README and every example, and was written
after exactly this class of drift, but it never looked at the chart. The
chart job in CI installs with `--set image.repository=wagond
--set image.tag=ci`, so the default is overridden before it is ever
exercised: the one test that runs the chart on a real cluster could not
see the bug by construction.

`appVersion` and the chart version are 1.7.0, and the check now covers
both, plus the tag a plain `helm template` actually renders -- so it still
bites if the template changes how it picks the tag. Reverting either pin
fails the check.

The kustomize manifests were checked for the same drift and have none:
they carry no image tags of their own and inherit the operator Deployment's.

## 1.7.0 — 2026-12-21


Minor rather than major, deliberately, though several entries below change
behaviour. **No correct request changes its answer.** Everything that
starts failing was already failing: a body sending `order` was already
sorted by the default, a field declared `stored: false` was already being
returned against its own mapping, and a search narrowed with `?q=` was
already answering with the whole index. The change is that the failure is
now visible. Raise it to 2.0.0 if you would rather be strict about the
rule than about what it protects.

Two places where that rule is strained, stated rather than glossed. A
`_bulk` carrying a misspelt `?refresh` used to index the batch and skip
the refresh; it is now refused and writes nothing, so a caller who had
that typo and did not care about the refresh loses a write that used to
land. And `WriteOp::Update`, `WriteOp::Delete`, `BulkOp` and the
`IndexSink` trait all changed shape, which breaks code built against this
workspace as a library. No crate here is published to crates.io -- the
release is binaries and images -- so that reaches people building from
source and nobody else.


### Breaking: a key the server does not read is now an error

Until now it was dropped in silence. The request was accepted, the
response looked right, and the option you asked for simply did not
happen. Every wire-format bug found in this project has been that shape:

- `sort` reads `desc`. Elasticsearch spells it `order`. Sending `order`
  sorted by the default and said nothing. The docs call this the most
  dangerous trap in the API, which it was, because the only way to find
  it was to notice the results were wrong.
- `const_score` reads `boost`. Sending `score` returned 200 with every
  hit scored 1.0 -- in the one query whose entire purpose is to set the
  score.
- `term` ignored `case_insensitive` until this release, answering
  case-sensitively with no indication it had not done what was asked.

A request body now names the key it does not recognise and lists the ones
it does. This also brings Kaus closer to Elasticsearch, which refuses an
unknown key in a search body rather than ignoring it.

**The persisted formats stay lenient, deliberately.** The write log
(`WriteOp`, `UpdateOp`, `CounterOp`) and the stored mapping
(`IndexSchema` and everything inside it) are read back from disk, and a
key written by a newer version must leave an existing index openable and
an existing log replayable. Refusing there would turn a typo-catcher into
a way to lose data on a downgrade. So the mapping is checked at the HTTP
boundary instead, where the JSON is still a request and nothing has been
written: `PUT /v1/indices/{name}` now refuses an unknown key at the
schema level, on a field, on a counter and on an analyzer, and checks
field options against the field's own type, so `"analyser"` for
`"analyzer"` and `dims` on a keyword are both named rather than dropped.

The first thing the check caught was this repository's own test suite:
`crates/kaus-api/tests/scroll.rs` had been sending `{"field": "id",
"order": "asc"}` for as long as it existed. The key was dropped, the sort
fell back to its default, the default happened to be the same ascending
order, and seven tests passed for the wrong reason.

Two notes on scope. `FieldDef` itself cannot carry the check -- its type
is `#[serde(flatten)]`, which serde cannot combine with
`deny_unknown_fields` -- so its type-specific options are covered by the
boundary check instead. And the Elasticsearch-compatible API is
unaffected: it builds a `SearchRequest` in Rust rather than deserializing
one, and goes on reporting unknown keys through `kaus_notes` the way an
ES client expects.

If you were relying on the old behaviour to pass extra keys through, the
error names each one.

**`term` takes `case_insensitive`.** `prefix`, `regexp` and `wildcard`
have taken it since they were written; `term` declared no such field, so
the key was read off the request and dropped. The request was accepted and
answered with the case-sensitive match, which for the lowercased needle
anyone would send is zero hits and nothing to say why:

```console
$ curl localhost:8080/v1/indices/t/_search -d '{"query":
    {"type":"term","field":"tag","value":"alpha","case_insensitive":true}}'
{"total":0,"hits":[]}
```

It now reads the same folded subfield the other three do, found the same
way, so all four agree about what case-insensitive means and about which
mappings support it. A keyword needs `"lowercase": true`, which is what
writes the folded copy; without one the query is refused by name, as it
already was for `prefix`. Folding is skipped for a non-string value, where
it is meaningless rather than contradictory. The Elasticsearch-compatible
`term` reads the key too, as that API's own `term` does.

One place refuses it rather than implementing it: a `filter` aggregation
compiles to a lookup in a fast column, which holds the value as written
and has no folded twin. Refusing is the point -- answering
case-sensitively there would be the same silent wrong answer.

**`stored: false` now does what it says.** The flag has been in the mapping
since the first release, its documentation has always read *returned in
`_source`*, and it decided nothing at all on the read path. The server
accepted it, recorded it, echoed it back from `GET /v1/indices/{index}` —
and then every read handed back the whole stored body, unstored fields
included:

```console
$ curl -XPUT localhost:8080/v1/indices/probe -d '{"id_field":"id","fields":[
    {"name":"id","type":"keyword"},
    {"name":"body","type":"text","stored":false}]}'

$ curl localhost:8080/v1/indices/probe/_doc/d1
{"found":true,"version":1,"source":{"body":"secret text","id":"d1"}}
```

That is the worst shape this particular bug can take. A field is marked
unstored precisely so it will not appear in a response — a value kept only
so it can be matched on — and the server agreed in writing and returned it
anyway, with nothing in the response to say the instruction had been
dropped.

The document store keeps bodies whole on purpose, because `_update` rebuilds
a document from one, so the flag is now applied where bodies become
responses: search hits, `top_hits`, `GET /_doc` and `_mget`, in both the
Tantivy and in-memory engines. The field stays searchable, which is the
whole point of indexing something you do not store.

One thing to know: if you set `stored: false` on an earlier build and
counted on it, your responses contained the field; check what you were
serving. (`stored: false` not surviving `_update` was the other half of this
and is fixed in this release too — see below.)

**`multi_match.fields` takes `["title", "body^2"]`.** It took a list of
objects and nothing else, so the first multi-field search anyone migrated
from Elasticsearch — which is where the caret spelling comes from — was
refused at the parser:

```console
$ curl localhost:8080/v1/indices/t/_search -d '{"query":
    {"type":"multi_match","fields":["title","body^2"],"text":"x"}}'
{"error":{"type":"bad_request","message":"bad request: search request:
  invalid type: string \"title\", expected struct FieldBoost"}}
```

That error describes an internal type, not the mistake, and the mistake is
only a difference in spelling. All three forms now parse and mix freely in
one array: `"title"` is the field at boost 1.0, `"title^2"` is the field at
boost 2.0, and `{"field": "title", "boost": 2.0}` is what Kaus already took.

Two deliberate edges. The split is at the **last** caret and what follows
must be a finite number, so `"title^tow"` is refused by name rather than
taken as the unboosted field — the compatibility routes used to do exactly
that, accepting the typo and dropping the weight, which is invisible in the
response. And a field name that genuinely contains a caret can only be
written as an object: `{"field": "a^2"}` is that field, the string `"a^2"`
is field `a` at boost 2. For the same reason every serialised form is the
object form, which is the only one of the three that round-trips every
field name — so a response or a stored named query reads back as what went
in.

The object form also stopped shrugging at a key it does not read:
`{"field": "t", "boostt": 3}` was a silent boost of 1 and is now an error,
as `deny_unknown_fields` on the query itself already made every other
spelling mistake.

**`_update` no longer drops a field declared `stored: false`.** The other
half of the flag, and the half that lost data rather than leaking it. A
partial update read the document back from the *index*, which keeps only
what it stores, so an unstored field was missing from the document the
update reindexed:

```console
$ curl -XPOST localhost:8080/v1/indices/probe/_update \
    -d '{"id":"d1","ops":[{"kind":"set","field":"title","value":"new"}]}'
{"index":"probe","id":"d1","result":"updated","offset":1,"version":2}

$ # `body` was `stored: false`, and was matching before the update.
$ curl localhost:8080/v1/indices/probe/_search \
    -d '{"query":{"type":"match","field":"body","text":"secret"}}'
{"total":0,"hits":[]}
```

200, the document still there, the field gone, and nothing in either
response to say so. It was intermittent as well: `get_document` answers
from the writer's uncommitted-write cache first and that cache holds whole
documents, so an update that followed its write inside one commit window
kept the field and the same two requests a commit later did not.

The update now reads the document store's body — the whole document,
unstored fields included, which is what the store keeps one for — applies
the ops to that and reindexes it. Refusing the update instead was the
alternative, and it would have been honest, but it would refuse a large
class of correct requests to protect a complete copy of the document that
the server already holds. `stored: false` stays a read-path rule, which is
where its documentation always put it.

Two things came with it. A capped document store (`--doc-cache-entries`)
hydrates an evicted record from the index's verbatim body rather than from
a typed reconstruction, because the reconstruction is the lossy copy the
update is now reading the store to avoid. And an update writes the version
and the body into the index the way an ordinary write does; it wrote
neither before, so under a cap a document was rebuildable until the first
time it was updated and afterwards answered

```console
document `target` was evicted from the store and the index holds no
version for it, so it predates the version column
```

on a later, unrelated read. `KausIndex::update_doc`, the entry point an
embedder gets with no document store beside it, is unchanged and still
reads the index: there is nothing else for it to read, and it says so.

### The HNSW graph is switched on

It has existed since 1.4.0, been measured since then, and could be saved
and loaded since 1.6.0. What was missing was the two halves that make it a
feature rather than a data structure: building it when a segment is sealed,
and routing `knn` through it.

Both are here. A commit that produces a segment of at least 1,000 vectors
hands it to a thread of its own, which builds a graph and writes it to
`<index>/hnsw/<segment>.<field>.hnsw`. A `knn` clause then walks the graph
of any segment that has one and scans the rest.

**The commit does not wait for it.** A graph takes seconds to minutes, and
`wait_for_commit` is on the request path. Until the build lands, `knn` on
that segment scans, which is exact — so the only thing a slow build costs
is latency, never an answer. That is the rule the whole feature is built
around, and it holds for a graph that is missing, truncated, from a format
this build does not read, or left over from a mapping that has since
changed: every one of them falls through to the exhaustive scan.

**`num_candidates` now does something.** It was refused by name, on the
grounds that an exhaustive search has nothing to tune. It is the graph's
`ef`: how wide a candidate list the search carries, which is the only knob
it has. It defaults to 128 and is ignored by a segment that is scanned,
because an exact answer has no recall to trade.

**The numbers, measured through the compiled clause rather than over the
graph on its own** — 50,000 clustered vectors of 64 dimensions, k=10,
recall against the exhaustive path on the same index:

| ef | recall@10 | graph | scan | |
|---:|---:|---:|---:|---:|
| 32 | 0.767 | 96 µs | 5,912 µs | 62x |
| 128 | 0.967 | 232 µs | 5,912 µs | 26x |
| 256 | 0.995 | 425 µs | 5,912 µs | 14x |
| 1024 | 1.000 | 1,471 µs | 5,912 µs | 4x |

(Re-measured after the quantisation entry below, which is why these differ
slightly from the figures this release first carried.)
[docs/vector-search.md](docs/vector-search.md) has the rest: 256 and 768
dimensions, uniform vectors as well as clustered, where the graph starts
beating the scan, and what deletes cost it.

### The graph holds `i8`

[Issue #43](https://github.com/Kaus-search/kausd/issues/43) asked for this
to be designed in rather than retrofitted, from a memory argument: a
768-dimension `f32` vector is 3 KB a document and the graph holds its own
copy on top.

Each vector in a graph is now one `i8` a dimension and one `f32` scale —
**per-vector, symmetric, max-absolute**, which is the scheme chosen because
cosine is scale-invariant and so is it: the scales cancel out of a cosine
entirely, so for the default measure the stored scale cannot bias a
similarity at all and the whole error is rounding. Per-dimension min/max,
a global scale and a zero-point were all rejected, with the reasons written
down beside the code.

The graph's candidates are **rescored against the full-precision fast
field** before they are returned, so a score a caller reads — and a score a
`script_score` multiplies a live counter by — is the exact similarity on
every path. `explain` says so.

**What it cost, measured against the exhaustive scan on the same index**
(ef=128, k=10, 200 queries, 50,000 vectors), not against the old graph,
because a loss the two of them shared would be invisible that way:

| corpus | dims | recall@10 before | after | graph file before | after |
|---|---:|---:|---:|---:|---:|
| clustered | 64 | 0.969 | 0.967 | 424 B/vec | 236 B/vec |
| clustered | 256 | 0.935 | 0.934 | 1,191 B/vec | 427 B/vec |
| clustered | 768 | 0.747 | 0.737 | 3,190 B/vec | 923 B/vec |
| tight clusters | 768 | 0.958 | 0.945 | 3,188 B/vec | 922 B/vec |

**And the effect nobody was looking for: the build is up to 18x faster.**
Most of a build is distances between nodes, each is now an exact `i32` dot
product over a quarter as many bytes, and a 50,000-vector segment of 768
dimensions went from 325 seconds to 17.5. A freshly sealed segment scans
for a much shorter time before its graph lands.

The on-disk format version is 2. A version-1 graph — any graph written by
1.6.x — is refused at the header and the segment scans until a merge
rebuilds it, rather than being decoded as though `Vec<f32>` were `Vec<i8>`.

[docs/vector-search.md](docs/vector-search.md) has the full tables, the
rescoring measurement with and without, and why it is on by default with no
knob. [docs/sizing.md](docs/sizing.md) is re-measured rather than
extrapolated, including 768 dimensions, which it previously guessed at.

**Still not there:** quantisation of the stored column. A `dense_vector`
fast field is still `f32`, and deliberately: it is the brute-force oracle
every recall figure above is measured against and the exact answer the
rescoring pass uses. Quantising it is a separate decision with a real cost
on the other side of it. The graph also still builds on one thread, where
hnswlib builds on many.

### A commit can make documents visible without making them durable

New, and **off by default**: `--index-sync on-demand` (`KAUS_INDEX_SYNC`)
takes the `fdatasync` out of a Tantivy commit, so committing costs what
sealing the segments costs and nothing more. This is the split Lucene makes
between `refresh` and `flush`, and it is the whole of
[issue #33](https://github.com/Kaus-search/kausd/issues/33).

Measured as an A/B of one binary against itself, one flag apart, 600,000
documents on one machine, seven interleaved repetitions, median: +7.5% at
4 shards, +19.3% at 8, +25.9% at 16. More usefully, the on-demand column
does not move with the shard count — 112,950, 105,349, 104,712 — which is
the behaviour OpenSearch has and Kaus did not.

**That machine was a laptop, and on Linux the change is worth four
percent.** macOS implements an fsync as `F_FULLFSYNC`, a full device cache
flush; Linux's `fdatasync` returns once the drive has the data and may leave
it in a volatile cache. The same A/B on a Linux Xeon (Standard_D16s_v5,
kernel 6.8) gives +3.6% at 1 shard, +4.7% at 4, +3.9% at 8 and +4.2% at 16 —
flat, so on Linux the fsync is not what makes indexing fall with the shard
count. It falls there by 3.6% from 4 shards to 16 with the fsync and 4.2%
without it, which is the same fall; on the laptop it is 20.9% with and 7.3%
without. That residual few percent is on both platforms and is not
explained. So the flag ships and the default does not change. Turn it on if
you have measured your own machine. See
[docs/throughput.md](docs/throughput.md).

What it is not is a durability trade. The fsync inside a commit was already
redundant: the live index directory is not recoverable state. A boot
replaces it wholesale from the newest snapshot, and a boot that finds no
snapshot replays the write-ahead log from offset zero, so nothing has ever
been read back out of it. What the fsync did buy, as a side effect, was that
the directory was always *openable* — an unsynced commit can leave
`meta.json` naming segments whose bytes never reached the platter, which is
not a stale index but an unreadable one, and a node that does not boot.

That is replaced by an interlock rather than by hope. An index committing on
demand writes a marker file beside its directory — fsynced, before Tantivy
is allowed to write a byte — and `kaus_index::discard_if_unsynced` deletes
the whole directory at boot when it finds one, *before* the snapshot restore
rather than after. The replay then rebuilds it, which it was going to do
anyway. One consequence worth knowing: nothing clears the marker, so a
restart of an on-demand index always discards and rebuilds and
`discarded_unsynced` is non-zero in the recovery log even after a clean
shutdown. A flag cleared on shutdown would be a promise made on a race with
the merge threads.

A shard this node *follows* ignores the setting and always commits durably.
Its events are in another node's log, so its directory is the only record of
what it holds, and the invariant above does not cover it.

`crates/kaus-server/tests/crash_recovery.rs` now writes the torn-directory
state by hand and checks that all 500 acknowledged documents come back.
Without the interlock the server does not start at all.

That is not a power cut, so one was arranged. `scripts/power-loss-test.py`
was pointed at a cloud VM and the power was cut under load five times, with
every earlier generation re-checked after each: 1500 of 1500 acknowledged
writes survived all five. The run that matters more is the control. The same
harness against the same machine with `--wal-sync never` lost 84 of 1200
acknowledged documents, and the missing ids were a contiguous tail -- the
unsynced end of the log. A test that cannot fail proves nothing; this one
fails when the promise is not kept, which is what makes the clean runs
evidence. `docs/throughput.md` has both tables.

### Seven wrong answers on the Elasticsearch write path, two of them losing data

Found by sending a running server the calls a migration makes on its first
day, rather than by reading the code.

**`update` replaced the document instead of merging into it.** Changing one
field deleted every field the request had not named, including fields
declared `stored: false`, and answered `"result": "updated"` with
`errors: false` and HTTP 201. A migration that bulk-loaded a corpus and then
touched one field per document destroyed the corpus and reported success on
every line.

**`create` overwrote an existing id.** It shared an arm with `index` and
passed no precondition, so the one action whose purpose is to refuse a taken
id accepted it. The client leaning hardest on `create` is one replaying a
bulk file after a partial failure; that replay silently discarded everything
written since.

Five more answered wrongly without losing anything. `_update/{id}` was routed
to the whole-document handler, so `{"doc": {...}}` came back as a 400
advising you to flatten a field called `doc` -- the update verb itself.
`doc_as_upsert` was parsed and dropped by an `.and(None)`, which is `None`
whatever the flag holds. `_version` was the literal `1` on every bulk item,
so optimistic concurrency read 1 for a document on its fifth revision.
Deleting an already-gone document failed the batch, where Elasticsearch calls
it `not_found` and leaves `errors` false. And the envelope middleware rewrote
every non-2xx into an error body, so a 404 from `GET _doc/{id}` lost its
`found: false` and arrived as `illegal_argument_exception` -- telling a client
that asked whether a document exists that its request was malformed.

`PUT|POST /{index}/_create/{id}` was not routed at all and is added, with the
privilege it needs. The router's own guard test caught that a route without an
entry in the privilege table is refused for everybody.

### Conditional writes, which were accepted and ignored

`if_seq_no` and `if_primary_term` are how every Elasticsearch client does a
safe read-modify-write. Nothing here read them. A stale writer holding a
version two revisions old overwrote the document and was answered
`200 "result": "updated"` -- indistinguishable from the response it would
have had if its precondition had held. No route reported `_seq_no` or
`_primary_term` either, so a client that wanted the guard could not reach it.

The native surface had the same omission. `WriteParams` has carried
`if_version` all along and only `_doc` read it, so `_update?if_version=` and
`DELETE _doc/{id}?if_version=` took the precondition and dropped it. The sink
trait's own doc comment had said what that costs since it was written:
"silently dropping a precondition turns a failed CAS into a successful
overwrite."

So `WriteOp::Update` and `WriteOp::Delete` carry `if_version`, as `Index`
already did, and the engine sink hands it to the document store -- the only
thing that can refuse one -- before the index is touched. A sink with no
document store rejects it rather than ignoring it. The field is
`#[serde(default)]`, so an existing log replays unchanged.

On the Elasticsearch surface `_seq_no` is the document's version and
`_primary_term` is always `1`. A sequence number in Elasticsearch counts
operations across a shard while a version counts revisions of one document;
there is one number here and it does both, and what a conditional write needs
from it -- a value that changes whenever the document does and can be handed
back -- it does. Both are reported on a get, on every single-document write
and on every bulk item.

Three things are refused rather than applied in part: half the pair, `create`
together with `if_seq_no`, and `version`/`version_type`. External versioning
decides which of two writes wins, so accepting it and ignoring it makes the
last writer win instead -- the outcome it exists to avoid.

### Query-string parameters that were read and dropped

`_search` read four keys and ignored the rest. Four of the ignored ones decide
which documents come back:

```
?q=title:alpha      every document in the index
?size=100           ten, the default
?from=20            page one, every time
?sort=n:desc        whatever order scoring produced
```

Each answered 200 with a well-formed result. `?q=` is the worst: a caller
filtering with a URI search was handed the whole corpus.

The body already had a guard against this one layer in -- `unknown_search_keys`
reports a top-level key the server does not read, because a typo there "turns
a filtered search into a match_all over the whole index". The query string had
no such guard.

`size`, `from` and `sort` are read from the URL now, with the body winning
where it sets the same thing. `q` is refused with a 400 pointing at the body:
it is a Lucene query string and there is no parser for one here, and
`query_string` in the body was already refused by name, so the two spellings
of one feature now answer the same way. **A query-string parameter the server
does not read is reported under `kaus_notes`**, so the next one says so by
itself.

The same sweep over the other read routes. `_count?q=` counted the whole
index, which is worse to meet than on a search because a count is read as an
answer rather than inspected; it is refused, and `_count` reports an unread
parameter too. `_delete_by_query?q=` was already harmless -- the route demands
a body -- but it failed with a JSON parse error about the empty body rather
than naming the problem. `GET _doc/{id}?_source=` did nothing: `?_source=title`
returned every field and `?_source=false` returned the body a caller had just
asked not to be sent, while `_source_includes` beside it worked.

And `_bulk` matched `refresh` against the three spellings that mean "refresh"
and let everything else fall through to none, so `?refresh=ture` indexed the
batch, left it unsearchable and answered 200. It is validated now, before the
first write, so a batch refused over its query string is a batch that was not
applied.

`_msearch`, `_reindex` and `_search/scroll` were audited the same way and
needed nothing. `_reindex` refuses unsupported body keys by name and refuses
`wait_for_completion=false` because there is no task API to report against; it
ignores other query-string parameters, none of which can change its result,
since the destination is searchable as soon as it returns.

## 1.6.7 — 2026-12-18


Two bugs in the operator install, both reported from a clean kind cluster.

**The quick start stopped halfway** ([#49]). The site showed one command,
which installs the *controller* and nothing else. Following it left a healthy
operator with nothing to reconcile — no StatefulSet, no Service, no
KausCluster — which reads exactly like a failed install:

```console
$ kubectl get svc -n kaus-system
No resources found in kaus-system namespace.
```

And the next step the docs pointed to could not work either, because all
three examples set `metadata.namespace: search` and nothing created it:

```console
$ kubectl apply -f operator/examples/kauscluster-minimal.yaml
Error from server (NotFound): namespaces "search" not found
```

Fixed on every surface at once. Each example now carries its own `Namespace`
document, so it applies to an empty cluster unaided.
`kauscluster-minimal.yaml` is published as a release asset beside
`operator.yaml`, pinned to the same version, so the quick start can hand you
a cluster rather than a controller. The site, `docs/deployment.md` and
`operator/README.md` all show both steps, say plainly that the first creates
no cluster, and show what a working install looks like — including why there
are two Services.

The CI check that should have caught this had instead been holding it in
place: it asserted every document in an example was a `KausCluster`, so a
file that created its own namespace would have been *rejected*. It now checks
the thing that matters — that a namespace a document is placed in is created
by an earlier document in the same file — and `scripts/check-examples.py`
replaces the inline version. The Rust test alongside it had the same defect
and the same fix.

**Installing printed two warnings** ([#48]):

```console
Warning: unrecognized format "uint64"
Warning: unrecognized format "uint32"
```

`schemars` writes a `u64` as `format: uint64`; Kubernetes knows `int32` and
`int64` for integers and nothing else, so the API server warned on every
apply. Nine fields were affected. Everything was still created, which is why
this lasted — the damage was that a stranger's first command printed two
warnings, and anyone running `kubectl --warnings-as-errors`, or a GitOps
controller that fails on them, was stopped outright.

The CRD generator now rewrites unsigned formats to `int32`/`int64` in one
pass over the finished schema, so a `u32` added later is covered without
anyone remembering. `minimum: 0` is kept so dropping the `u` cannot widen a
field to accept negatives — `schemars` already emits it, and regenerating
moves exactly nine lines and adds none. `scripts/check-crd.py` fails the
build on any `format: uint*`, naming each field by path.

[#48]: https://github.com/Kaus-search/kausd/issues/48
[#49]: https://github.com/Kaus-search/kausd/issues/49

## 1.6.6 — 2026-12-18

**The Kubernetes install on the front page had never worked.**

```
$ kubectl apply -f https://github.com/Kaus-search/kausd/releases/latest/download/operator.yaml
error: unable to read URL ..., server reported 404 Not Found
```

The site has shown that command since 1.0. Nothing in the release workflow
ever built `operator.yaml`, so it 404ed for every release ever published --
1.6.2, 1.6.3, 1.6.4 and 1.6.5 all shipped five assets and none of them was
that one. Anyone who tried to install the operator the way the site told
them to hit a 404 as their first experience of Kaus.

It went unnoticed because the link checker checks pages, and a release asset
is not a page.

`operator.yaml` is now built by `scripts/build-operator-bundle.sh` and
published with every release: the CRD, the `kaus-system` namespace, the
ServiceAccount, the RBAC and the Deployment, concatenated in dependency
order so `kubectl` applies the CRD and namespace before the objects that
need them. It is assembled from the same manifests `kubectl apply -k
operator` uses, and the script refuses to build a bundle whose image tag
does not match the version being released.

To stop this recurring, `scripts/check-release-assets.py` reads every
`releases/latest/download/...` URL out of the site and fails CI if the
release workflow does not produce that asset. Verified non-vacuous: with the
build step removed it fails and names the URL.

Verified by applying the bundle to a live cluster -- six objects, correct
order, clean apply.

## 1.6.5 — 2026-12-18

**Asking for a field to be left out returned it.**

```
POST /s/_search  {"_source": {"excludes": ["secret"]}}
  -> {"id": "1", "public": "ok", "secret": "PRIVATE"}
```

`excludes` was parsed and then thrown away — only `includes` was read. The
query-string spellings, `?_source_excludes=` and `?_source_includes=`, were
not read at all, on a search or on a get. In every case the caller's explicit
instruction was dropped and the answer came back HTTP 200 with nothing to say
so.

This is the worst way for this particular thing to fail, because people
exclude fields they have a reason not to want: credentials, personal data,
internal scoring columns. Anyone who ported such a query from Elasticsearch
has been getting those fields back since the first release.

All four spellings now work, and `excludes` is applied after `includes` as
Elasticsearch does, so a field named in both is left out:

| request | returns |
|---|---|
| `{"excludes": ["secret"]}` | `{"id", "public"}` |
| `{"includes": ["public","secret"], "excludes": ["secret"]}` | `{"public"}` |
| `?_source_excludes=secret,id` | `{"public"}` |
| `GET /s/_doc/1?_source_includes=public` | `{"public"}` |

`_source` filtering is **not** an access control: it decides what a response
carries, not what a caller is allowed to read. Kaus has no field-level
security and neither does Elasticsearch — see FEATURES.md. What was broken
here is that the engine did not do what it was told, which is a different
fault and is now fixed.

Nothing that worked before changes: `_source` absent, `true`, `false`, a
string, a list, and `{"includes": [...]}` all behave exactly as they did.
Eight route tests cover every spelling, including that the parameters leave a
not-found answer untouched.

## 1.6.4 — 2026-12-18

The rest of the silent-typo family. 1.6.2 caught it at the top of a search
body; this catches it everywhere else it occurs, and the sharpest one was not
at the top.

**A misspelt clause in a `bool` matched the whole index.**

```
{"query": {"bool": {"mst": [{"term": {"id": "1"}}]}}}
```

`mst` is one letter from `must`. Every list came out empty, and a `bool` with
nothing in it matches every document — so this answered HTTP 200 with the
entire index. `bool`, `dis_max`, `constant_score` and `boosting` now refuse a
key they do not read, rather than dropping an operand and carrying on.

These are refused and not merely noted, unlike the top-level body: these
clauses hold their operands under named keys, so an unknown key is a dropped
operand, and the result of dropping it is a query that matches far more than
was asked for. `bool` still accepts Elasticsearch's `_name` and
`adjust_pure_negative`, which a real client does send and neither of which
changes which documents match.

**A `sort` parameter Kaus does not read was accepted and ignored.** `order`
was the only one read; `missing` decides where an absent value sorts and
`mode` which value of a multi-value field is compared. Both change which
documents come first, and both were silently dropped — in a result list,
which is exactly where a different order is hardest to notice. They are now
a 400 that says so. Every spelling of `sort` that worked still works.

**A misspelt aggregation parameter was ignored.** `{"terms": {"field": "cat",
"siz": 1}}` returned ten buckets instead of one; `{"form": 5}` in place of
`from` opened a range bucket at the bottom instead of closing it. Neither
empties the result, so both look like numbers. These are reported through
`kaus_notes`, named by path:

```json
{"kaus_notes": [{"key": "aggs.byCat.terms.siz", "ignored": true, ...}]}
```

Noted rather than refused, for the reason the top-level body is: an
aggregation parameter Kaus has not implemented should not stop a migration.
The key lists live beside the translator and two tests read that function out
of the source to check them, in both directions — a type handled without a
list, or a key listed that the code no longer reads, fails the tests. Both
were confirmed to fail when deliberately broken.

**Upgrading.** Three of these turn a wrong answer into a 400, so a query that
was quietly returning the wrong documents will now say so. If something starts
failing after this upgrade, the error names the key: it was not doing what it
appeared to be doing before.

## 1.6.3 — 2026-12-18

One fix, found by the sweep that produced 1.6.2 and worth its own release:
`_source` was not the document you wrote.

**The same document had two different `_source` values depending on how you
asked for it.** `GET /{index}/_doc/{id}` returned the stored body whole. A
search dropped the field called `id` out of it:

```
GET  /books/_doc/1    _source: {"id": "1", "title": "Red Shoe"}
POST /books/_search   _source: {"title": "Red Shoe"}
```

Elasticsearch returns the document you wrote, in both. So `hit._source.id` was
empty while `get._source.id` was not, and asking for just that field —
`"_source": ["id"]` — answered `{}`, which is how it was noticed.

On an index keyed on something other than `id` it was worse than inconsistent.
The filter matched the literal name `id` rather than the schema's `id_field`,
so an index keyed on `sku` returned `sku` (which is already `_id`) and silently
swallowed an ordinary field named `id`:

```
write   {"sku": "SKU-1", "id": "external-42", "name": "Red Shoe"}
before  _source: {"name": "Red Shoe", "sku": "SKU-1"}
after   _source: {"id": "external-42", "name": "Red Shoe", "sku": "SKU-1"}
```

The external id was written, acknowledged and stored whole, then left out of
every search response with nothing to say so.

Nothing is filtered now. Both engines return the body as written, and the
in-memory engine — which keeps the id outside its field map — puts it back, so
the two still agree with each other as well as with the get.

**If you depended on the old shape**, `_source` now carries one more field: the
one the schema's `id_field` names, holding the same value as `_id`. Narrowing
with `"_source": [...]` works as before and `"_source": false` is still empty.
The whole test suite passed unchanged across this fix, which is itself worth
saying: `_source` content was pinned nowhere. It is now.

## 1.6.2 — 2026-12-18

A sweep for the kind of bug that does not announce itself: the request is
answered, the status is 200, and the answer is wrong. Four were found and
fixed, three of them in the search path.

**A query wrapped in brackets came back as a match_all.** The search body was
read entirely through `Value::get`, which answers `None` for anything that is
not an object. So this body:

```
POST /books/_search
[{"query": {"match": {"title": "nothing matches this"}}}]
```

lost its `query` without a word and became a match_all over the whole index —
HTTP 200, ten documents, none of them matching what was asked for. Wrapping a
body in `[` and `]` is a slip people make; Elasticsearch answers it with a 400
`parsing_exception`, and so does Kaus now. `_count` had the same hole on its
own code path, where the damage is the count of the whole index presented as
the count of the matches.

**`"size": "20"` silently returned ten results.** `size` and `from` were read
with `as_u64`, which answers `None` for a string, and fell through to the
default. A form value or a templated query sends a number as a string, and
Elasticsearch coerces it. Kaus now coerces what Elasticsearch coerces, and
refuses anything that is not a whole number rather than quietly substituting a
default.

**A misspelt top-level key was a match_all nobody was told about.**
`{"quary": ...}` is one letter wrong and the result looks like a successful
search. Elasticsearch refuses an unknown key; Kaus does not, because that
would also refuse every body carrying a field Kaus has not implemented yet.
Instead the response now carries `kaus_notes`, the same shape `PUT /{index}`
uses for a mapping field it could not represent, naming each key that had no
effect. Nothing that worked before now fails; what was silent is now said.

**The container called itself unhealthy while answering every request.**
`--addr` wins over `KAUS_ADDR` in clap, and the `HEALTHCHECK` expanded the
environment variable — so a container started with `--addr 0.0.0.0:9200` kept
`KAUS_ADDR` at the image default and probed 8080 forever, while the server
answered perfectly on 9200. Measured on the published 1.6.1 image:

```
healthcheck: curl: (7) Failed to connect to 127.0.0.1 port 8080
the server:  HTTP 200 on 127.0.0.1:9200
```

Docker reported the container unhealthy, and an orchestrator that believes a
healthcheck takes a working node out of service on the strength of it. The
port is now resolved the way the server resolves it — argv, then the
environment, then the compiled-in default — by `docker/healthcheck.sh`, since
that does not fit in a Dockerfile string.

There is no migration for any of these. The three search fixes change answers
that were wrong into errors or into the same answer with a note; a body that
was correct before is answered identically.

**Tests.** 1,560 now pass, up from 1,517. Coverage was measured rather than
estimated: the shipped engine and operator are at **81.32%** of lines, the
whole workspace at 77.27%. The workspace figure is held down by `kaus-parity`,
the OpenSearch comparison harness, which only runs against a live OpenSearch
and is not shipped in the server. The largest gains were where the gaps were
worst — `kausctl` 13.6% → 40.1%, the dashboard 57.4% → 88.0%, the Elasticsearch
search translation 51.8% → 65.3% — and the dashboard now has an end-to-end test
at last, which matters because it owns the root fallback: a mistake in its path
handling does not break the dashboard, it quietly starts answering `_search`
with HTML.

**One thing looked at and found not to be a bug.** A `double` holding epoch
milliseconds appeared to lose precision through a script. It does not: the
value reaches the script exact and arithmetic on it is exact. Only a score
*returned* from a script is `f32`, which is what Lucene and Elasticsearch both
do. Returning an epoch millisecond value as a score will lose about 45 seconds
of it, there and in Elasticsearch alike; sort on the field instead.

## 1.6.1 — 2026-12-17

**The operator in 1.6.0 could not start a cluster from its own minimal
example.** `SchedulingSpec` derived its `Default`, so `topologyKey` defaulted
to the empty string — and because that field has no `skip_serializing_if`,
the empty string became the CRD's own structural default. The API server
stamped `topologyKey: ""` onto every KausCluster that never mentioned
scheduling, which is every KausCluster anyone would write.

An empty topologyKey is not a weaker scheduling rule. It is invalid, on both
the anti-affinity term and the spread constraint, and the StatefulSet
controller refuses to create the pod: *"topologyKey: Required value: can not
be empty"*. The StatefulSet is created and accepted, the PersistentVolumeClaim
binds, no pod ever appears, and the KausCluster sits in `Progressing` saying
"replicas are restoring a snapshot and replaying the write log" — a sentence
about a pod that does not exist.

Only the operator is affected. `kausd:1.6.0` is sound; a cluster not managed
by the operator never saw this.

**Upgrading.** The fix is in the CRD as much as in the binary, so applying a
new operator image alone is not enough:

```sh
kubectl apply -f operator/crds/kausclusters.kaus.sh.yaml
kubectl apply -k operator
```

An existing KausCluster already carries `topologyKey: ""` in its stored spec
— the API server wrote it there, and re-applying the CRD does not rewrite
objects. Clear it and let the new default take:

```sh
kubectl -n <ns> patch kauscluster <name> --type merge \
  -p '{"spec":{"scheduling":{"topologyKey":"kubernetes.io/hostname"}}}'
```

**How it got through, which is the part worth writing down.** Every unit test
passed before the fix, and the CRD-drift check was satisfied — by a CRD that
faithfully carried the bad default. Nothing that runs without a cluster could
have caught it: the object is valid, the StatefulSet is valid, and only the
pod the StatefulSet controller tries to make is not. It surfaced the first
time `kubectl apply -k operator` met a real API server.

`crd.rs` already carried this warning twice, for `topic_prefix` and for
`grace_period_seconds`: on a type that becomes a CRD default, a derived
`Default` is not a default — it is a value the API server writes into every
object. `SchedulingSpec` was the third, and the only one that made the whole
operator inoperable. There is now a test that fails on the old code.

## 1.6.0 — 2026-12-17

**Every `params.x` in a `script_score` read null, and nothing said so.** The
translation from an Elasticsearch search body built the request with an empty
parameter map and walked past `script.params` entirely. The script still
compiled, the search still returned 200, and every document scored as though
each parameter were zero — so a ranked feed came back in an order that looked
plausible and was not. A silent wrong answer, which is the failure this
project claims not to ship.

Parameters are now collected from every `script.params` in the body, however
deeply nested, so a `script_score` inside a `bool` inside a `function_score`
is reached. Two scripts disagreeing about the same key is a 400 naming the
keys rather than a first-wins guess; the same key with the same value twice is
fine, because that is not a disagreement.

Anyone whose scores depended on `params` was getting wrong ones. There is no
migration — reissue the query.

**An HNSW graph can be written beside its segment and read back.** The graph
has existed and been tested since 1.3.0 without ever reaching disk, which is
what kept it out of the query path: rebuilding one on open costs about eleven
minutes a million vectors at the current build rate, and the read path cannot
pay that. `save`/`load` take a path; `write_to`/`read_from` take a stream, for
callers with their own file layout.

The payload is bincode, behind a magic number and a format version. bincode
has neither, and without them a file written by a later layout decodes as
though it were this one — the mistake then surfaces as a wrong answer rather
than as a refusal at the open.

What is tested is not the round trip. A loaded graph returns the same
neighbours, in the same order, with bit-identical distances, across twenty-five
queries at two `ef` values; a graph that survives a restart but answers
differently is worse than one that does not survive it. A truncated file and a
wrong magic are errors, not smaller graphs.

**Still not in the query path.** `knn` remains exhaustive, so it is still exact
and still linear. Persisting the graph removes the blocker named in #43; the
remaining work is building it when a segment is sealed and routing `knn`
through it, with the scan as the fallback for segments that have no graph.

Measured while adding this, and it bears on the quantisation argument in #43:
the edges cost about 160 bytes a node whatever the dimension. That is 63% on
top of 64-dimension vectors and 5.2% on top of 768-dimension ones — at the
sizes real embeddings use, it is the vectors worth compressing, not the graph.


**Aggregations work on a sharded index, and are exact.** They were refused
outright: the error told you to pass `routing` and narrow the search to one
shard, because "merging aggregations across shards cannot be done correctly
from each shard's finished results". That reasoning was right and the
conclusion was wrong — the answer is not to refuse but to stop *finishing*
them per shard. Each shard now hands back its uncut fruits and the fan-out
renders once, over all of them together.

Exact, not approximate. By the time a shard has rendered, a `terms` result has
been cut to `size`, and a bucket that missed one shard's cut can still belong
in the global answer; Elasticsearch merges the cut results anyway and reports
the damage as `doc_count_error_upper_bound`, which `shard_size` shrinks but
never removes. The fruits Kaus merges were never cut, so there is no error
term to report and no `shard_size` to tune.
`crates/kaus-api/tests/sharded_aggs.rs` asserts a four-shard result is
byte-identical to the one-shard answer, which is exact by construction.

The cost: a shard holds its whole term map until the merge, so memory scales
with the number of distinct values rather than with `size`. On a
high-cardinality field over a large match set, that is real memory — the same
trade `cardinality` already makes to stay exact.

A cursor, a collapse and an explicit sort still need one shard, and still say
so by name.

**Why now.** On a 32-core machine, one shard indexed ten million documents at
25,000 a second with a load average of 4. Sharding is how that machine gets
used, and sharding turned aggregations off — so the two limits compounded for
exactly the reporting workloads that want both.

**Documentation that was wrong, not merely thin.** Three claims were
contradicted by the code and by passing tests:

- `docs/migration.md` told anyone moving off OpenSearch that there was no
  `date_histogram`, no `histogram`, no `percentiles` and no `filters`, and
  that sub-aggregations nested only under `filter`. All four exist and `terms`
  carries children. The list is now re-checked against a running server, which
  is also how the one real gap was found: `range` with a sub-aggregation is
  refused.
- The refusal message for a sub-aggregation said Kaus nests them "only under
  `filter`" while `terms` plainly worked, so anyone who hit it was told to
  restructure a query that was already fine.
- `FEATURES.md` said "Nothing moves a shard" and that an index had to be
  created by hand on every node. Shard relocation has seven tests over real
  nodes and its endpoint appeared in no markdown file at all; index creation
  reaches every node the placement names and fails as a whole if one cannot be
  reached. What is genuinely missing in both cases is the *decision* — nothing
  watches a cluster and rebalances it — and that is what both sections say
  now.

**The operator install had never worked.** The Deployment pinned
`kaus-operator:0.1.0`, a tag no release has ever published, so `kubectl apply
-k operator` ended in ImagePullBackOff with "manifest unknown" — which reads
as a broken operator rather than as a stale string. Four more pins said the
same kind of thing: the README's CRD reference showed `version: "0.1.0"`, and
all three examples sat at `"1.0.0"`, nine releases behind. `spec.version` is
the *kausd* tag, so those failed on the cluster the operator creates rather
than on the operator, one indirection away from the cause.

Every one of them now names the workspace version, and
`scripts/check-operator-image-tag.sh` fails the build when any of them stops
doing so — the Deployment, the README's build command, and every
`spec.version` in the examples and the reference. The pins were hand-
maintained and nothing rewrites them at release time; this is the only moment
the mistake is cheap.

**`site/architecture/`: nine pages where the drawing carries the claim.** The
twenty reference pages are dense and correct and assume you already know what
a segment is. These start at what a document is, and run through a query end
to end, a write end to end, the four ways one document is stored, the scoring
funnel, shards against replicas, the algorithms one picture each, the full
Elasticsearch-compatible surface, and the honest comparison including the
gaps. Generated by `tools/build-architecture.py` and built on deploy.

Two bugs in `tools/build-docs.py` fell out of link-checking it. Heading slugs
collapsed `_` to `-`, so every anchor `docs/queries.md` links at — ten of
them, its whole table of contents — worked on GitHub and did nothing on the
site. And a second `# ` heading on a page got no id at all, which is the one
`docs/design-decisions.md` links straight at.

**A note on date fields told migrators to do work they do not need to do.**
It said an ISO 8601 string would be rejected and had to be converted as
documents were migrated. ISO 8601 is accepted and converted. What is true, and
is what the note says now, is that the stored and returned value is epoch
milliseconds, so a client comparing the response to the string it sent will
not find a match.

## 1.5.0 — the index never had to fit in memory, and now the store needn't either

**A bounded document store.** `--doc-cache-entries` (env
`KAUS_DOC_CACHE_ENTRIES`), `0` meaning unbounded, which is the default and
what every earlier version did.

The inverted index is memory-mapped and was never required to fit in RAM —
the kernel's page cache does LRU over it with better information than any
userspace cache has — and document bodies already spill to a file. What was
genuinely unbounded was the store's per-document record: 130 bytes each with
every body already on disk, which is 12.1 GB at a hundred million documents
and 121 GB at a billion.

Capped, resident memory stops tracking the corpus:

    documents written   records resident   resident
             304,096             49,984       8 MB
           1,004,096             49,984       8 MB
           2,004,096             49,984       8 MB

An evicted record is rebuilt from the index on the next read or write — body
and version both — so nothing is lost by dropping it.

**What it cost to make safe.** Four things, each of which would have
corrupted quietly:

- The version used to live only in the store. Evicting a record would have
  discarded it, and an ordinary write against an evicted document then
  numbered its fourth version as its first — silently, after which every
  compare-and-set against that document decided on a fiction. Documents carry
  a hidden version column now.
- Removing entries does not free memory. A `HashMap` keeps the buckets it
  grew to, so the first working version bounded the record count and left
  resident memory at 43 MB of 58. Shrinking the table took it to 8 MB.
- `persist` refuses on a cache, and the snapshot path was calling it and
  propagating the refusal — which abandoned the whole snapshot, index
  included. A server with a cap set published none at all. A memory setting
  had become a durability regression.
- A document rebuilt from typed fields is not the document written: a field
  that may hold an array comes back as a one-element array when a scalar went
  in. `_source` changed shape depending on whether a document was still
  cached. The index keeps the verbatim body now, written only when the engine
  is configured to evict.

Three of those four were found by running a server and reading what it did,
not by a test. The tests caught the first.

**What it costs.** A second copy of every body on disk when a cap is set — 18
MB against 17 MB on 20,000 documents, inside the noise, because what the index
already stores for a `text` field dominates; expect more on a schema that
stores little. A miss costs an index lookup rather than a hash lookup.
Enabling a cap on an existing index needs a reindex, because older documents
lack the column, and an evicted read of one refuses loudly rather than
guessing.

**Not worth setting below a few tens of millions of documents per shard.**
`docs/memory.md` says so with the numbers. Issue #45 lists what the cap still
is not: a byte budget rather than a record count, per-shard rather than
per-index, and nothing that adapts.

**Streaming indexes, and the measurement that says not to use one.** Name a
field and only that field keeps a posting list. The crossover was supposed to
be measured and published rather than hand-waved; it was, and **there is no
crossover** — indexed wins at every size tried, because inverting the text is
not where the write budget goes. `docs/streaming.md` has the table and says
plainly not to reach for it. The mode is kept because you cannot measure a
mode that does not exist, and because another corpus might land differently.

## 1.4.0 — grouping that nests, ranking in two phases, and a graph not switched on

**Sub-aggregations under `terms`.** Group by region, then by rep, then take
the statistics of each, in one request rather than N+1:

    north  n=3
        ada   n=2 sum=400.0
        bob   n=1 sum=200.0
    east   n=1
        dee   n=1 sum=1000.0

A plain `terms` keeps its whole-segment fast path, which counts straight off
the column without visiting a document; declaring sub-aggregations turns that
off, so the cost is visible in the shape of the request. A `filter` inside a
`terms` bucket is **refused by name** — a bucket's accumulators are built
after the segment reader is gone, and a `filter`'s predicate is compiled
against it — and the message says to invert it. At most 65,536 buckets a
segment, because each carries a whole accumulator set; past that the request
is refused rather than the process being killed.

**Two-phase ranking.** A `rerank` block re-scores the best `window` of the
first phase, so an expensive ranking function costs `window` documents rather
than every match. `score()` inside the expression is the first phase's score,
so it refines rather than replaces.

What it costs, measured — twenty documents whose relevance runs exactly
opposite to a `quality` field, top three:

    no rerank                        0, 1, 2
    rerank on quality, window 20    19, 18, 17
    rerank on quality, window 5      4, 3, 2

**Read the third line.** A window of five means the second phase never saw
document 19, so it cannot come back, and nothing in the response says so.
That is the trade the split is, and it is in the docs, the type and a test
named for it rather than left to be discovered. Per shard; there is no third
phase over the merged set.

**An HNSW graph, built and measured and not switched on.** Reproducible —
a node's level comes from hashing its document id, not an RNG, so the graph
does not depend on insertion order or a seed, and a test builds the same
points forwards and backwards and compares every edge. Recall against brute
force, published including the row that looks worst:

    uniform 10,000 x 64    ef=128  0.983
    uniform 50,000 x 64    ef=128  0.872
    uniform 50,000 x 256   ef=128  0.376
    clustered 20,000 x 64  ef=128  0.980

It builds at about 1,500 vectors a second where hnswlib manages 20,000 to
50,000, so a graph built lazily on first use would mean an eleven-minute
first query on a million vectors. Switching it on needs the graph built when
a segment is written and persisted beside it, which is work on the segment
lifecycle rather than on the graph. Until then exhaustive `knn` is both
correct and the faster thing to ship.

### Still not there

No third ranking phase on the coordinator. No sub-aggregations under `range`
or `date_histogram`, no grouping over a computed expression, no top-N by
score inside a bucket. No approximate vector index in the query path. No
quantisation: a 768-dimension `f32` vector is 3 KB a document.

### Also

A `terms` aggregation and a benchmark both got more honest. The comparison
script now records the CPU, core count, RAM and version it ran on and prints
a block ready to paste into an issue, and `docs/comparison-results.md` says
plainly that no one outside has run it yet. It also states, in the same size
of type as the wins, that OpenSearch indexes faster than Kaus with both left
open — 57,736 against 42,572 — and that what differs is the cost of securing
it.

## 1.3.0 — nearest neighbours, things over time, and things at the tail

**Vector search.** `knn` over a `dense_vector` field, as a query clause and
not a block beside the query, so a `bool` can narrow what it ranks and a
`script_score` can wrap it. That is what lets a similarity meet a value that
changes without reindexing, in one compiled expression:

    knn([1,0,0])                     near 1.0000   mid 0.8536   far 0.0000
    knn x saturation(likes, 50)      mid  0.7760   near 0.0196  far 0.0000

Nothing was added to the expression language. The vector score arrives through
`score()` like any other.

It is **exhaustive, not approximate**: every document carrying the field is
scored. That is linear, and it is deliberate for now -- it is correct by
construction, and it is the baseline any approximate index has to publish its
recall against. Cosine, dot product and L2 are all available; cosine is the
default and is shifted into 0..1 so a score is never negative.

Refused by name: a vector of the wrong length, `num_candidates`,
`index_options`, `query_vector_builder`, `k` of zero, and a `term` query on a
vector field. `k` bounds each segment's contribution rather than the whole
search, as Lucene's does, and says so.

*(1.2.0 was tagged and withdrawn before it published, when the release
pipeline turned out to build an image reference with a capital letter in it.
The number is skipped rather than reused.)*

## 1.2.0 — things over time, and things at the tail

**`date_histogram`**, and `histogram` over a plain number, which is the same
thing with a different name for the width. Keyed by the bucket's start in
epoch milliseconds.

Gaps are filled by default, as Elasticsearch fills them: a chart that omits an
empty Tuesday draws a line from Monday to Wednesday, and "nothing happened"
and "nothing was recorded" look identical on screen while meaning the
opposite during an outage. Filling is also how it gets expensive -- two
documents ten years apart at a one-second interval is 315 million buckets from
a request that fits on one line -- so it is capped, and the error names both
ways out: widen the interval, or ask for `min_doc_count: 1`.

Refused by name rather than approximated: `calendar_interval`, because a month
is 28 to 31 days and honouring one needs a civil calendar this does not carry;
the calendar units inside `fixed_interval`, as Elasticsearch refuses them;
`time_zone`, because ignoring it shifts every boundary silently.
Sub-aggregations under a histogram are not supported yet.

**`percentiles`.** The first aggregation here that is not exact, and the only
one with an argument for it: an exact percentile needs every value kept until
the end, which at a hundred million documents is 800 MB of `f64` for one
aggregation. So it approximates, with a published bound -- **a reported value
is within 0.195% of the truth.** The rank is exact; the value is rounded to
the middle of the bucket it fell in. Buckets are held sparsely and bounded, so
the memory is sayable in advance whatever the data does.

`hdr` and `tdigest` are refused, because they tune Elasticsearch's own
sketches and accepting them would imply a knob that does not exist here.
`percentile_ranks`, the inverse question, is not implemented.

**Fixed:** the two-node tests chose their two ports one after the other,
releasing each before taking the next, so the operating system could hand back
the port it had just taken and both nodes would be told to bind the same one.
It made CI red once. Both listeners are now held until both numbers are known.

## 1.1.0 — the result list, and words that are the same word

**Highlighting.** `highlight` on a search returns, per field, the fragment
that matched with the terms wrapped -- `<em>` by default, `pre_tags` and
`post_tags` to change it, `fragment_size` for how much context. A search
returned documents and scores and nothing about *where* the query matched,
which for anything with a result list in front of a person is the missing
half.

The document is analysed with the analyser that indexed it and the query with
the analyser that matched it. Comparing raw strings would mark nothing on a
stemmed field and show a hit with no visible reason. A `filter` clause is not
highlighted, because it narrowed the set rather than being what the reader is
looking for; patterns are not, because a wildcard is not a term. One fragment
per field: `number_of_fragments` and the rest are refused by name.

**Stemming, in eighteen languages.** `running` finds `run`. A field names a
language analyzer as Elasticsearch names one -- `"analyzer": "english"` -- and
every language Snowball covers is registered, so an OpenSearch mapping keeps
its analyzer instead of being flattened to `standard` with a note.

Elasticsearch's language analyzers also drop stop words and these do not, so
`the` is a term here and is not there. Matching is the same; scores differ.
The mapping translator says so rather than leaving it to be found by comparing
relevance against the cluster being migrated from.

The two compose: a document holding "She was running quickly" matches `run`
and highlights `running`, the word it actually holds.

**Not in this release:** synonyms, which need a decision between index-time
and query-time expansion rather than a default, and stop-word removal.

## 1.0.1 — an index named in a body is checked too

**A write could name an index the caller had no grant for.** `/{index}/_bulk`
treats the path index as a default and lets an action line name its own; only
the path was ever checked. A key granted write on one index could write to any
other. The same hole sat one layer earlier in the dynamic-mapping pass, which
declared a document's new fields — rebuilding the index to do it — before any
line was applied. Both are fixed: every index a body names is checked before
it is touched. In a bulk a refusal is that item's 403, not the request's,
because the lines before it have already landed. See SECURITY.md for who is
affected and what to do if upgrading has to wait.

**`POST /_msearch`.** Several searches in one request body, in either of
Elasticsearch's spellings. A search that fails occupies its own slot with the
error and the rest still answer, which is the only reason to batch.

**`POST /_reindex`.** Copies every document matching a query from one index
into another, synchronously, reading through a scroll so the copy is of the
source as it was when it began. What is not implemented is refused by name —
`script`, `max_docs`, `conflicts`, remote sources, `wait_for_completion=false`
— because a reindex that quietly dropped half its instructions produces a copy
that looks right and is not.

**The `filters` aggregation.** Several named buckets over one pass, each its
own predicate. The buckets are independent questions rather than a partition,
so a document matching two is counted in both. The request cost limit counts
one per bucket; counting the whole aggregation as one would have let a limit
set to stop ten admit ten thousand.

**`_id` names the schema's id field** in any query, sort or aggregation. An
`ids` query and `{"term": {"_id": ...}}` — how every client pins a document to
the top of a result — previously matched nothing.

**A date range accepts the spelling a document is written with.** A range
bound given as `"2026-12-14T07:32:36Z"` was refused while the same string was
accepted on the way in.

**`intersects(a, b)`** in the expression language, for the common shape of a
scripted ranker that loops over a list to find a tier.

Not a change to the engine: a Python bytecode cache was tracked since 1.0.0
and carried the absolute path it was compiled from. It is untracked and
ignored now, and still present in the history of 1.0.0.

## 1.0.0 — across machines, and a door on the front

0.2 split an index into shards inside one process. This spreads those shards
over several machines, and then fits the engine with what a port reachable by
anybody else needs: credentials, permissions, TLS, an audit trail, and a
ceiling on what one request may cost.

**What the version number promises.** The HTTP surface under `/v1`, the
Elasticsearch-compatible subset, the on-disk format and the write-ahead log
will not break within 1.x. An index written by 1.0 will open on every later
1.x without a reload, and a client written against 1.0 will keep working.
Where something has to change it arrives beside what it replaces, and the old
shape keeps working until 2.0.

**What it does not promise.** Not feature parity with OpenSearch — the gaps
are listed below and in the README, and they are not small. Not that a large
installed base has shaken the bugs out: this engine is young, and the numbers
in [docs/comparison.md](docs/comparison.md) come from one machine. 1.0 here
means the shape is settled enough to build against, not that it has been
proven at scale by other people.

**What was checked on real machines, not just a laptop.** Three x86_64 Linux
nodes on separate hosts over a real network: all seven relocation tests pass
there, so a shard genuinely moves between machines and a node can be drained.
A clean clone builds on Linux from nothing. And the durability claim was
tested the only way it can honestly be tested — by cutting the power with
`az vm stop --skip-shutdown`, which is a virtual power cut with no ACPI and
no flush: 287 acknowledged writes, 287 present after the node came back on
its own. What is still untested is scale and time. Nobody has run this for a
month, and the performance numbers remain one machine's.

### Added

- **An optional socket transport, on a port of its own.** `--socket-addr` adds
  a second listener speaking length-prefixed binary frames over one long-lived
  connection, instead of one HTTP message per request. Off unless the flag is
  set; HTTP keeps its port, its behaviour and its place as the default.

  It is not a second API. Each frame is turned into the HTTP request it
  describes and handed to the same router, so authentication, authorization,
  rate limiting, the per-request cost limits, the error envelope and the
  metrics are the same code and not a second copy of it — a socket client with
  no credentials gets the same 401, with the same `WWW-Authenticate` header,
  as an HTTP one. What the frame removes is HTTP's own framing and header
  parsing, which is the only thing it set out to remove.

  A client may have many requests outstanding on one connection and responses
  carry the request's id back, so they may arrive in any order. That is the
  point: lockstep would cap a connection at one request per round trip, which
  is what keep-alive already gives you. The cost is that a client must keep a
  map of id to waiter and tolerate replies out of order.

  Measured on one laptop it saves about 10 us per request -- 19% of a 53 us
  search, and the same 1.19x whether requests go one at a time or 32 deep.
  That is a fixed cost removed, not a factor: against a three-millisecond
  answer the same 10 us is a rounding error. Worth it only for a client
  issuing thousands of genuinely small searches a second. Not worth it
  otherwise: it is a second port to reach and firewall, it has no TLS
  of its own, and nothing but a purpose-written client speaks it. The protocol
  is specified in [docs/socket-protocol.md](docs/socket-protocol.md) precisely
  enough to write one against; `cargo run --release --example socket-vs-http
  -p kaus-server` measures it against HTTP on your own machine.

- **`shard_nodes` in the schema, and forwarding between nodes.** An index says
  which node holds each shard; each node is started with `--node-id` and a
  `--peer id=url` for every other. A node opens the shards named for it and
  nothing else, so it never holds data another node owns. A request carrying a
  routing key can go to any node: one that routes elsewhere is sent on and the
  answer returned unchanged, so a client needs a routing key rather than the
  placement. One hop, never two — a forwarded request says who sent it, and a
  node that would forward it again fails saying the two are reading different
  placements. A bulk is sorted by node and each node's share sent once, in
  flight together.

  Placement lives in the schema rather than in each node's configuration
  because nodes configured separately can disagree about where a document
  belongs and there is no protocol here for noticing. The cost is that moving a
  shard is a schema change and nothing rebalances.

- **A search without a routing key now works across nodes.** It used to refuse.
  The node asked gathers from every node holding a shard and merges, and by
  default it pays two round trips rather than one: the first sums the document
  frequencies of the query's terms across the cluster, the second hands every
  node the same totals to score against. Without that each node scores against
  the fraction of the corpus it holds, and merging those scores orders the
  results wrongly — a term that is common overall but rare on one node drags
  that node's documents to the top of every page.

  `search_type=query_then_fetch` declines the first round trip and takes
  Elasticsearch's answer instead. `allow_partial_search_results` decides what
  happens when a node does not reply, and **defaults to false**, which is the
  opposite of Elasticsearch: a search quietly missing a node's documents is a
  200 carrying a plausible wrong answer that the caller cannot tell from a
  right one. Set it and an incomplete answer comes back marked `timed_out`.

  Unchanged: aggregations, collapse, an explicit sort and cursors still need a
  routing key, for the reasons below. `_count`, index statistics and a get by
  id under a routing field still need every shard on the node asked.
  (The last sentence of this entry said the Elasticsearch-compatible
  `/{index}/_search` does not scatter. It did not when this was written; it
  does now, through the same code as the native route.)

- **A second copy of every shard, and reads that fail over to it.**
  `shard_nodes` can list several nodes per shard: the first leads it, the rest
  follow. The leader ships a write to every copy before answering the client,
  so a write that has been acknowledged survives losing the leader immediately
  afterwards. Reads go to the leader while it answers and to a copy when it
  does not. The protocol is not "here is the write" but "here is the log from
  where you are", and the copy answers with the offset it wants next, which
  covers the steady state, a copy that missed a push, and a copy that has just
  restarted with one shape and nothing persisted about any peer.

  What it costs: every copy multiplies the write work and the disk, and a write
  waits for the slowest reachable copy. What it does not do is promote. A copy
  that started taking writes because it could not reach the leader would be a
  second leader, and two leaders diverge; choosing between them safely needs
  agreement among a majority, and Kaus has no component that provides one. So
  writes to a lost leader's shards are refused until an operator moves the
  placement. Refusing a write is recoverable; splitting an index is not.

- **Authentication and authorization.** One JSON credentials file named by
  `--auth-file` holds users, API keys and roles. A password is argon2id,
  because a person chose it and the cost per guess is the defence; an API key
  is SHA-256 of 256 bits from the operating system, because there is no
  guessing attack to slow down and argon2 there would put a ceiling of a few
  hundred requests a second on the whole server. Roles take Elasticsearch's
  shape — cluster privileges, index privileges over name patterns — because
  people arrive already knowing it. The default does not: nothing is permitted
  unless some role permits it, and a request whose required privilege cannot be
  worked out is refused rather than waved through.

  The check is one middleware in front of every route, not a line in each
  handler, because a handler that forgets to check is a hole. A test reads the
  router's source and asserts every registered path reaches an arm in the
  method-and-path table, so adding a route and forgetting the permissions fails
  the build rather than the audit.

  With no credentials file Kaus still authenticates nobody and permits
  everything, which is what a laptop wants — and it now says so loudly at
  startup, because the failure that invites is otherwise silent. `/healthz`
  and `/readyz` answer either way: Kubernetes cannot present credentials and a
  probe that 401s takes the pod down.

- **TLS, served directly.** `--tls-cert` and `--tls-key`. Plain HTTP stays the
  default, because a laptop wants it and because in a service mesh the sidecar
  already does this job. Both files are read and checked at startup, so a wrong
  path or a key that does not match the certificate stops the server rather
  than failing every connection later. The crypto provider is chosen explicitly
  — `aws-lc-rs`, for the X25519MLKEM768 hybrid key exchange — because two are
  in the dependency tree and rustls otherwise panics on the first HTTPS
  connection, long after the deployment looked successful.

- **A ceiling on what one request may cost.** `size`, `from`, clause count,
  nesting depth, `terms` values, aggregation buckets, inner hits, pattern
  length and sort keys are all checked before any of the request runs. A
  deadline was never enough for this: it ends the request after the memory has
  already been taken. The numbers are Lucene's and Elasticsearch's where they
  have one — 1,024 clauses, 65,536 buckets — so that a working query does not
  find a lower ceiling here. `--max-search-size`, `--max-clauses` and
  `--max-agg-buckets` move them; `--no-cost-limits` removes them all.

- **A rate limit per caller.** A token bucket, off unless `--rate-limit-rps` is
  set, with `--rate-limit-burst` for what accumulates while a caller is quiet.
  The caller is the authenticated user or API key rather than the address,
  because behind a load balancer every request arrives from one address and a
  per-address bucket would be one bucket for everybody. There is no default:
  the right number depends entirely on the deployment, and one that guessed
  wrong would turn working clusters into ones returning 429 after an upgrade.

- **Backup and restore, in one call, across the cluster.** Repositories already
  took OpenSearch's shape; now a backup and a restore each span every node from
  the one call. A node can only back up the shards it holds, so the node asked
  passes the request on and a node asked by a peer handles its own and stops.
  A backup that could not reach a node fails the whole call, because a backup
  quietly missing a shard is discovered when it is restored.

  `POST /v1/_snapshot/{repo}/{name}/_restore` works against a running node, and
  refuses to restore over an index that already exists. Swapping the files an
  index is serving from means quiescing it, swapping them and reopening it, and
  getting that wrong costs data rather than uptime; creating an index is a
  problem every boot has already solved. Replacing one is therefore two steps —
  restore under another name and move the alias, or delete and restore — and an
  operator can see the state at each point.

### API corrections before the freeze

Six things the API got wrong, found by writing client SDKs against a running
server. 1.0 fixes the shape of the API for good, so these had to be either
corrected now or lived with; four of them change an answer a client already
sees.

- **There was no way to read a counter.** You could write one and rank on it,
  and nothing gave one back: confirming a `_counters` write meant running a
  `script_score` search or reading an `_explain` tree, each of which answers a
  different question and costs a query to ask. `GET
  /v1/indices/{index}/_counters/{id}` returns the document's whole counter
  record, resolved exactly as the scoring loop resolves it. It needs the same
  `Read` on the index that `_doc` does — likes, views and viewer ids are the
  document. A document with no counter record is not a 404: the counter store
  cannot tell "never counted" from "no such document", so the answer is the
  values a query would see with `found: false` beside them.

- **`POST /_counters` said `result: "updated"` even when it created the
  record.** It now says `created` the first time a document is counted, and
  answers 201, the way `_doc` does. The case worth seeing is a bump that
  started a new record when you meant to add to an old one, which is nearly
  always a wrong id, and it was indistinguishable from the ordinary one.

- **`GET /v1/_snapshot/{repo}/{name}` ignored the name** and listed the whole
  repository whatever you asked about. The name now means that backup, and
  `_all` means the repository; asking about a backup the repository does not
  hold is a 404 rather than a list of other people's backups. `_all` is
  refused as a backup name, since a backup called that could never be read
  back on its own.

- **A missing named query reported `doc_not_found`,** the same type as a
  missing document. They are both 404s and they mean opposite things — a
  wrong id or a write that has not landed, against a template nobody
  registered on this cluster — and a client could only tell them apart by
  matching on the message. There is now a `query_not_found`.

- **There was no cheap way to ask what you are talking to.** `GET /` answers,
  but it answers as Elasticsearch: `version.number` is `7.10.2`, the API
  generation Kaus implements, and Kaus's own version is tucked inside it as
  `version.kaus_version`. That banner keeps its shape, because clients probe
  it on connect. `GET /v1` is the native answer — name, version, API
  generation — and is unauthenticated for the same reason the probes are: a
  client reads it to decide what to send, including how to authenticate.

- **`Retry-After` on a 429 was the literal `1`.** It is now computed from the
  refused caller's own token bucket. This changes no answer today and is not
  a bug fix: `--rate-limit-rps` is a whole number of requests a second, so one
  token is never more than a second away and the literal was right by
  arithmetic. It was right by coincidence, though, and nothing would have said
  so if the refill had changed.

### Fixed

- **A ranking expression could panic the request that carried it.** The
  lexer checked that a `\u` escape had four bytes after it and then sliced
  the source by byte offset, which panics when the fourth byte falls inside
  a multi-byte character. `"\uaaA\u{a1}"` is the whole exploit: three hex
  digits and then the first byte of a two-byte character. The escape is
  malformed either way, so the fix is to return the error the lexer already
  had. Expressions arrive in request bodies, and `kaus-expr` promises not to
  panic on user input; this was reachable by anyone who could search. Found
  by the property test that exists for exactly this, which had never
  happened to generate the input before.

### Also

- The documentation said `kausctl restore` existed. It never has: there is no
  such subcommand, and restoring is the HTTP call above. The feature list also
  called `crates/kaus-parity` a stub, and said there were no aliases, no way to
  add a field to an existing index, no object-storage backend and no restore
  API — all four wrong, two of them for a while.

### Still not there

Most of what the previous draft of this section listed now exists — promotion
when a leader is lost, schema propagation, and moving a shard onto another
node all arrived in this release. What remains:

- **Nothing decides that a shard should move.** Relocation is the operation a
  rebalancer would call; there is no rebalancer, nothing watches disk or node
  count, and nothing reacts to a node being added.
- **A move refuses writes to that index on the source for its duration.** No
  live handover, no log tail replayed after the snapshot. One shard per call,
  leader copies only, `--write-streams 1` only.
- **Power loss itself is untested.** The write-ahead log is tested against the
  states a crash leaves on disk — every truncation point, every single-bit
  flip, NUL-padded tails — and `fsync` is shown to be called. But nothing here
  makes the operating system discard writes it has accepted, and nothing shows
  the drive honours `fsync` rather than acknowledging out of a volatile cache.
- **Indexing falls behind OpenSearch above four shards**, because every shard
  takes a durable commit on its own interval where OpenSearch refreshes
  without an fsync. Measured and explained in `docs/comparison.md`; the fix is
  a visible/durable split, which changes what a power loss can destroy.
- **No document- or field-level security**, no OIDC, and mTLS authenticates
  the transport without yet mapping a certificate to a user.
- **No aggregations or sorting across nodes**, no cross-index search, no
  vector search, no highlighting, no index lifecycle management, no reindex.

## 0.2.0 — local sharding, routed

An index can be split into several Tantivy indices under one name, with a
document placed by hashing its routing key. One machine, one process: this
buys write and query throughput, not capacity. Sharding across machines is
[1.0](#planned).

### Added

- **`shards` and `routing_field` in the index schema.** `shards: 1`, the
  default, is the unsharded engine byte for byte — same directory, same name,
  nothing routes or merges. Both are part of the on-disk layout rather than
  tuning: changing either means reindexing, because they decide where every
  document lives.
- **`?routing=` on search**, as in Elasticsearch, sending a query to the one
  shard that can hold its answers. A routed search is a single-index search:
  it costs what the unsharded engine costs and does everything the unsharded
  engine does.
- **Global IDF across shards.** A fanned-out search gives every shard the
  summed collection statistics of all of them, so a term is weighed against
  the whole corpus. Without it, scores from different shards are computed on
  different scales and merging them orders the results wrongly.
- **`number_of_shards` honoured** when translating an OpenSearch create-index
  body, in both the flat and nested spellings, as a string or a number.

### Measured

Two measurements, and they say different things because they ask different
questions.

**In process**, against 200,000 documents with every core busy
(`crates/kaus-index/tests/routing_vs_filter.rs`):

| | queries/s | |
|---|---:|---:|
| one index, narrowed by a tenant filter | 5,777 | — |
| 16 shards, routed | 125,917 | **21.8x** |

Both return an identical set of documents, which the test asserts before it
reports a timing. The difference is mechanism: a filtered query walks the text
query's postings across the whole corpus and discards fifteen sixteenths of
what it finds; a routed query never has those documents to discard.

**Over HTTP**, the same corpus through the server
([docs/comparison.md](docs/comparison.md)):

| | index/s | query/s | p95 ms | memory MB |
|---|---:|---:|---:|---:|
| Kaus 0.1 | 62,286 | 3,887 | 22.1 | 335 |
| Kaus 0.2, unsharded | 62,409 | 3,807 | 23.6 | 381 |
| Kaus 0.2, 16 shards routed | 42,419 | 11,209 | 5.9 | 477 |
| OpenSearch 2.17.1 | 45,058 | 4,421 | 17.5 | 2,559 |

Twenty-two times in process becomes **2.9x** through the server, because a
request carries HTTP and JSON that routing does not make cheaper. The
in-process figure is the search getting faster; the HTTP figure is what a
caller sees, and it is the one to plan with.

Three things to take from the second table. 0.2 did not cost 0.1 anything:
unsharded, the two are the same engine. Routed sharding is worth **2.5x
OpenSearch's query throughput at a fifth of the memory**, and its p95 is
better by more than its average is.

> **Superseded.** The OpenSearch row above was measured with **one shard and
> no routing** while the Kaus row had sixteen shards and a routing key, so
> each Kaus query searched a sixteenth of the corpus and each OpenSearch
> query searched all of it. The ratios in this section therefore measure the
> configuration as much as the engine. Measured with the same shard count on
> both sides, the figure is 1.7x, not 2.5x. See
> [docs/comparison.md](docs/comparison.md). Left in place because it was
> published, and deleting it would hide that.

And it indexes **within 6% of OpenSearch** -- 42,419 documents a second
against 45,058 -- while still giving up 32% against unsharded Kaus. That
last figure was 11,774 when sharding first landed, a fifth of unsharded, and
getting it here took two fixes: dividing the `--writer-threads` budget
between the shards instead of giving each the whole of it, and giving an
index one write log for all its shards instead of one each. What remains is
sixteen index commits a second against one; with commits out of the way
sixteen shards match one. So sharding is now a question of whether routing
suits the workload, rather than a write-throughput cliff to think twice
about.

### Not supported on a scattered search

Aggregations, collapse, an explicit sort and cursors refuse with an error that
says to pass `routing`. None can be merged correctly from each shard's
finished results — an average has lost its count, terms buckets have lost the
tail each shard trimmed, a collapse can return one group twice, a cursor
describes a position in one reader. Each could be made to return a plausible
number instead, and a plausible wrong number is the worst outcome available
here, because nothing downstream can tell it is wrong. All of them work on a
routed search.

### Also

- The feature inventory no longer claims Kaus has no replication and no
  backup. Both ship, both have CI jobs against a real Redpanda and a real S3
  server; two empty placeholder modules left beside the real ones had made the
  stale text look true.

## 0.1.0

The single-machine engine: one index, one copy, one binary. Write streams,
scroll, counters that re-rank without a reindex, exact aggregations,
replication over a shared log, snapshots to object storage, and an
Elasticsearch-compatible API. Measured against OpenSearch throughout — see
[docs/benchmarks.md](docs/benchmarks.md) and [docs/sizing.md](docs/sizing.md).

## Planned

**A cluster that does not need an operator to survive a node.** Placement
across machines, a query path that answers when a copy is unreachable, a second
copy of every shard, schemas that reach every node, and sorting and aggregating
across nodes have all landed. What is left is the part that needs agreement
among a majority of nodes, and what is built on it: automatic promotion when a
leader goes, and rebalancing a shard onto another node.

The measurements in [docs/sharding.md](docs/sharding.md) are still the reason
this is a version rather than a flag — distribution costs what it costs, and
the honest claim for it is capacity, not speed.
