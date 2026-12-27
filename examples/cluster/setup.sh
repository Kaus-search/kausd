#!/usr/bin/env bash
# Create a sharded index across the three nodes and put documents in it.
#
# Run after `docker compose up -d`. Safe to run twice.
set -euo pipefail

A=${A:-http://localhost:8080}
B=${B:-http://localhost:8081}
C=${C:-http://localhost:8082}

say() { printf '\n\033[1m%s\033[0m\n' "$*"; }

say "Waiting for all three nodes"
for url in "$A" "$B" "$C"; do
  for _ in $(seq 1 60); do
    curl -fsS --max-time 2 "$url/healthz" >/dev/null 2>&1 && break
    sleep 1
  done
  curl -fsS --max-time 2 "$url/healthz" >/dev/null || { echo "  $url never came up"; exit 1; }
  echo "  $url ready"
done

say "Creating 'notes': four shards over three nodes, routed by tenant"
# Four shards and three nodes, so one node holds two. Which node holds which
# shard is stated here and not negotiated -- there is no allocator deciding
# it later and no rebalance to wait for. `routing_field` is what makes a
# search for one tenant reach one shard instead of all four.
curl -fsS -XPUT "$A/v1/indices/notes" -H 'content-type: application/json' -d '{
  "name": "notes",
  "id_field": "id",
  "routing_field": "tenant",
  "shards": 4,
  "shard_nodes": ["a", "b", "c", "a"],
  "fields": [
    {"name": "id",     "type": "keyword", "fast": true},
    {"name": "tenant", "type": "keyword", "fast": true},
    {"name": "title",  "type": "text"}
  ]
}' >/dev/null && echo "  created"

say "Indexing twelve documents, all through node A"
# One batch, carrying documents for all three nodes. A sharded index wants
# `_bulk` and not `_doc`: the batch is sorted by owning node and sent on, one
# request per node, so the client needs one address and not the topology.
# A single `_doc` is refused by a node that does not own that shard.
ndjson=""
n=0
for tenant in acme globex initech; do
  for title in "quarterly report" "incident review" "hiring plan" "roadmap"; do
    n=$((n + 1))
    ndjson="$ndjson{\"index\":{\"_index\":\"notes\",\"_id\":\"$n\"}}
{\"id\":\"$n\",\"tenant\":\"$tenant\",\"title\":\"$title\"}
"
  done
done
printf '%s' "$ndjson" | curl -fsS -XPOST "$A/notes/_bulk?refresh=true" \
  -H 'content-type: application/x-ndjson' --data-binary @- \
  | python3 -c 'import sys,json; d=json.load(sys.stdin); print("  errors:", d["errors"])'
echo "  $n documents, one batch, split across three nodes"

say "A routed search: one tenant, so one shard, so one node"
# `?routing=` is what narrows this. A `term` query on the routing field looks
# equivalent and is not -- the engine does not read your query to guess a
# shard, so without the parameter this would ask all three nodes.
curl -fsS -XPOST "$A/notes/_search?routing=acme" -H 'content-type: application/json' \
  -d '{"query":{"term":{"tenant":"acme"}},"size":20}' \
  | python3 -c 'import sys,json; d=json.load(sys.stdin); print("  hits:", d["hits"]["total"]["value"])'

say "An unrouted search: every node asked, results merged"
curl -fsS -XPOST "$C/notes/_search" -H 'content-type: application/json' \
  -d '{"query":{"match":{"title":"report"}},"size":20}' \
  | python3 -c 'import sys,json; d=json.load(sys.stdin); print("  hits:", d["hits"]["total"]["value"], "(one per tenant, from three different shards)")'

cat <<'NEXT'

Now try stopping a node:

    docker stop wagon-c

A search routed to a tenant on A or B still answers -- its shard is alive and
it never needed C. One routed to a tenant on C, and any unrouted search, fails
and says so rather than quietly returning fewer results. That is the honest
answer, because there is no replica of that shard here. Give a shard two nodes
in `shard_nodes` and the story changes.

    docker start wagon-c

NEXT
