# Two-phase ranking

Ranking is one pass by default: every document that matches is scored by the
query, and an expensive ranking expression is paid for on every match rather
than on the matches that could plausibly win.

A `rerank` block splits that in two. The query ranks everything cheaply, the
best `window` of those are re-scored with an expression, and the page you
asked for is cut from the reordered result.

```json
{
  "query": {"type": "match", "field": "body", "text": "wagon"},
  "size": 3,
  "rerank": {
    "expr": "score() * saturation(field(\"quality\"), 5.0)",
    "window": 200
  }
}
```

`score()` inside `expr` is the **first phase's** score, so an expression can
refine the ranking rather than replace it. Everything `script_score` can do,
`expr` can do.

## What it costs, measured

Twenty documents whose text relevance runs exactly opposite to a `quality`
field — document 0 matches best and is worst, document 19 the other way
round. Asking for the top three:

| request | answer |
|---|---|
| no rerank | `0, 1, 2` — relevance decides |
| rerank on `quality`, window 20 | `19, 18, 17` — the second phase inverts it entirely |
| rerank on `quality`, **window 5** | `4, 3, 2` |
| `score() * saturation(quality, 5)`, window 20 | `16, 15, 17` — both matter |

**Read the third row.** A window of five means the second phase only ever saw
documents 0 to 4, so document 19 — the one the expression would have ranked
first — was discarded by the first phase and cannot come back. The answer is
the best of a bad window, and **nothing in the response says so**.

That is the trade the phase split is, not a bug in it: an exact ranking over
the whole match set costs the expensive expression on every match, which is
the cost `rerank` exists to avoid. Pick a window well above `from + size` and
most of the risk goes away; a window equal to `from + size` buys nothing,
because then the first phase has already chosen your page.

A window smaller than `from + size` is raised to it, because otherwise the
second phase could not fill the page.

## Sharding

The second phase runs **per shard**, after that shard's segments have been
merged — so a document that lost its own segment but would have won its shard
is still in the window. Each shard reranks its own window and the coordinator
merges the results, applying the paging once, globally.

There is **no third phase** over the merged set. An expression whose value
depends on documents held by other shards is not supported, and a shard with
a weak window cannot be rescued by a strong one elsewhere.

## Why this exists

It is what makes expensive ranking affordable, and it is the precondition for
vector search being usable beyond small corpora: a `knn` clause in the first
phase and a costlier expression in the second costs the expression on
`window` documents rather than on every vector in the index. See
[vector-search.md](vector-search.md).
