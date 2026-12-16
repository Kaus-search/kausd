# Streaming indexes, and the measurement that says not to use one

An inverted index is built on write and paid for on write. That is the right
trade when many queries read the same corpus, and the wrong one when every
query reads one person's documents — a mailbox, a private archive, a
per-tenant log — because the index is being built for queries that never come.

So: name a field, and only that field (and the id) keeps a posting list.

```json
PUT /mail
{"streaming": "owner", "fields": {...}}
```

A query must then carry a `term` on that field. The engine looks the slice up
through the one posting list it kept, reads those documents, and evaluates the
whole query against each.

```json
{"query": {"type": "bool",
           "filter": [{"type": "term", "field": "owner", "value": "ada"}],
           "must":   [{"type": "match", "field": "body", "text": "invoice"}]}}
```

A query with no such clause is **refused**, not answered: answering it would
mean reading every document in the index, which is the cost this mode exists
to avoid.

## The measurement

The issue that asked for this said the crossover had to be measured and
published rather than hand-waved. Here it is. Four mailboxes, bodies of about
two hundred words, one slice queried:

| docs per slice | mode | write docs/s | query ms |
|---:|---|---:|---:|
| 100 | indexed | 3,856 | 0.04 |
| 100 | streaming | 4,034 | 0.99 |
| 1,000 | indexed | 21,863 | 0.06 |
| 1,000 | streaming | 24,024 | 8.44 |
| 10,000 | indexed | 47,212 | 0.37 |
| 10,000 | streaming | 53,651 | 99.19 |
| 50,000 | indexed | 61,458 | 2.30 |
| 50,000 | streaming | 59,404 | 470.07 |

**There is no crossover. Indexed wins at every size measured.**

Reproduce it with:

```bash
cargo test -p kaus-api --release --test streaming_crossover -- --ignored --nocapture
```

### Why, and what it actually tells us

Streaming buys about **10% on writes** and costs **20x to 200x on reads**. The
write saving is small because inverting the text is not where this engine
spends its write budget — the document store, the write-ahead log and the
commit are, and streaming mode pays all three exactly as the normal path does.

That is a more useful result than a crossover would have been. It says the
indexing cost this feature was built to avoid is not the bottleneck, and
points at [#33](https://github.com/Kaus-search/kausd/issues/33) — the commit,
which is where the write budget really goes — as the thing worth fixing.

An earlier version of this measurement used a three-word subject instead of a
body and found the same answer for the wrong reason: there was hardly any text
to invert, so of course not inverting it saved nothing. The corpus was changed
and the conclusion survived.

## So why is it here

Because the measurement is the deliverable, and you cannot measure a mode that
does not exist. It is correct, it is tested against the normal path for
identical answers, and if your corpus differs from this one — far more text
per document, far fewer documents per slice — the numbers above are the
procedure for finding out, not the answer.

Do not reach for it otherwise.

## What it costs beyond speed

**Relevance.** There are no postings for the text, so there is no document
frequency, so there is no BM25. A matching document scores 1.0. Sorting by a
fast field, ranking by an expression and aggregating all work exactly as they
do on a normal index.

**Only `term` and `terms` on the key count as a slice**, and only at the top
level or inside a `bool`'s `must` or `filter`. A clause under `should` does
not: another `should` could match a document from a different slice, so
treating it as the slice would read the wrong documents and answer
confidently from them.

The schema you get back from `GET /index` reports `indexed: false` on the
fields that are not inverted, because a schema claiming otherwise would make
every later explanation wrong.
