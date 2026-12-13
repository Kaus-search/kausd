# Making Kaus faster, and how we knew

This is the record of one optimisation pass: what was slow, how it was found, what
changed, and — just as important — two measurements that looked like results and
were not.

Every number here was produced by `kaus-bench` (Kaus against an older Kaus) or by
`kaus-parity` (Kaus against OpenSearch). Nothing is estimated. The headline
comparison against OpenSearch lives in [benchmarks.md](benchmarks.md); this document
is about the engine's own history and the method.

---

## The method, because it decided the findings

### Profile first; the guess was wrong

The gap against OpenSearch was widest on low-selectivity filters — `exists` over a
dense field was 13x slower. The obvious reading is that Lucene answers those from a
cached bitset while Kaus walks a posting list, and the obvious fix is a filter cache.

That reading was wrong. A sampling profile of the server under
`exists_dense_field` put **95% of the query in one call chain**:

```
drive_segment -> TopHitsSegmentCollector::collect -> SegmentSort::key
  -> first_key -> str_into -> StrColumn::ord_to_str -> Dictionary::ord_to_term
```

Not the posting walk. The *sort key*. For every one of the fifty thousand matching
documents, Kaus resolved the sort field's term ordinal into a heap-allocated
`String` — an sstable dictionary lookup and, where the block was compressed, a ZSTD
decompression — in order to rank the ten documents it would return.

No filter cache was built. The fix was to stop materialising text nobody reads.

### Interleaved A/B, because the machine lies

Running the **same binary twice** on the development laptop produced a median p95
ratio of **2.2**. A result smaller than that is indistinguishable from the video call
running in the background.

So `kaus-bench --compare-bin` loads two binaries with the same corpus and has them
answer the same case alternately, request by request, swapping which goes first.
Both engines meet the same noisy second. Comparisons between two separate runs are
not reported here at all.

### Wait for the merges, or measure them instead

Tantivy merges segments on background threads after a commit. A merge rewrites
postings and term dictionaries, so it competes for CPU and memory bandwidth with
anything querying at the same time, and from outside it is invisible except as
latency.

That is a trap with a nasty sign: **the faster an engine ingests, the more likely its
merge is still running when timing starts**, so an ingest *improvement* shows up as a
query *regression*. One change here appeared to make scored queries four times slower
for exactly that reason. `kaus-bench` now waits for the segment count to hold steady
before timing, and prints the count for both engines, because two engines holding the
same documents in a different number of segments are not comparable however carefully
the requests are timed.

---

## What changed

### 1. Sort keys compare term ordinals, not text

A segment's term dictionary is sorted, so **within one segment, ordinal order is
lexicographic order**. Sort keys for text fields are now carried as
`SortValue::StrOrd(u64)` through collection and compared as integers; the text is
resolved only for the documents that survive into the top-k, at harvest, before
anything crosses a segment boundary.

Ordinals from two segments name terms in two different dictionaries and are not
comparable. That is enforced rather than hoped for: `SortValue::to_value` refuses to
render an unresolved ordinal, and comparing one against text trips a `debug_assert`.

### 2. The document id, same treatment

With sort keys cheap, profiling moved to the next line of the same function: the
id. `BoundedTop` kept the Kaus document id for its final tie-break, resolved during
collection, which is another dictionary lookup per *matching* document — **86% of a
scored query's time**.

The id is a keyword fast field, so it is dictionary-encoded like any other, and the
same property applies. Collection now carries `Candidate::id_ord` and the text is
filled in at harvest for the survivors.

This is why `fuzzy_term_en` — a query with nothing text-sorted about it — got
dramatically faster: it matched eight thousand documents and paid for eight thousand
id lookups to return fifty.

### 3. Deserialization stopped guessing

`Document` used `#[serde(flatten)]` and `Value` used `#[serde(untagged)]`. Both make
serde buffer the input into its `Content` tree and then *probe*: an untagged enum
tries each variant in turn and builds a fully formatted error for every one that does
not match. Deserialising the string `"hello"` meant five failed attempts and five
formatted error messages before `Str` matched.

A profile of a bulk load put **96% of the request handler** inside
`FlatMapDeserializer` and `serde_json::Error::make_error`. Indexing was bottlenecked
on JSON parsing, not on Tantivy.

Both are now hand-written visitors: one pass, no buffering, no probing, no errors
built as control flow. Behaviour is pinned by tests generated from the derived
implementations *before* they were replaced, including the detail that surprises
everyone:

> A number never parses as `Value::Date`. A date is epoch milliseconds and
> serialises as a plain number, so the untagged order always matched `I64` first.
> Dates come from the schema, not from the wire.

### 4. A release profile

There wasn't one, so `cargo build --release` used `lto = false` and
`codegen-units = 16` — no inlining across the crate boundaries that the per-document
path crosses on every document. Fat LTO with a single codegen unit, measured on its
own with segment counts matched, was **55 cases faster, 0 slower**, median p95 ratio
0.853.

A `profiling` profile was added alongside it: release with debug symbols, so the
binary people run is the binary that gets profiled.

---

### 5. Aggregations group by ordinal too

The same mistake, one layer down. A `terms` aggregation counted into a
`HashMap<AggKey, u64>` keyed by a `String`, so every value of every matching
document cost a dictionary lookup and an allocation — to produce ten buckets.
`cardinality` was worse: a `HashSet<String>` with one insert per value.

Both now count by term ordinal and resolve once, at harvest, before the segment's
counts meet any other segment's. The per-segment key type that collapse already
used (`SegKey`) moved into `fields` and is now shared by all three.

Measured interleaved, both engines settled at three segments:

| Case | vs previous |
|---|---|
| `agg_cardinality` | **0.13x** |
| `agg_terms_multivalued` | **0.22x** |
| `agg_terms_keyword` | **0.33x** |
| `agg_with_query` | 0.40x |
| `agg_filter_nested` | 0.51x |

Purely numeric aggregations — `stats`, `range`, `value_count` — do not go through
this path and did not change: they first read 1.10-1.20x slower, which at 400
repetitions settled to 1.04x, inside the noise, while the new binary was carrying a
five-against-three segment disadvantage.

What makes this worth writing down is that it was invisible until the other fix
landed. While every query was paying to materialise the sort key and the id, the
aggregations' own string handling was a rounding error. It only became the top of
the profile once the larger cost was gone -- which is the ordinary shape of
optimisation work, and the reason to re-profile after each change rather than
working down a list written at the start.

### 6. Resolve a page of text in one pass, not one lookup at a time

Deep pagination was the worst case left against OpenSearch: 118ms against 10ms,
twelve times slower, while `from=20` on the same sort cost 5ms. A 23x jump between
page 3 and page 100 is not what paging deeper is supposed to cost.

The profile said ZSTD. Not the sort -- the quicksorts in `BoundedTop::prune` and
`finish` were 31 and 22 samples against 2874 in `ZSTD_decompressSequences` and 1438
in `StrColumn::ord_to_str`.

`ord_to_str` finds the sstable block holding its ordinal and decompresses it, every
time, with no memory of the last one. Resolving a page in *ranking* order therefore
walks the dictionary in random order: a block decompressed per result, the same
blocks over and over. `from=1000` sorted by `created_at` then `id` resolved about a
thousand sort keys and a thousand ids per segment -- the id field twice, once as the
sort key and once as the tie-break -- so roughly six thousand decompressions over a
dictionary of a few hundred blocks.

Tantivy already has the right primitive: `sorted_ords_to_term_cb` opens each block
once and streams through it. The page is now resolved column by column instead of
document by document -- sort ordinals, then ids, each sorted and resolved in one
pass -- and the old per-document path stays as the fallback for anything the batch
cannot resolve, so this changes the order of the work and not its meaning.

Collapse got the same treatment, and needed it more: it resolved one dictionary
lookup per *group*, and a collapse over a high-cardinality field makes thousands of
groups.

Measured interleaved, both engines settled at three segments:

| Case | vs previous |
|---|---|
| `pagination_deep_1000` | **0.03x** (118ms to 4.1ms) |
| `term_keyword` | **0.04x** |
| `wildcard_keyword` | 0.05x |
| `collapse_inner_hits` | **0.08x** |
| `collapse_author` | **0.12x** |
| `exists_dense_field` | 0.15x |
| the text queries | 0.17x - 0.33x |

Across the whole suite: 50 faster, 4 slower, median p95 ratio **0.195**. The four
slower are aggregation-only shapes that do not use this path at all and sit in the
same 1.04x-1.15x noise band described above.

This one is worth dwelling on. The cost was never in the query -- it was in handing
back the answer, and it scaled with the size of the page rather than with the work
the query did. `term_keyword` asks for 200 results and spent 26ms, almost all of it
decompressing the same dictionary blocks repeatedly. No amount of looking at the
posting walk would have found it.

## What did not change, and why

**No filter cache.** It was the plan until the profile said otherwise. Kaus may still
want one, but it is no longer the first thing to reach for, and building it would have
been a week spent on the second-biggest cost.

**Search is still single-threaded per query.** `--search-threads` exists and defaults
to `1`. Fanning one query across cores would improve every latency number here, and it
would do so by spending cores that concurrent queries need — and the engine Kaus is
measured against answers one shard on one thread. Turning it on quietly would make
that comparison dishonest. It is opt-in, and reported separately when it is used.

**The document is still stored twice**, once in Tantivy's stored fields and once in
the document store. Dropping the Tantivy copy would cut the on-disk index, but
`update_doc` and the existence checks read it, so it is a real refactor rather than a
flag, and it was the smallest and riskiest item on the list.

---

## Reproducing

```sh
# Kaus against an older Kaus, interleaved. The fast loop.
cargo build --release --bin kausd --bin kaus-bench
./target/release/kaus-bench \
  --kausd-bin ./target/release/kausd \
  --compare-bin /path/to/older/kausd \
  --docs 50000 --reps 200

# One shape, with a profiler attached to the server.
./target/release/kaus-bench --kausd-bin ./target/release/kausd \
  --only exists_dense_field --attach-secs 30 --reps 4000

# The honest comparison, against OpenSearch in Docker. ~17 minutes.
./scripts/parity/run.sh full
```

`--print-cases` dumps every query shape as JSON, so a case can be replayed by hand
outside the harness.

## 7. The tail is contention-sensitive, and that is a scheduling problem

Measured 2026-12-13, the same harness on the same machine as `docs/benchmarks.md`,
but with other containers running. Both engines slowed; only one spread out.

| | idle machine | machine under load |
|---|---|---|
| `match_en` Kaus p50 | 0.50 ms | 0.88 ms |
| `match_en` Kaus p95 | 0.54 ms | **2.08 ms** |
| `match_en` OpenSearch p95 | 1.28 ms | 1.68 ms |

Across all 60 cases under load, Kaus was faster at p50 on 31 and at p95 on only 20.
Median p50 was parity — 1.63 ms against 1.57 — and median p95 was not: 2.63 against
1.99. The distributions tell the story better than the medians: Kaus's p95 reaches
**3.2x its own p50** (`bool_should_msm_2`), while OpenSearch's worst spread is 1.8x.

The harness runs one request at a time. With no concurrent query to queue behind, a
p95 that is three times the p50 is not the query path being slow — it is one request
in twenty landing on top of something else. That something else is the commit tick
and Tantivy's background segment merges, which run on the same cores as the request
and are not bounded or throttled. On an idle eight-core machine there is enough
headroom that they never collide visibly; the idle p99 of 0.56 ms is the proof.
Remove the headroom and the collisions surface.

OpenSearch does not have this shape because it does not share: searches run in a
fixed-size pool with a bounded queue, and merges run in a throttled scheduler of
their own. The isolation costs throughput at the median and buys a predictable tail.

So the fix is not in the collectors. It is to stop background work from being able to
take every core: cap Tantivy's merge threads, and keep the commit tick off the
request path's cores. That has not been done yet, and until it is, the honest claim
is parity at the median and a wider tail under load — not parity outright.

**Caveat on both rows:** the idle numbers come from a different day's run. The two
columns are not an interleaved A/B, which is the standard this document otherwise
holds itself to, and the load was not controlled. What is solid is the within-run
comparison — Kaus against OpenSearch on the same machine at the same time, twice —
and both runs agree that Kaus's spread is the wider one.
