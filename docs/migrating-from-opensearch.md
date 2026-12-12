# Migrating from OpenSearch

Two things are true at once, and the second is the reason this page is long:

- Moving an index to Kaus is mechanical and the tooling does most of it.
- An OpenSearch snapshot cannot be loaded into Kaus, and no amount of work here
  would change that.

## Why a snapshot cannot be restored

An OpenSearch snapshot is a copy of Lucene's own files. Listing one shows
`.cfs`, `.cfe`, `.si`, `.fnm`, `.dvd`, `.dvm`, `.tim`, `.tip`, `.pos`, `.kdd`,
`.kdi`, `.kdm`, `.nvd`, `.nvm` — every one a Lucene codec format: BlockTree term
dictionaries, BKD trees for numerics, Lucene's doc-values columns, its compound
segment container.

Kaus stores postings and dictionaries through Tantivy, which uses sstable term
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
kausctl migrate schema mapping.json --name my-index --id-field id --out schema.json
```

The schema goes to standard output (or `--out`); the report goes to standard
error, so redirecting one cannot swallow the other. Pass `--strict` to exit
non-zero unless every field translated exactly.

The report is the point. It names every field that will not survive the move and
every one that survives with a difference. Nothing is guessed and nothing is
dropped silently, because a mapping translator that quietly approximates gives
you an index that builds, queries, and is wrong months later.

```
kausctl index create my-index schema.json
```

### 2. Know what the report is telling you

**Dropped — these fields will not exist.**

| OpenSearch | Why |
|---|---|
| `nested` | Nested documents match independently of their parent. Flattening would change which documents match, silently. |
| `geo_point`, `geo_shape` | No geospatial support. |
| `ip` | No IP type; a `keyword` would not give you range or CIDR matching. |
| `dense_vector`, `knn_vector` | No vector search. |
| `*_range` | Range fields hold an interval per document; Kaus holds a value. |
| `completion` | Kaus does search-as-you-type with `search_as_you_type` on a text field instead, which you declare yourself. |

**Approximated — these exist, with a difference you must act on.**

*Dates.* Kaus takes epoch milliseconds and nothing else. OpenSearch returns
whatever was indexed, ISO 8601 by default. **Every date field needs converting as
the documents move**, which is why every date field is reported whatever its
mapping says.

*Analyzers.* Only analyzers registered with Kaus exist. A field mapped to
`english` or any other unregistered analyzer is translated to `standard`, and
tokenisation will differ — stemming in particular. Register a matching analyzer
before loading documents if recall matters.

*Multi-fields.* `title.keyword` is derived automatically in OpenSearch. Kaus has
no multi-fields, so it becomes an ordinary field, and **the migration has to fill
it with a copy of the parent's value**. Skip that and nothing fails: the field is
simply empty, and aggregating or sorting on it returns no buckets.

*Objects.* `author.name` stays `author.name` — dotted, flat, the same name your
existing queries already use.

### 3. Move the documents

Read from the live cluster and write through `_bulk`. Any scrolling client will
do; what matters is what happens between reading and writing:

- Send the id as `"id"` in the document body. Kaus writes it into whatever field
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

### 4. Check before cutting over

Index both, query both, compare. `scripts/parity/run.sh` does exactly this — it
is how this engine is tested against OpenSearch, and it is the same question you
are asking. See [verification.md](verification.md).

## What you give up, and what you gain

Giving up: a cluster, replicas and automatic failover; nested documents;
geospatial; vectors; Painless; and the parts of the query DSL
[COMPARISON.md](../COMPARISON.md) lists as absent.

Gaining: one process to run, counters that update in place without a reindex,
ranking expressions compiled rather than interpreted, and the latency in
[benchmarks.md](benchmarks.md).

Whether that trade is a good one depends entirely on whether the list above
contains something you use. Read the report the translator gives you — it is
the honest answer for your mapping, which this page cannot be.
