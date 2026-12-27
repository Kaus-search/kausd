# Demo seed corpus

`demo.json` is the corpus `docker compose up` loads via `wagond --seed`, so that
a fresh container is a working engine rather than an empty one.

## Format

One JSON object, matching `Seed` in `crates/wagon-server/src/seed.rs`:

```json
{
  "indices":   [ IndexSchema, ... ],
  "documents": { "<index>": [ Document, ... ] },
  "counters":  { "<index>": [ { "id": "<doc id>", "ops": [ CounterOp, ... ] } ] }
}
```

`IndexSchema`, `Document` and `CounterOp` are the real `wagon-core` types, so
this file is validated by the same code that serves the API — a typo is a
startup error, not a silently ignored key. Writes go through the normal path,
so the seed lands in the WAL and survives a restart. Counters are applied after
the documents.

**The seed is applied on every boot, not just the first.** Indices that already
exist are left alone, but the documents and counter ops are re-applied each
time, which bumps each document's version and appends to the WAL. For a fixed
demo corpus the *content* is unchanged, so this is harmless — but it is not a
no-op, and `--seed` is therefore for demos and schema bootstrapping, not a way
to load real data.

## What is in it

Seventeen documents across two indices, chosen to exercise the capability
targets in `SPEC.md` rather than to be realistic:

- `products` — W1 and W4: fast fields (`price`, `rating`, `in_stock`), hot
  counters (`views`, `likes`, `shares`) for expression ranking, and keyword
  fields worth aggregating on. `title` has `search_as_you_type` on.
- `phrases` — W2: Latin, Devanagari, Telugu and Japanese text, so tokenisation
  and prefix search can be eyeballed without finding extra data.

## Verifying a change

```sh
docker compose up -d
curl -s localhost:8080/v1/indices/products | jq .

# The query AST is externally tagged: every query node carries "type".
curl -s -XPOST localhost:8080/v1/indices/products/_search \
  -H 'content-type: application/json' \
  -d '{"query":{"type":"match","field":"title","text":"keyboard"},"size":5}' | jq .

# Non-Latin script, to eyeball tokenisation:
curl -s -XPOST localhost:8080/v1/indices/phrases/_search \
  -H 'content-type: application/json' \
  -d '{"query":{"type":"match","field":"text","text":"శోధన"},"size":5}' | jq .
```
