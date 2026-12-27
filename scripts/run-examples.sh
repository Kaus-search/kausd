#!/usr/bin/env bash
# Run every example in examples/queries against a real server and check that
# each one still answers.
#
# An example that no longer works is worse than no example: it is a documented
# promise that fails the first time someone tries it. So this runs them, and it
# asserts on what each one is for -- the facet example must return buckets, the
# collapse example must return one document per author, the scroll example must
# walk the whole corpus -- rather than merely checking for HTTP 200.
#
#   ./scripts/run-examples.sh
#
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
target="${CARGO_TARGET_DIR:-$root/target}"
port="${PORT:-18777}"
dir="$(mktemp -d)"
pid=""

cleanup() {
  [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
  [ -n "$pid" ] && wait "$pid" 2>/dev/null || true
  rm -rf "$dir"
}
trap cleanup EXIT

echo "==> building wagond"
(cd "$root" && cargo build --release --bin wagond 2>&1 | tail -1)

echo "==> starting wagond on port $port"
"$target/release/wagond" --data-dir "$dir" --addr "127.0.0.1:$port" \
  --commit-interval-ms 200 > "$dir/wagond.log" 2>&1 &
pid=$!

for _ in $(seq 1 60); do
  curl -sf --max-time 2 "localhost:$port/healthz" > /dev/null 2>&1 && break
  sleep 1
done
curl -sf --max-time 2 "localhost:$port/healthz" > /dev/null 2>&1 || {
  echo "wagond did not start:"; tail -20 "$dir/wagond.log"; exit 1; }

echo "==> creating the index and loading the demo corpus"
curl -sf -XPUT "localhost:$port/v1/indices/posts" \
  -H 'content-type: application/json' \
  -d @"$root/examples/posts-schema.json" > /dev/null

python3 - "$root/examples/demo-corpus.json" > "$dir/corpus.ndjson" <<'PY'
import json, sys
for doc in json.load(open(sys.argv[1])):
    print(json.dumps({"op": "index", "doc": doc}, ensure_ascii=False))
PY

curl -sf -XPOST "localhost:$port/v1/indices/posts/_bulk?refresh=true" \
  -H 'content-type: application/json' \
  --data-binary @"$dir/corpus.ndjson" > "$dir/bulk.json"
python3 - "$dir/bulk.json" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
if r.get("errors"):
    bad = [i for i in r["items"] if i.get("status", 200) >= 400]
    raise SystemExit("bulk failed: " + json.dumps(bad[:2]))
PY

# The trending example ranks on counters, so give it counters to rank on.
# Without this it still runs, and every document scores the same, which would
# make the example look like it works while demonstrating nothing.
echo "==> bumping counters so the ranked feed has something to rank"
for i in 1 2 3 6 7 11 16 21 26 31; do
  curl -sf -XPOST "localhost:$port/v1/indices/posts/docs/p$i/_counters" \
    -H 'content-type: application/json' \
    -d "{\"likes\": $((i * 7)), \"comments\": $((i * 2))}" > /dev/null || true
done
curl -sf -XPOST "localhost:$port/v1/indices/posts/_refresh" > /dev/null

fail=0
run() {                         # run <file> <jq-ish python assertion>
  local file="$1" check="$2" name
  name="$(basename "$file" .json)"
  local body
  body="$(python3 -c 'import json,sys; print(json.dumps(json.load(open(sys.argv[1]))["request"]))' "$file")"
  local out="$dir/$name.out"
  if ! curl -sf -XPOST "localhost:$port/v1/indices/posts/_search" \
       -H 'content-type: application/json' -d "$body" -o "$out"; then
    echo "  FAIL $name: the request was rejected"
    [ -f "$out" ] && head -c 300 "$out" && echo
    fail=1; return
  fi
  if python3 -c "$check" "$out"; then
    echo "  ok   $name"
  else
    echo "  FAIL $name: ran, but did not do what the example is for"
    head -c 300 "$out"; echo
    fail=1
  fi
}

echo "==> running every example"
q="$root/examples/queries"

run "$q/01-search-box.json" '
import json,sys; d=json.load(open(sys.argv[1]))
sys.exit(0 if d["total"] > 0 and d["hits"] else 1)'

run "$q/02-autocomplete.json" '
import json,sys; d=json.load(open(sys.argv[1]))
sys.exit(0 if d["hits"] else 1)'

run "$q/03-typo-tolerance.json" '
import json,sys; d=json.load(open(sys.argv[1]))
sys.exit(0 if d["total"] > 0 else 1)'

run "$q/04-filtered-listing.json" '
import json,sys; d=json.load(open(sys.argv[1]))
ts=[h["source"]["created_at"] for h in d["hits"]]
sys.exit(0 if d["total"] == 10 and ts == sorted(ts, reverse=True) else 1)'

run "$q/05-facets.json" '
import json,sys; d=json.load(open(sys.argv[1]))
a=d["aggs"]
sys.exit(0 if a["by_tag"]["buckets"] and len(a["by_language"]["buckets"]) == 6
         and sum(b["doc_count"] for b in a["by_age"]["buckets"]) == 60 else 1)'

run "$q/06-one-per-author.json" '
import json,sys; d=json.load(open(sys.argv[1]))
authors=[h["source"]["author_id"] for h in d["hits"]]
sys.exit(0 if authors and len(authors) == len(set(authors)) else 1)'

run "$q/07-trending.json" '
import json,sys; d=json.load(open(sys.argv[1]))
s=[h["score"] for h in d["hits"]]
sys.exit(0 if len(s) > 1 and s == sorted(s, reverse=True) and s[0] > s[-1] else 1)'

run "$q/08-analytics.json" '
import json,sys; d=json.load(open(sys.argv[1]))
a=d["aggs"]
sys.exit(0 if a["distinct_authors"]["value"] == 6
         and a["posts_counted"]["value"] == 60
         and a["date_spread"]["count"] == 60
         and len(a["per_language"]["buckets"]) == 6 else 1)'

run "$q/09-exact-lookup.json" '
import json,sys; d=json.load(open(sys.argv[1]))
sys.exit(0 if d["total"] == 5 else 1)'

# Scroll is a sequence rather than one request, and it lives on the
# Elasticsearch-compatible endpoint, so it is driven here rather than by run().
echo "==> walking the whole index with a scroll (10-export-scroll)"
first="$(curl -sf -XPOST "localhost:$port/posts/_search?scroll=5m" \
  -H 'content-type: application/json' -d '{"query":{"match_all":{}},"size":25}')"
seen="$(python3 -c '
import json,sys; d=json.loads(sys.argv[1]); print(len(d["hits"]["hits"]))' "$first")"
sid="$(python3 -c '
import json,sys; print(json.loads(sys.argv[1])["_scroll_id"])' "$first")"
pages=1
while :; do
  page="$(curl -sf -XPOST "localhost:$port/_search/scroll" \
    -H 'content-type: application/json' -d "{\"scroll\":\"5m\",\"scroll_id\":\"$sid\"}")"
  n="$(python3 -c '
import json,sys; print(len(json.loads(sys.argv[1])["hits"]["hits"]))' "$page")"
  [ "$n" = 0 ] && break
  seen=$((seen + n)); pages=$((pages + 1))
  sid="$(python3 -c '
import json,sys; print(json.loads(sys.argv[1])["_scroll_id"])' "$page")"
  [ "$pages" -gt 20 ] && { echo "  FAIL scroll: did not terminate"; fail=1; break; }
done
curl -sf -XDELETE "localhost:$port/_search/scroll" \
  -H 'content-type: application/json' -d "{\"scroll_id\":[\"$sid\"]}" > /dev/null || true
if [ "$seen" = 60 ]; then
  echo "  ok   10-export-scroll: walked all 60 documents in $pages pages"
else
  echo "  FAIL 10-export-scroll: saw $seen of 60 documents"
  fail=1
fi

echo
if [ "$fail" = 0 ]; then
  echo "every example works."
else
  echo "some examples are broken. They are documentation: fix them or delete them."
  exit 1
fi
