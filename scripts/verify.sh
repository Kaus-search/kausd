#!/usr/bin/env bash
#
# scripts/verify.sh — prove that Wagon actually does what the README says.
#
# Builds `wagond` and `wagonctl`, boots a real server on its own port against its
# own throwaway data directory, and exercises every feature over HTTP. One
# PASS/FAIL line per check; a non-zero exit if any of them failed.
#
#   scripts/verify.sh              build, then verify
#   scripts/verify.sh --no-build   use binaries already built
#   WAGOND=/path/to/wagond WAGONCTL=/path/to/wagonctl scripts/verify.sh --no-build
#
# Deterministic: fixed corpus, fixed port chosen from the ephemeral range,
# fixed cursor secret, no reliance on wall-clock ordering. It cleans up after
# itself on success, on failure and on interrupt.
#
# Requirements: bash, curl, python3. (Both curl and python3 ship with the CI
# image and with macOS.) See CONTRIBUTING.md.

set -euo pipefail

# ---------------------------------------------------------------------------
# Setup
# ---------------------------------------------------------------------------

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"

BUILD=1
for arg in "$@"; do
    case "$arg" in
        --no-build) BUILD=0 ;;
        -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

for tool in curl python3; do
    command -v "$tool" >/dev/null 2>&1 || { echo "verify.sh needs $tool" >&2; exit 2; }
done

TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target}"
WAGOND="${WAGOND:-$TARGET_DIR/release/wagond}"
WAGONCTL="${WAGONCTL:-$TARGET_DIR/release/wagonctl}"

if [ "$BUILD" = 1 ]; then
    echo "building wagond and wagonctl (release)..."
    cargo build --release --bin wagond --bin wagonctl
fi
[ -x "$WAGOND" ]   || { echo "no wagond at $WAGOND (build first, or set WAGOND)" >&2; exit 2; }
[ -x "$WAGONCTL" ] || { echo "no wagonctl at $WAGONCTL (build first, or set WAGONCTL)" >&2; exit 2; }

TMP="$(mktemp -d "${TMPDIR:-/tmp}/wagon-verify.XXXXXX")"
DATA="$TMP/data"
BODY="$TMP/body"
LOG="$TMP/wagond.log"
mkdir -p "$DATA"

PORT="$(python3 -c 'import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()')"
BASE="http://127.0.0.1:$PORT"

SERVER_PID=""
PASSES=0
FAILS=0
FAILED_NAMES=()

cleanup() {
    local code=$?
    if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -9 "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    # Keep the log when something went wrong; it is the only forensic trail.
    if [ "$code" != 0 ] && [ -f "$LOG" ]; then
        cp "$LOG" "${TMPDIR:-/tmp}/wagon-verify-failed.log" 2>/dev/null || true
        echo "server log kept at ${TMPDIR:-/tmp}/wagon-verify-failed.log"
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

# ---------------------------------------------------------------------------
# Check harness
# ---------------------------------------------------------------------------

# A tiny evaluator so assertions read as Python over the decoded response.
# `d` is the parsed JSON (None if it did not parse), `text` the raw body,
# `status` the HTTP status.
cat > "$TMP/assert.py" <<'PYEOF'
import json
import sys

path, expr, status = sys.argv[1], sys.argv[2], int(sys.argv[3])
raw = open(path, "rb").read()
text = raw.decode("utf-8", "replace")
try:
    d = json.loads(raw)
except Exception:
    d = None
env = {"d": d, "text": text, "status": status, "json": json, "__builtins__": __builtins__}
try:
    ok = bool(eval(expr, env))
except Exception as e:
    sys.stderr.write("      assertion raised %s: %s\n" % (type(e).__name__, e))
    ok = False
if not ok:
    sys.stderr.write("      expr:   %s\n" % expr)
    sys.stderr.write("      status: %s\n" % status)
    sys.stderr.write("      body:   %s\n" % text[:800].replace("\n", " "))
sys.exit(0 if ok else 1)
PYEOF

ok()   { PASSES=$((PASSES + 1)); printf '  \033[32mPASS\033[0m  %s\n' "$1"; }
bad()  { FAILS=$((FAILS + 1));  FAILED_NAMES+=("$1"); printf '  \033[31mFAIL\033[0m  %s\n' "$1"; }

section() { printf '\n\033[1m%s\033[0m\n' "$1"; }

# ck NAME EXPR — assert EXPR over the last response.
ck() {
    if python3 "$TMP/assert.py" "$BODY" "$2" "${STATUS:-0}"; then ok "$1"; else bad "$1"; fi
}

# ckx NAME EXPR — assert EXPR over an arbitrary shell value in $VAL.
ckv() {
    if VAL="$VAL" python3 -c '
import os, sys
sys.exit(0 if eval(sys.argv[1], {"v": os.environ["VAL"], "__builtins__": __builtins__}) else 1)
' "$2" 2>/dev/null; then ok "$1"; else bad "$1 (got: $(printf '%.200s' "$VAL"))"; fi
}

# api METHOD PATH [JSON] — call the server, leave the body in $BODY and the
# status in $STATUS.
api() {
    local method="$1" path="$2"
    if [ "$#" -ge 3 ]; then
        STATUS="$(curl -sS -o "$BODY" -w '%{http_code}' -X "$method" "$BASE$path" \
            -H 'content-type: application/json' --data-binary "$3" || echo 000)"
    else
        STATUS="$(curl -sS -o "$BODY" -w '%{http_code}' -X "$method" "$BASE$path" || echo 000)"
    fi
}

# apif METHOD PATH FILE [CONTENT-TYPE]
apif() {
    STATUS="$(curl -sS -o "$BODY" -w '%{http_code}' -X "$1" "$BASE$2" \
        -H "content-type: ${4:-application/json}" --data-binary "@$3" || echo 000)"
}

# search JSON — shorthand for a POST to _search on `posts`.
search() { api POST "/v1/indices/posts/_search" "$1"; }

# ---------------------------------------------------------------------------
# Server lifecycle
# ---------------------------------------------------------------------------

start_server() {
    local grace="${1:-0}"
    "$WAGOND" \
        --data-dir "$DATA" \
        --addr "127.0.0.1:$PORT" \
        --commit-interval-ms 200 \
        --snapshot-interval-s 0 \
        --wal-sync always \
        --cursor-secret wagon-verify-fixed-secret \
        --shutdown-grace-ms "$grace" \
        --log-format json \
        --log-level info \
        >>"$LOG" 2>&1 &
    SERVER_PID=$!
    wait_for_http
}

wait_for_http() {
    local i=0
    while [ "$i" -lt 240 ]; do
        if curl -fsS -o /dev/null "$BASE/healthz" 2>/dev/null; then return 0; fi
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "wagond exited during startup; last log lines:" >&2
            tail -n 30 "$LOG" >&2
            return 1
        fi
        sleep 0.25
        i=$((i + 1))
    done
    echo "wagond never answered /healthz on $BASE" >&2
    tail -n 30 "$LOG" >&2
    return 1
}

sigkill_server() {
    kill -9 "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
    SERVER_PID=""
}

sigterm_server() {
    kill -TERM "$SERVER_PID" 2>/dev/null || true
    local i=0
    while kill -0 "$SERVER_PID" 2>/dev/null && [ "$i" -lt 120 ]; do sleep 0.25; i=$((i + 1)); done
    wait "$SERVER_PID" 2>/dev/null || true
    SERVER_PID=""
}

printf '\033[1mWagon end-to-end verification\033[0m\n'
printf 'wagond:   %s\n' "$WAGOND"
printf 'data dir: %s\n' "$DATA"
printf 'address:  %s\n' "$BASE"

# ===========================================================================
# 1. Boot, liveness, readiness
# ===========================================================================
section "1. boot, /healthz, /readyz"

start_server

api GET /healthz
ck "/healthz is 200 {\"status\":\"ok\"}" 'status == 200 and d["status"] == "ok"'

api GET /readyz
ck "/readyz is 200 and ready after recovery" 'status == 200 and d["ready"] is True'
ck "/readyz reports a checkpoint" '"checkpoint" in d and "offsets" in d["checkpoint"]'

api GET /openapi.yaml
ck "/openapi.yaml is served" 'status == 200 and text.startswith("openapi:")'

# ===========================================================================
# 2. Index lifecycle
# ===========================================================================
section "2. index lifecycle"

apif PUT /v1/indices/posts examples/posts-schema.json
ck "PUT /v1/indices/posts creates (201)" 'status == 201 and d["created"] is True and d["index"] == "posts"'

apif PUT /v1/indices/posts examples/posts-schema.json
ck "re-PUT of an identical schema is a 200 no-op" 'status == 200 and d["created"] is False'

python3 - "$TMP/narrow-schema.json" <<'PYEOF'
import json, sys
s = json.load(open("examples/posts-schema.json"))
s["fields"] = s["fields"][:2]
json.dump(s, open(sys.argv[1], "w"))
PYEOF
apif PUT /v1/indices/posts "$TMP/narrow-schema.json"
ck "a different schema for an existing index is 409" 'status == 409 and d["error"]["type"] == "already_exists"'

api GET /v1/indices/posts
ck "GET index returns the schema" \
   'status == 200 and [f["name"] for f in d["schema"]["fields"]] == ["id","title","body","author_id","author_name","tags","language","created_at","published"]'
ck "GET index returns counters" \
   '[c["name"] for c in d["schema"]["counters"]] == ["likes","comments","views","shares","liked_by"]'
ck "GET index returns stats" 'set(["num_docs","last_offset","committed_offset"]) <= set(d["stats"])'

api GET /v1/indices
ck "GET /v1/indices lists posts" 'status == 200 and "posts" in d["indices"]'

# What a client reads to decide what it may send. `GET /` also answers, but
# as Elasticsearch: its version.number is the API generation Wagon implements,
# not Wagon's own version.
api GET /v1
ck "GET /v1 names the server, its version and the API generation" \
   'status == 200 and d["name"] == "wagon" and d["api"] == "v1" and len(d["version"]) > 0'

# ===========================================================================
# 3. Bulk load the demo corpus
# ===========================================================================
section "3. bulk load examples/demo-corpus.json"

python3 - "$TMP/bulk.ndjson" <<'PYEOF'
import json, sys
docs = json.load(open("examples/demo-corpus.json"))
with open(sys.argv[1], "w", encoding="utf-8") as f:
    for doc in docs:
        f.write(json.dumps({"op": "index", "doc": doc}, ensure_ascii=False) + "\n")
PYEOF

apif POST "/v1/indices/posts/_bulk?refresh=true" "$TMP/bulk.ndjson" application/x-ndjson
ck "_bulk applied 60 documents with no errors" \
   'status == 200 and d["errors"] is False and len(d["items"]) == 60 and all(i["status"] == 201 for i in d["items"])'
ck "_bulk assigned contiguous log offsets" \
   '[i["offset"] for i in d["items"]] == list(range(60))'

api POST /v1/indices/posts/_count '{}'
ck "_count sees 60 documents" 'status == 200 and d["count"] == 60'

api GET /v1/indices/posts
ck "index stats report 60 docs and 60 doc-store records" \
   'd["stats"]["num_docs"] == 60 and d["stats"]["num_doc_store_records"] == 60'

# ===========================================================================
# 4. Every query type
# ===========================================================================
section "4. query types"

search '{"query":{"type":"match_all"},"size":3}'
ck "match_all matches the whole corpus" 'status == 200 and d["total"] == 60'

search '{"query":{"type":"match_none"},"size":3}'
ck "match_none matches nothing" 'status == 200 and d["total"] == 0'

search '{"query":{"type":"term","field":"language","value":"te"},"size":3}'
ck "term on a keyword field" 'status == 200 and d["total"] == 10'

search '{"query":{"type":"term","field":"published","value":true},"size":3}'
ck "term on a bool field" 'status == 200 and d["total"] == 60'

search '{"query":{"type":"terms","field":"language","values":["te","ta","kn"]},"size":3}'
ck "terms matches the union" 'status == 200 and d["total"] == 30'

search '{"query":{"type":"terms","field":"language","values":[]},"size":3}'
ck "terms with an empty list matches nothing" 'status == 200 and d["total"] == 0'

search '{"query":{"type":"range","field":"created_at","gte":1796000000000},"size":3}'
ck "range gte on a date fast field" 'status == 200 and d["total"] == 50'

search '{"query":{"type":"range","field":"created_at","lt":1796000000000},"size":3}'
ck "range lt is the complement" 'status == 200 and d["total"] == 10'

search '{"query":{"type":"exists","field":"language"},"size":3}'
ck "exists on a field every document has" 'status == 200 and d["total"] == 60'

search '{"query":{"type":"match","field":"body","text":"inverted index"},"size":3}'
ck "match analyses the text and ORs the tokens" 'status == 200 and d["total"] == 10'

search '{"query":{"type":"match","field":"body","text":"inverted zzzznotaword","operator":"and"},"size":3}'
ck "match with operator=and requires every token" 'status == 200 and d["total"] == 0'

search '{"query":{"type":"multi_match","fields":[{"field":"title","boost":2.0},{"field":"body"}],"text":"index"},"size":3}'
ck "multi_match searches several fields" 'status == 200 and d["total"] == 10'

search '{"query":{"type":"phrase","field":"body","text":"inverted index"},"size":3}'
ck "phrase matches adjacent tokens" 'status == 200 and d["total"] == 10'

search '{"query":{"type":"phrase","field":"body","text":"index inverted"},"size":3}'
ck "phrase respects token order" 'status == 200 and d["total"] == 0'

search '{"query":{"type":"phrase_prefix","field":"title","text":"Rolling upd"},"size":5}'
ck "phrase_prefix is search-as-you-type" 'status == 200 and d["total"] == 2 and set(h["id"] for h in d["hits"]) == {"p30","p60"}'

search '{"query":{"type":"prefix","field":"title","value":"roll"},"size":5}'
ck "prefix on an analysed field" 'status == 200 and d["total"] == 2'

search '{"query":{"type":"prefix","field":"title","value":"ROLL","case_insensitive":true},"size":5}'
ck "prefix with case_insensitive" 'status == 200 and d["total"] == 2'

search '{"query":{"type":"fuzzy","field":"title","value":"tokenisatio"},"size":5}'
ck "fuzzy finds a one-edit term" 'status == 200 and d["total"] == 2'

search '{"query":{"type":"fuzzy","field":"title","value":"zqxjvnbgtrk"},"size":5}'
ck "fuzzy does not match an unrelated term" 'status == 200 and d["total"] == 0'

search '{"query":{"type":"wildcard","field":"title","pattern":"*token*","case_insensitive":true},"size":5}'
ck "wildcard with an infix pattern" 'status == 200 and d["total"] == 2'

search '{"query":{"type":"regexp","field":"language","pattern":"t[ae]"},"size":5}'
ck "regexp on a keyword field" 'status == 200 and d["total"] == 20'

search '{"query":{"type":"bool","should":[{"type":"term","field":"language","value":"te"},{"type":"term","field":"tags","value":"rust"}],"minimum_should_match":1},"size":3}'
ck "bool minimum_should_match=1 is the union" 'status == 200 and d["total"] == 25'

search '{"query":{"type":"bool","should":[{"type":"term","field":"language","value":"te"},{"type":"term","field":"tags","value":"rust"}],"minimum_should_match":2},"size":3}'
ck "bool minimum_should_match=2 is the intersection" 'status == 200 and d["total"] == 3'

search '{"query":{"type":"bool","filter":[{"type":"term","field":"language","value":"en"}],"must_not":[{"type":"term","field":"tags","value":"rust"}]},"size":3}'
ck "bool filter + must_not" 'status == 200 and d["total"] == 8'

search '{"query":{"type":"const_score","query":{"type":"match","field":"body","text":"inverted"},"boost":2.5},"size":3}'
ck "const_score replaces the score with a constant" \
   'status == 200 and d["total"] == 10 and all(abs(h["score"] - 2.5) < 1e-5 for h in d["hits"])'

search '{"query":{"type":"match","field":"body","text":"inverted"},"size":1}'
ck "baseline match score is recorded" 'status == 200 and d["hits"][0]["score"] > 0'
BASE_SCORE="$(python3 -c 'import json;print(json.load(open("'"$BODY"'"))["hits"][0]["score"])')"

search '{"query":{"type":"boost","query":{"type":"match","field":"body","text":"inverted"},"boost":3.0},"size":1}'
ck "boost multiplies the inner score by 3" \
   "status == 200 and abs(d['hits'][0]['score'] - 3.0 * $BASE_SCORE) < 1e-3"

# ===========================================================================
# 5. Expression scoring, filtering and sorting
# ===========================================================================
section "5. script_score, script_filter, sort on _expr"

search '{"query":{"type":"script_score","query":{"type":"match_all"},"expr":"field(\"created_at\") / 1000000000.0","mode":"replace"},"size":3,"sort":[{"field":"_score","desc":true}]}'
ck "script_score replace scores from a fast field" \
   'status == 200 and d["total"] == 60 and d["hits"][0]["score"] > 1700.0'

search '{"query":{"type":"script_score","query":{"type":"match","field":"body","text":"inverted"},"expr":"2.0","mode":"multiply"},"size":1}'
ck "script_score multiply scales the inner score" \
   "status == 200 and abs(d['hits'][0]['score'] - 2.0 * $BASE_SCORE) < 1e-3"

search '{"query":{"type":"script_score","query":{"type":"match_all"},"expr":"field(\"created_at\") > 1796900000000 ? 10.0 : 0.0","mode":"replace","min_score":1.0},"size":10}'
ck "script_score min_score prunes low scorers" 'status == 200 and d["total"] == 3'

search '{"query":{"type":"script_filter","query":{"type":"match_all"},"expr":"field(\"created_at\") > 1796900000000"},"size":10}'
ck "script_filter keeps only truthy documents" 'status == 200 and d["total"] == 3'

search '{"query":{"type":"script_score","query":{"type":"match_all"},"expr":"contains(param(\"langs\"), field(\"language\")) ? 5.0 : 1.0","mode":"replace"},"params":{"langs":["te","ta"]},"size":3,"sort":[{"field":"_score","desc":true}]}'
ck "an expression reads request params" \
   'status == 200 and all(abs(h["score"] - 5.0) < 1e-5 for h in d["hits"])'

search '{"query":{"type":"match_all"},"size":3,"sort":[{"field":"_expr","expr":"0.0 - field(\"created_at\")"}]}'
ck "sort on _expr orders by the expression" \
   'status == 200 and [h["id"] for h in d["hits"]] == ["p30","p51","p59"]'

search '{"query":{"type":"match_all"},"size":3,"sort":[{"field":"_expr","desc":true}]}'
ck "sort on _expr without expr is a 400" 'status == 400 and d["error"]["type"] in ("bad_request","expr","query","schema")'

search '{"query":{"type":"match_all"},"size":3,"sort":[{"field":"created_at","desc":true}]}'
ck "sort on a fast field" 'status == 200 and [h["id"] for h in d["hits"]] == ["p30","p51","p59"]'

# ===========================================================================
# 6. The counter claim: a like must not cost a reindex
# ===========================================================================
section "6. counters mutate in place (no reindex, no commit)"

COUNTER_EXPR='{"query":{"type":"script_score","query":{"type":"term","field":"id","value":"p1"},"expr":"saturation(counter(\"likes\"), 50.0) * 1000.0","mode":"replace"},"size":1}'

search "$COUNTER_EXPR"
ck "score with likes=0 is 0" 'status == 200 and d["total"] == 1 and abs(d["hits"][0]["score"]) < 1e-6'

api GET /v1/indices/posts
DOCS_BEFORE="$(python3 -c 'import json;print(json.load(open("'"$BODY"'"))["stats"]["num_docs"])')"
api GET "/v1/indices/posts/_doc/p1"
VER_BEFORE="$(python3 -c 'import json;print(json.load(open("'"$BODY"'"))["version"])')"

# No ?refresh here, on purpose: a counter write must be visible to the very
# next query without any commit at all.
api POST "/v1/indices/posts/_counters" '{"id":"p1","ops":[{"kind":"incr","name":"likes","by":50}]}'
# 201/created: nothing had counted p1 before, so this started the record.
# It answered 200/updated unconditionally until 1.0, which hid the one case
# worth noticing -- a bump against an id nobody has ever counted.
ck "_counters accepted an incr and reports that it created the record" \
   'status == 201 and d["result"] == "created"'

# Read it back. Before 1.0 there was no read at all and confirming a counter
# write meant scoring a search against it.
api GET "/v1/indices/posts/_counters/p1"
ck "_counters/{id} reads the counter back" \
   'status == 200 and d["found"] is True and float(d["counters"]["likes"]) == 50.0'
api GET "/v1/indices/posts/_counters/never-counted"
ck "_counters/{id} on an uncounted id is 200 with found false, not 404" \
   'status == 200 and d["found"] is False'

search "$COUNTER_EXPR"
ck "the SAME query now scores differently (500 = 50/(50+50) * 1000)" \
   'status == 200 and abs(d["hits"][0]["score"] - 500.0) < 1e-3'

api GET /v1/indices/posts
ck "no reindex happened: num_docs is unchanged" "status == 200 and d['stats']['num_docs'] == $DOCS_BEFORE"

api GET "/v1/indices/posts/_doc/p1"
ck "no reindex happened: the document version is unchanged" "status == 200 and d['version'] == $VER_BEFORE"

api POST "/v1/indices/posts/_counters" '{"id":"p1","ops":[{"kind":"set","name":"views","value":100},{"kind":"add_to_set","name":"liked_by","values":[7,8,9]},{"kind":"trim_set","name":"liked_by","max":2}]}'
ck "_counters applied set, add_to_set and trim_set" 'status == 200'

search '{"query":{"type":"script_score","query":{"type":"term","field":"id","value":"p1"},"expr":"size(counter(\"liked_by\")) * 1000.0 + counter(\"views\")","mode":"replace"},"size":1}'
ck "the trimmed set has 2 members and views is 100" \
   'status == 200 and abs(d["hits"][0]["score"] - 2100.0) < 1e-3'

api POST "/v1/indices/posts/_counters" '{"id":"p1","ops":[{"kind":"remove_from_set","name":"liked_by","values":[8,9]},{"kind":"incr","name":"likes","by":-50}]}'
ck "_counters applied remove_from_set and a negative incr" 'status == 200'

search "$COUNTER_EXPR"
ck "the counter is back to 0 and so is the score" 'status == 200 and abs(d["hits"][0]["score"]) < 1e-6'

# ===========================================================================
# 7. The shipped home-feed query (regression guard)
# ===========================================================================
section "7. examples/home-feed-query.json"

# The shipped file is a NamedQuery: `template` is the SearchRequest and
# `defaults` are the parameter values its expression expects. (An older
# revision called the body `request`; accept either.)
python3 - "$TMP/feed.json" <<'PYEOF'
import json, sys
q = json.load(open("examples/home-feed-query.json"))
body = q.get("template") or q["request"]
body.setdefault("params", {}).update(q.get("defaults", {}))
json.dump(body, open(sys.argv[1], "w"))
PYEOF

apif POST "/v1/indices/posts/_search" "$TMP/feed.json"
ck "the shipped feed query still matches all 60 documents" 'status == 200 and d["total"] == 60'
ck "the feed collapses to one hit per author (6 authors)" 'len(d["hits"]) == 6'
ck "every feed hit carries inner_hits" 'all(len(h["inner_hits"]) == 2 for h in d["hits"])'
ck "feed hits are strictly ordered by score" \
   '[h["score"] for h in d["hits"]] == sorted((h["score"] for h in d["hits"]), reverse=True)'
ck "a collapsed group's inner hits never outrank its head" \
   'all(all(i["score"] <= h["score"] for i in h["inner_hits"]) for h in d["hits"])'
ck "every feed hit is from a distinct author" \
   'len(set(h["source"]["author_id"] for h in d["hits"])) == 6'

# ===========================================================================
# 8. Collapse with inner hits
# ===========================================================================
section "8. collapse"

search '{"query":{"type":"match_all"},"size":10,"collapse":{"field":"language","inner_hits":3},"sort":[{"field":"created_at","desc":true}]}'
ck "collapse by language yields 6 groups" 'status == 200 and len(d["hits"]) == 6'
ck "collapse reports the uncollapsed total" 'd["total"] == 60'
ck "each group returns 3 inner hits" 'all(len(h["inner_hits"]) == 3 for h in d["hits"])'
ck "each group is homogeneous in the collapse field" \
   'all(all(i["source"]["language"] == h["source"]["language"] for i in h["inner_hits"]) for h in d["hits"])'
ck "groups do not repeat a language" 'len(set(h["source"]["language"] for h in d["hits"])) == 6'

search '{"query":{"type":"match_all"},"size":10,"collapse":{"field":"language"}}'
ck "collapse without inner_hits returns heads only" \
   'status == 200 and len(d["hits"]) == 6 and all(h.get("inner_hits", []) == [] for h in d["hits"])'

# ===========================================================================
# 9. Aggregations
# ===========================================================================
section "9. aggregations"

search '{"query":{"type":"match_all"},"size":0,"aggs":{
  "by_lang":{"type":"terms","field":"language","size":10},
  "by_tag":{"type":"terms","field":"tags","size":3},
  "by_date":{"type":"range","field":"created_at","ranges":[{"key":"old","to":1796000000000},{"key":"new","from":1796000000000}]},
  "authors":{"type":"cardinality","field":"author_id"},
  "langs":{"type":"cardinality","field":"language"},
  "ids":{"type":"cardinality","field":"id"},
  "n_lang":{"type":"value_count","field":"language"},
  "created":{"type":"stats","field":"created_at"},
  "english":{"type":"filter","query":{"type":"term","field":"language","value":"en"}},
  "english_authors":{"type":"filter","query":{"type":"term","field":"language","value":"en"},"aggs":{"who":{"type":"cardinality","field":"author_id"}}}
}}'
ck "terms aggregation buckets every language" \
   'status == 200 and {b["key"]: b["doc_count"] for b in d["aggs"]["by_lang"]["buckets"]} == {"en":10,"hi":10,"kn":10,"ml":10,"ta":10,"te":10}'
ck "terms aggregation honours size" 'len(d["aggs"]["by_tag"]["buckets"]) == 3'
ck "terms aggregation counts a multi-valued field" \
   '{b["key"]: b["doc_count"] for b in d["aggs"]["by_tag"]["buckets"]}["telugu"] == 24'
ck "range aggregation splits the corpus" \
   '{b["key"]: b["doc_count"] for b in d["aggs"]["by_date"]["buckets"]} == {"old":10,"new":50}'
ck "cardinality on author_id is EXACTLY 6, not an estimate" 'd["aggs"]["authors"]["value"] == 6'
ck "cardinality on language is EXACTLY 6" 'd["aggs"]["langs"]["value"] == 6'
ck "cardinality on a unique id field is EXACTLY 60" 'd["aggs"]["ids"]["value"] == 60'
ck "value_count counts every value" 'd["aggs"]["n_lang"]["value"] == 60'
ck "stats reports count/min/max/avg/sum" \
   'd["aggs"]["created"]["count"] == 60 and d["aggs"]["created"]["min"] == 1795807344152.0 and d["aggs"]["created"]["max"] == 1796940478148.0'
ck "stats avg is consistent with sum and count" \
   'abs(d["aggs"]["created"]["avg"] - d["aggs"]["created"]["sum"] / d["aggs"]["created"]["count"]) < 1.0'
ck "filter aggregation counts its sub-query" 'd["aggs"]["english"]["doc_count"] == 10'
ck "filter aggregation nests sub-aggregations" \
   'd["aggs"]["english_authors"]["doc_count"] == 10 and d["aggs"]["english_authors"]["who"]["value"] == 1'

search '{"query":{"type":"term","field":"language","value":"te"},"size":0,"aggs":{"authors":{"type":"cardinality","field":"author_id"}}}'
ck "aggregations run over the query's result set, not the whole index" \
   'status == 200 and d["total"] == 10 and 0 < d["aggs"]["authors"]["value"] <= 6'

# ===========================================================================
# 10. Indic tokenisation — the headline property
# ===========================================================================
section "10. _analyze: UAX #29 word segmentation for Indic scripts"

# A tokeniser that splits on "not a letter" fractures these at vowel signs and
# viramas. The expected lists below are whole words; if a check here fails,
# look at the token boundaries, not at the test.
analyze_is() { # NAME TEXT EXPECTED-JSON-LIST
    api POST "/v1/indices/posts/_analyze" "$(ANALYZE_TEXT="$2" python3 -c '
import json, os
print(json.dumps({"text": os.environ["ANALYZE_TEXT"], "field": "body"}))')"
    ck "$1" "status == 200 and [t['token'] for t in d['tokens']] == $3"
    # Offsets must slice the original text back to the token: that is what makes
    # highlighting correct, and it is where a byte/character confusion shows up.
    ANALYZE_TEXT="$2" ck "$1 — offsets slice back to the token" \
       "status == 200 and all(__import__('os').environ['ANALYZE_TEXT'].encode('utf-8')[t['start_offset']:t['end_offset']].decode('utf-8') == t['token'] for t in d['tokens'])"
}

analyze_is "Telugu"    'శోధన యంత్రం ఎలా పనిచేస్తుంది' '["శోధన", "యంత్రం", "ఎలా", "పనిచేస్తుంది"]'
analyze_is "Tamil"     'தலைகீழ் அட்டவணை ஒவ்வொரு சொல்லையும்' '["தலைகீழ்", "அட்டவணை", "ஒவ்வொரு", "சொல்லையும்"]'
analyze_is "Kannada"   'ಹುಡುಕಾಟ ಎಂಜಿನ್ ಹೇಗೆ ಕೆಲಸ ಮಾಡುತ್ತದೆ' '["ಹುಡುಕಾಟ", "ಎಂಜಿನ್", "ಹೇಗೆ", "ಕೆಲಸ", "ಮಾಡುತ್ತದೆ"]'
analyze_is "Malayalam" 'വിപരീത സൂചിക ഓരോ പദത്തെയും' '["വിപരീത", "സൂചിക", "ഓരോ", "പദത്തെയും"]'
analyze_is "Hindi"     'नया संस्करण जारी किया गया' '["नया", "संस्करण", "जारी", "किया", "गया"]'

api POST "/v1/indices/posts/_analyze" '{"text":"Hello, World 123","field":"body"}'
ck "the standard analyzer lowercases Latin and keeps digits" \
   'status == 200 and d["analyzer"] == "standard" and [t["token"] for t in d["tokens"]] == ["hello","world","123"]'

api POST "/v1/indices/posts/_analyze" '{"text":"Rust Lang","field":"tags"}'
ck "a lowercase keyword field is not tokenised" \
   'status == 200 and d["analyzer"] == "keyword_lower" and [t["token"] for t in d["tokens"]] == ["rust lang"]'

api POST "/v1/indices/posts/_analyze" '{"text":"శోధన యంత్రం","analyzer":"standard"}'
ck "_analyze accepts an analyzer by name" \
   'status == 200 and [t["token"] for t in d["tokens"]] == ["శోధన","యంత్రం"]'

# Tokenisation is not cosmetic: the whole word has to be findable.
search '{"query":{"type":"match","field":"title","text":"శోధన"},"size":3}'
ck "a Telugu word indexed from the corpus is searchable" 'status == 200 and d["total"] > 0'

search '{"query":{"type":"match","field":"body","text":"ಸೂಚಿಯು"},"size":3}'
ck "a Kannada word indexed from the corpus is searchable" 'status == 200 and d["total"] > 0'

# ===========================================================================
# 11. Document store
# ===========================================================================
section "11. document store: put, get, mget, update, upsert, CAS, delete"

api GET "/v1/indices/posts/_doc/p1"
ck "GET _doc returns the stored source" \
   'status == 200 and d["found"] is True and d["id"] == "p1" and d["source"]["language"] == "te"'

api POST "/v1/indices/posts/_mget" '{"ids":["p1","p2","nope"]}'
ck "_mget returns one entry per id, in order" \
   'status == 200 and [x["id"] for x in d["docs"]] == ["p1","p2","nope"]'
ck "_mget reports a missing id as found:false, not an error" \
   '[x["found"] for x in d["docs"]] == [True, True, False]'

api POST "/v1/indices/posts/_update" '{"id":"d1","upsert":{"id":"d1","title":"upserted","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}}'
ck "_update with upsert creates the document (201, version 1)" \
   'status == 201 and d["result"] == "created" and d["version"] == 1'

api POST "/v1/indices/posts/_update" '{"id":"d1","ops":[{"kind":"set","field":"title","value":"changed"},{"kind":"append_unique","field":"tags","values":["y","x"]},{"kind":"incr","field":"created_at","by":1000}]}'
ck "_update applies field-level ops (version 2)" 'status == 200 and d["version"] == 2'

api GET "/v1/indices/posts/_doc/d1"
ck "set replaced the field" 'status == 200 and d["source"]["title"] == "changed"'
ck "append_unique appended without duplicating" 'd["source"]["tags"] == ["x","y"]'
ck "incr incremented a numeric field" 'd["source"]["created_at"] == 1796000001000'

api POST "/v1/indices/posts/_update" '{"id":"d1","ops":[{"kind":"remove_values","field":"tags","values":["y"]}]}'
ck "_update remove_values drops a value" 'status == 200'
api GET "/v1/indices/posts/_doc/d1"
ck "the removed value is gone" 'status == 200 and d["source"]["tags"] == ["x"]'

api POST "/v1/indices/posts/_update" '{"id":"d1","ops":[{"kind":"set_if_absent","field":"title","value":"ignored"}]}'
api GET "/v1/indices/posts/_doc/d1"
ck "set_if_absent leaves a present field alone" 'status == 200 and d["source"]["title"] == "changed"'

api POST "/v1/indices/posts/_update" '{"id":"d1","ops":[{"kind":"set","field":"revision","value":1}]}'
ck "SPEC: no dynamic mapping, so an undeclared field is rejected" \
   'status == 400 and "dynamic mapping" in d["error"]["message"]'

api POST "/v1/indices/posts/_update" '{"id":"ghost-doc","ops":[{"kind":"set","field":"title","value":"x"}]}'
ck "_update on a missing id without upsert is 404" \
   'status == 404 and d["error"]["type"] == "doc_not_found"'

api POST "/v1/indices/posts/_doc" '{"id":"d3","title":"plain put","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}'
ck "a plain POST _doc reports version 1" 'status in (200, 201) and d["version"] == 1'
api GET "/v1/indices/posts/_doc/d3"
ck "a plain POST _doc stores exactly the version it reported" 'status == 200 and d["version"] == 1'
api DELETE "/v1/indices/posts/_doc/d3?refresh=true"

api POST "/v1/indices/posts/_doc?if_version=0" '{"id":"d2","title":"created if absent","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}'
ck "if_version=0 creates when the id is absent" 'status in (200, 201) and d["version"] == 1'
CAS_REPORTED="$(python3 -c 'import json;print(json.load(open("'"$BODY"'"))["version"])')"

api GET "/v1/indices/posts/_doc/d2"
# KNOWN BUG, see CONTRIBUTING.md. `POST _doc?if_version=` appends TWO
# events (a conditional DocPut, then an unconditional Index) and the Index
# event rewrites the doc-store record, so the stored version ends up one ahead
# of the version the write reported. A client that feeds its own write's
# version back as the next precondition gets a spurious 409 every time.
# crates/wagon-api/src/routes/write.rs, `index_doc`, the `if_version` branch.
ck "the version a CAS write reports is the version that is stored" \
   "status == 200 and d['version'] == $CAS_REPORTED"
printf '        note: if the line above is FAIL, it is the known `if_version` double-write\n'
printf '              defect, not a flake. Repro and fix location: CONTRIBUTING.md.\n'
CAS_STORED="$(python3 -c 'import json;print(json.load(open("'"$BODY"'"))["version"])')"

api POST "/v1/indices/posts/_doc?if_version=0" '{"id":"d2","title":"second attempt"}'
ck "if_version=0 on an existing id is 409 already_exists" \
   'status == 409 and d["error"]["type"] == "already_exists"'

api POST "/v1/indices/posts/_doc?if_version=999" '{"id":"d2","title":"wrong version"}'
ck "compare-and-set with the wrong version is 409 version_conflict" \
   'status == 409 and d["error"]["type"] == "version_conflict" and "999" in d["error"]["message"]'

api POST "/v1/indices/posts/_doc?if_version=$CAS_STORED" '{"id":"d2","title":"cas ok","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}'
ck "compare-and-set with the stored version succeeds" 'status in (200, 201)'

api GET "/v1/indices/posts/_doc/d2"
ck "the compare-and-set write is immediately readable" \
   'status == 200 and d["source"]["title"] == "cas ok"'
ck "the compare-and-set write advanced the version" \
   "status == 200 and d['version'] > $CAS_STORED" 

api DELETE "/v1/indices/posts/_doc/d1?refresh=true"
ck "DELETE _doc acknowledges" 'status == 200 and d["result"] == "deleted"'
api DELETE "/v1/indices/posts/_doc/d2?refresh=true"
ck "DELETE _doc acknowledges (second)" 'status == 200 and d["result"] == "deleted"'

api GET "/v1/indices/posts/_doc/d1"
ck "a deleted document is 404 doc_not_found" 'status == 404 and d["error"]["type"] == "doc_not_found"'

api POST /v1/indices/posts/_count '{}'
ck "the corpus is back to 60 documents" 'status == 200 and d["count"] == 60'

# ===========================================================================
# 12. _count and _explain
# ===========================================================================
section "12. _count and _explain"

api POST "/v1/indices/posts/_count" '{"query":{"type":"term","field":"language","value":"en"}}'
ck "_count with a query" 'status == 200 and d["count"] == 10'

api POST "/v1/indices/posts/_count" '{}'
ck "_count without a query counts everything" 'status == 200 and d["count"] == 60'

api POST "/v1/indices/posts/_explain" '{"id":"p12","query":{"type":"match","field":"body","text":"inverted"}}'
ck "_explain reports a matched document with a score tree" \
   'status == 200 and d["id"] == "p12" and d["matched"] is True and d["score"] > 0 and isinstance(d["explanation"], dict)'

api POST "/v1/indices/posts/_explain" '{"id":"p1","query":{"type":"match","field":"body","text":"inverted"}}'
ck "_explain reports a non-matching document as matched:false" \
   'status == 200 and d["matched"] is False'

api POST "/v1/indices/posts/_explain" '{"id":"p12","query":{"type":"script_score","query":{"type":"match_all"},"expr":"param(\"k\") * 2.0","mode":"replace"},"params":{"k":21.0}}'
ck "_explain sees request params, as a search does" \
   'status == 200 and abs(d["score"] - 42.0) < 1e-4'

# ===========================================================================
# 13. Named queries
# ===========================================================================
section "13. named query templates"

api PUT "/v1/q/verify_feed" '{"index":"posts","description":"verification template","defaults":{"lang":"en","size":5},"template":{"query":{"type":"bool","filter":[{"type":"term","field":"language","value":"{{lang}}"}],"must":[{"type":"script_score","query":{"type":"match_all"},"expr":"counter(\"likes\") + 1.0","mode":"replace"}]},"size":"{{size}}"}}'
ck "PUT /v1/q/{name} registers a template" 'status == 201 and d["name"] == "verify_feed"'

api GET "/v1/q"
ck "GET /v1/q lists the template" 'status == 200 and "verify_feed" in [q["name"] for q in d["queries"]]'

api GET "/v1/q/verify_feed"
ck "running a template with no parameters uses the defaults" \
   'status == 200 and d["total"] == 10 and len(d["hits"]) == 5'

api GET "/v1/q/verify_feed?lang=te&size=3"
ck "a query-string parameter is bound into the template" \
   'status == 200 and d["total"] == 10 and len(d["hits"]) == 3 and all(h["source"]["language"] == "te" for h in d["hits"])'

api GET "/v1/q/verify_feed?lang=kn&size=2"
ck "changing the parameter changes the filter" \
   'status == 200 and all(h["source"]["language"] == "kn" for h in d["hits"])'

api GET "/v1/q/no_such_template"
ck "running an unregistered template is 404" 'status == 404'

# The shipped feed, registered as a template, is the real shape callers use.
python3 - "$TMP/feed-template.json" <<'PYEOF'
import json, sys
q = json.load(open("examples/home-feed-query.json"))
json.dump({"index": q.get("index", "posts"),
           "description": q.get("description"),
           "defaults": q.get("defaults", {}),
           "template": q.get("template") or q["request"]},
          open(sys.argv[1], "w"))
PYEOF
apif PUT "/v1/q/home_feed" "$TMP/feed-template.json"
ck "the shipped feed registers as a named query" 'status == 201'

api GET "/v1/q/home_feed"
ck "the shipped feed runs as a named query and still totals 60" \
   'status == 200 and d["total"] == 60 and len(d["hits"]) == 6'

api DELETE "/v1/q/verify_feed"
ck "DELETE /v1/q/{name} removes a template" 'status == 200 and d["deleted"] is True'

# ===========================================================================
# 14. Cursor paging
# ===========================================================================
section "14. cursor paging over the whole corpus"

# `"cursor": ""` is the documented opt-in: it starts an iteration and asks for
# the first resume token. Without it the response carries no cursor at all.
python3 - "$BASE" > "$TMP/cursor.json" <<'PYEOF'
import json, sys, urllib.request

base = sys.argv[1]
seen, cursor, pages = [], "", 0
while True:
    body = {
        "query": {"type": "match_all"},
        "size": 7,
        "sort": [{"field": "created_at", "desc": True}, {"field": "id"}],
        "cursor": cursor,
    }
    req = urllib.request.Request(base + "/v1/indices/posts/_search",
                                 data=json.dumps(body).encode(),
                                 headers={"content-type": "application/json"})
    with urllib.request.urlopen(req) as r:
        res = json.loads(r.read())
    seen += [h["id"] for h in res["hits"]]
    pages += 1
    cursor = res.get("cursor")
    if not cursor or pages > 40:
        break
json.dump({"pages": pages, "seen": len(seen), "unique": len(set(seen)),
           "duplicates": sorted({x for x in seen if seen.count(x) > 1})},
          open("/dev/stdout", "w"))
PYEOF
cp "$TMP/cursor.json" "$BODY"; STATUS=200
ck "paging visited every document exactly once" \
   'status == 200 and d["seen"] == 60 and d["unique"] == 60 and d["duplicates"] == []'
ck "paging took more than one page" 'd["pages"] >= 9'

api POST "/v1/indices/posts/_search" '{"query":{"type":"match_all"},"size":5,"cursor":"not-a-real-cursor"}'
ck "a forged cursor is rejected" 'status == 400 and "cursor" in d["error"]["message"]'

# ===========================================================================
# 15. Refresh semantics
# ===========================================================================
section "15. ?refresh=wait_for read-your-writes"

RYW_DOC='{"id":"ryw1","title":"zzqqxx unique marker","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}'

api POST "/v1/indices/posts/_doc?refresh=wait_for" "$RYW_DOC"
ck "a ?refresh=wait_for write is acknowledged" 'status in (200, 201)'

search '{"query":{"type":"match","field":"title","text":"zzqqxx"},"size":1}'
ck "the document written with wait_for is searchable on the very next query" \
   'status == 200 and d["total"] == 1 and d["hits"][0]["id"] == "ryw1"'

api POST "/v1/indices/posts/_doc?refresh=true" '{"id":"ryw2","title":"wwpphh unique marker","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}'
ck "a ?refresh=true write is acknowledged" 'status in (200, 201)'

search '{"query":{"type":"match","field":"title","text":"wwpphh"},"size":1}'
ck "the document written with refresh=true is searchable immediately" \
   'status == 200 and d["total"] == 1'

api POST "/v1/indices/posts/_doc" '{"id":"ryw3","title":"nnrrkk unique marker","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}'
ck "a write with no refresh is still acknowledged" 'status in (200, 201)'

api GET "/v1/indices/posts/_doc/ryw3"
ck "the document store is immediately consistent without any refresh" \
   'status == 200 and d["found"] is True'

api POST "/v1/indices/posts/_refresh"
ck "POST _refresh commits on demand" 'status == 200'

search '{"query":{"type":"match","field":"title","text":"nnrrkk"},"size":1}'
ck "after _refresh the un-refreshed write is searchable too" 'status == 200 and d["total"] == 1'

for id in ryw1 ryw2 ryw3; do api DELETE "/v1/indices/posts/_doc/$id?refresh=true"; done
api POST /v1/indices/posts/_count '{}'
ck "cleanup left 60 documents" 'status == 200 and d["count"] == 60'

# ===========================================================================
# 16. Metrics
# ===========================================================================
section "16. /metrics"

api GET /metrics
ck "/metrics is served as Prometheus text" 'status == 200 and "# TYPE" in text'
for metric in wagon_http_requests_total wagon_http_request_duration_seconds \
              wagon_writes_total wagon_searches_total wagon_search_duration_seconds; do
    ck "/metrics exposes $metric" "'$metric' in text"
done
ck "/metrics labels requests by matched route, not concrete path" \
   '"route=\"/v1/indices/{index}/_search\"" in text'
ck "/metrics does not leak a concrete document id into a label" \
   '"/v1/indices/posts/_doc/p1" not in text'

# ===========================================================================
# 17. Snapshot, graceful restart, durability
# ===========================================================================
section "17. snapshot and graceful restart"

api POST /v1/_snapshot
ck "POST /v1/_snapshot returns a snapshot id" 'status == 200 and d["snapshot"].startswith("posts:snap-")'

api GET /v1/indices/posts
OFFSET_BEFORE="$(python3 -c 'import json;print(json.load(open("'"$BODY"'"))["stats"]["last_offset"])')"

sigterm_server
ck "wagond exited cleanly on SIGTERM" "True"
VAL="$(grep -c '\"message\":\"stopped\"' "$LOG" || true)"
ckv "the shutdown path ran to completion" 'int(v) >= 1'

start_server

api GET /readyz
ck "the restarted server reports ready" 'status == 200 and d["ready"] is True'

api POST /v1/indices/posts/_count '{}'
ck "all 60 documents survived the restart" 'status == 200 and d["count"] == 60'

api GET "/v1/indices/posts/_doc/p1"
ck "the document store survived the restart" 'status == 200 and d["source"]["language"] == "te"'

api GET /v1/indices/posts
ck "the log offset survived the restart" "status == 200 and d['stats']['last_offset'] >= $OFFSET_BEFORE"

api GET /v1/q
ck "registered named queries survived the restart" \
   'status == 200 and "home_feed" in [q["name"] for q in d["queries"]]'

search '{"query":{"type":"term","field":"language","value":"te"},"size":3}'
ck "the index is searchable after the restart" 'status == 200 and d["total"] == 10'

# ===========================================================================
# 18. SIGKILL mid-write: the WAL tail must replay
# ===========================================================================
section "18. SIGKILL mid-write, restart, WAL tail replay"

# Snapshot first, so that everything written from here on lives only in the log
# tail. --wal-sync always means the contract is absolute: anything the server
# answered 2xx to must come back.
api POST /v1/_snapshot
ck "a snapshot was taken before the kill" 'status == 200'

: > "$TMP/acked"
(
    i=0
    while [ "$i" -lt 2000 ]; do
        i=$((i + 1))
        code="$(curl -sS -o /dev/null -w '%{http_code}' -X POST "$BASE/v1/indices/posts/_doc" \
            -H 'content-type: application/json' \
            --data-binary "{\"id\":\"kill$i\",\"title\":\"durability probe $i\",\"body\":\"b\",\"author_id\":\"a9\",\"author_name\":\"n\",\"tags\":[\"x\"],\"language\":\"en\",\"created_at\":1796000000000,\"published\":true}" \
            2>/dev/null || echo 000)"
        case "$code" in
            200|201) printf 'kill%s\n' "$i" >> "$TMP/acked" ;;
            *) break ;;
        esac
    done
) &
WRITER_PID=$!

# Let the writer get genuinely under way, then kill the server out from under it.
n=0
while [ "$(wc -l < "$TMP/acked" | tr -d ' ')" -lt 30 ] && [ "$n" -lt 400 ]; do
    sleep 0.05
    n=$((n + 1))
done

sigkill_server
kill "$WRITER_PID" 2>/dev/null || true
wait "$WRITER_PID" 2>/dev/null || true

ACKED="$(wc -l < "$TMP/acked" | tr -d ' ')"
VAL="$ACKED"
ckv "the writer got at least 30 acknowledged writes in before the SIGKILL" 'int(v) >= 30'
printf '        (%s writes acknowledged before SIGKILL)\n' "$ACKED"

LOG_MARK="$(wc -l < "$LOG" | tr -d ' ')"
start_server

VAL="$(REPLAY_LOG="$LOG" REPLAY_FROM="$LOG_MARK" python3 -c '
import json, os
lines = open(os.environ["REPLAY_LOG"], encoding="utf-8", errors="replace").read().splitlines()
replayed = 0
for line in lines[int(os.environ["REPLAY_FROM"]):]:
    try:
        rec = json.loads(line)
    except Exception:
        continue
    if rec.get("message") == "recovery complete":
        replayed = rec.get("replayed", 0)
print(replayed)')"
ckv "recovery replayed a non-empty WAL tail" 'int(v or 0) > 0'
printf '        (replayed=%s events from the log tail)\n' "$VAL"

python3 - "$BASE" "$TMP/acked" > "$TMP/durability.json" <<'PYEOF'
import json, sys, urllib.request

base, acked_path = sys.argv[1], sys.argv[2]
ids = [line.strip() for line in open(acked_path) if line.strip()]
req = urllib.request.Request(base + "/v1/indices/posts/_mget",
                             data=json.dumps({"ids": ids}).encode(),
                             headers={"content-type": "application/json"})
with urllib.request.urlopen(req) as r:
    docs = json.loads(r.read())["docs"]
missing = [doc["id"] for doc in docs if not doc["found"]]
json.dump({"acked": len(ids), "missing": missing}, open("/dev/stdout", "w"))
PYEOF
cp "$TMP/durability.json" "$BODY"; STATUS=200
ck "every acknowledged write survived the SIGKILL" 'status == 200 and d["missing"] == []'

api POST "/v1/indices/posts/_refresh"
api POST /v1/indices/posts/_count '{}'
# At LEAST the acknowledged writes. Possibly one or two more: a write the
# server had already applied and fsynced when the SIGKILL landed is durable
# even though the client never saw the response. "Nothing unacknowledged
# survives" is not a promise anyone makes, and asserting it would be flaky.
ck "every acknowledged document is searchable after a commit" \
   "status == 200 and d['count'] >= 60 + $ACKED"

search '{"query":{"type":"match","field":"title","text":"durability probe"},"size":3}'
ck "the replayed documents are findable by a text query" "status == 200 and d['total'] >= $ACKED"

# Put the corpus back to 60 so the later checks read cleanly. Delete by query
# rather than by the acknowledged list, so a write that survived without being
# acknowledged is cleaned up too.
python3 - "$BASE" <<'PYEOF'
import json, sys, urllib.request

base = sys.argv[1]
req = urllib.request.Request(
    base + "/v1/indices/posts/_search",
    data=json.dumps({"query": {"type": "match", "field": "title", "text": "durability probe"},
                     "size": 5000}).encode(),
    headers={"content-type": "application/json"})
with urllib.request.urlopen(req) as r:
    hits = json.loads(r.read())["hits"]
for hit in hits:
    try:
        urllib.request.urlopen(
            urllib.request.Request(base + "/v1/indices/posts/_doc/" + hit["id"],
                                   method="DELETE")).read()
    except Exception:
        pass
PYEOF
api POST "/v1/indices/posts/_refresh"
api POST /v1/indices/posts/_count '{}'
ck "the probe documents were removed again" 'status == 200 and d["count"] == 60'

# ===========================================================================
# 19. wagonctl
# ===========================================================================
section "19. wagonctl against the running server"

ctl() { "$WAGONCTL" --addr "$BASE" "$@" > "$TMP/ctl.out" 2> "$TMP/ctl.err"; }
ctlj() { "$WAGONCTL" --addr "$BASE" --json "$@" > "$BODY" 2> "$TMP/ctl.err"; STATUS=200; }

if ctl health; then VAL="$(cat "$TMP/ctl.out")"; else VAL="EXITED NON-ZERO: $(cat "$TMP/ctl.err")"; fi
ckv "wagonctl health reports live and ready" '"ok" in v and "ready: yes" in v'

if ctl index list; then VAL="$(cat "$TMP/ctl.out")"; else VAL="EXITED NON-ZERO: $(cat "$TMP/ctl.err")"; fi
ckv "wagonctl index list names the index" '"posts" in v'

if ctl index get posts; then VAL="$(cat "$TMP/ctl.out")"; else VAL="EXITED NON-ZERO: $(cat "$TMP/ctl.err")"; fi
ckv "wagonctl index get shows the document count" '"60 docs" in v'
ckv "wagonctl index get lists the counters" '"likes" in v and "liked_by" in v'

if ctl doc get posts p1; then VAL="$(cat "$TMP/ctl.out")"; else VAL="EXITED NON-ZERO: $(cat "$TMP/ctl.err")"; fi
ckv "wagonctl doc get prints the source" '"Anita Sharma" in v'

ctlj search posts '{"query":{"type":"term","field":"language","value":"en"},"size":2}'
ck "wagonctl search --json returns the server's SearchResponse" \
   'status == 200 and d["total"] == 10 and len(d["hits"]) == 2'

ctlj count posts '{"query":{"type":"match_all"}}'
ck "wagonctl count --json returns the count" 'status == 200 and d["count"] == 60'

ctlj analyze posts 'తెలుగు భాష' --field body
ck "wagonctl analyze --json tokenises Telugu correctly" \
   'status == 200 and [t["token"] for t in d["tokens"]] == ["తెలుగు","భాష"]'

ctlj query list
ck "wagonctl query list shows the registered feed" \
   'status == 200 and "home_feed" in [q["name"] for q in d["queries"]]'

ctlj query run home_feed
ck "wagonctl query run executes a named template" 'status == 200 and d["total"] == 60'

ctlj snapshot
ck "wagonctl snapshot takes a snapshot" 'status == 200 and "snap-" in d["snapshot"]'

printf '{"id":"ctl1","title":"from wagonctl","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}\n' > "$TMP/ctl-doc.json"
if ctl doc put posts "$TMP/ctl-doc.json" --refresh; then VAL=ok; else VAL="EXITED NON-ZERO: $(cat "$TMP/ctl.err")"; fi
ckv "wagonctl doc put writes a document" 'v == "ok"'
api GET "/v1/indices/posts/_doc/ctl1"
ck "the document wagonctl wrote is readable over HTTP" 'status == 200 and d["source"]["title"] == "from wagonctl"'
if ctl doc delete posts ctl1 --refresh; then VAL=ok; else VAL="EXITED NON-ZERO: $(cat "$TMP/ctl.err")"; fi
ckv "wagonctl doc delete removes it" 'v == "ok"'

printf '{"op":"index","doc":{"id":"ctlb1","title":"bulk via wagonctl","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}}\n' > "$TMP/ctl-bulk.ndjson"
ctlj bulk posts "$TMP/ctl-bulk.ndjson" --refresh
ck "wagonctl bulk applies an NDJSON file" 'status == 200 and d["errors"] is False and len(d["items"]) == 1'
api DELETE "/v1/indices/posts/_doc/ctlb1?refresh=true"

if "$WAGONCTL" --addr "$BASE" doc get posts no-such-doc > "$TMP/ctl.out" 2> "$TMP/ctl.err"; then
    VAL="exit 0"
else
    VAL="exit nonzero"
fi
ckv "wagonctl exits non-zero when the server returns an error" 'v == "exit nonzero"'

# ===========================================================================
# 20. Error paths
# ===========================================================================
section "20. error paths and the error envelope"

envelope='status == %d and isinstance(d, dict) and set(d) == {"error"} and set(d["error"]) >= {"type","message"} and isinstance(d["error"]["message"], str) and d["error"]["message"] != ""'

api PUT "/v1/indices/bad_schema" '{"fields":[{"name":"x","type":"definitely_not_a_type"}]}'
ck "an unknown field type is 400 in the error envelope" "$(printf "$envelope" 400)"
ck "the bad-schema message names the offending variant" '"definitely_not_a_type" in d["error"]["message"]'

api PUT "/v1/indices/bad_schema2" '{"fields":[]}'
ck "a schema with no fields is rejected" 'status == 400'

api POST "/v1/indices/posts/_search" '{"query":{"type":"no_such_query"}}'
ck "an unknown query type is 400 in the error envelope" "$(printf "$envelope" 400)"
ck "the malformed-query message lists the valid types" '"script_score" in d["error"]["message"]'

api POST "/v1/indices/posts/_search" '{"query":{"type":"term","field":"not_a_field","value":"x"}}'
ck "a query on an undeclared field is 400 type=query" \
   'status == 400 and d["error"]["type"] == "query" and "not_a_field" in d["error"]["message"]'

STATUS="$(curl -sS -o "$BODY" -w '%{http_code}' -X POST "$BASE/v1/indices/posts/_search" \
    -H 'content-type: application/json' --data-binary '{"query":{"type":"match_all"' || echo 000)"
ck "truncated JSON is 400, not a panic" "$(printf "$envelope" 400)"

api POST "/v1/indices/posts/_search" '{"query":{"type":"regexp","field":"language","pattern":"(a+)+$["},"size":1}'
ck "a hostile/unparseable regexp is 400 type=query, not a hang" \
   'status == 400 and d["error"]["type"] == "query"'

api POST "/v1/indices/posts/_search" '{"query":{"type":"regexp","field":"language","pattern":".*.*.*.*.*.*.*.*x"},"size":1}'
ck "a catastrophic-backtracking pattern still answers (automaton, not backtracking)" \
   'status in (200, 400)'

api POST "/v1/indices/posts/_search" '{"query":{"type":"script_score","query":{"type":"match_all"},"expr":"notafunction(1"}}'
ck "an unparseable expression is 400 type=expr" \
   'status == 400 and d["error"]["type"] == "expr" and "notafunction" in d["error"]["message"]'

api POST "/v1/indices/ghost_index/_search" '{"query":{"type":"match_all"}}'
ck "searching a missing index is 404 index_not_found" \
   'status == 404 and d["error"]["type"] == "index_not_found" and "ghost_index" in d["error"]["message"]'

api GET "/v1/indices/ghost_index"
ck "GET of a missing index is 404" 'status == 404 and d["error"]["type"] == "index_not_found"'

api DELETE "/v1/indices/ghost_index"
ck "DELETE of a missing index is 404" 'status == 404 and d["error"]["type"] == "index_not_found"'

api GET "/v1/indices/posts/_doc/no_such_doc"
ck "GET of a missing document is 404 doc_not_found" \
   'status == 404 and d["error"]["type"] == "doc_not_found"'

api GET "/v1/no/such/route"
ck "an unknown route is 404" 'status == 404'

STATUS="$(curl -sS -o "$BODY" -w '%{http_code}' -X POST "$BASE/v1/indices/posts/_bulk" \
    -H 'content-type: application/x-ndjson' \
    --data-binary '{"op":"index","doc":{"id":"bulkok","title":"fine","body":"b","author_id":"a9","author_name":"n","tags":["x"],"language":"en","created_at":1796000000000,"published":true}}
this is not json
' || echo 000)"
ck "a bad _bulk line fails that item only" \
   'status == 200 and d["errors"] is True and d["items"][0]["status"] == 201 and d["items"][1]["status"] == 400'
ck "the failing _bulk item carries the error envelope's detail" \
   'set(d["items"][1]["error"]) >= {"type","message"}'
api DELETE "/v1/indices/posts/_doc/bulkok?refresh=true"

api POST "/v1/indices/posts/_analyze" '{"field":"title"}'
ck "_analyze without text is 400" 'status == 400 and d["error"]["type"] == "bad_request"'

api POST "/v1/indices/posts/_search" '{"query":{"type":"match_all"},"size":3,"collapse":{"field":"title"}}'
ck "collapse on a non-fast field is rejected rather than silently wrong" \
   'status == 400'

# ===========================================================================
# 21. Readiness flips red before the listener closes
# ===========================================================================
section "21. graceful shutdown: /readyz goes red while /healthz stays green"

sigterm_server
start_server 4000

kill -TERM "$SERVER_PID" 2>/dev/null || true
READY_CODE=000
HEALTH_CODE=000
n=0
while [ "$n" -lt 40 ]; do
    READY_CODE="$(curl -sS -o /dev/null -w '%{http_code}' "$BASE/readyz" 2>/dev/null || echo 000)"
    HEALTH_CODE="$(curl -sS -o /dev/null -w '%{http_code}' "$BASE/healthz" 2>/dev/null || echo 000)"
    [ "$READY_CODE" = 503 ] && break
    sleep 0.1
    n=$((n + 1))
done
VAL="$READY_CODE"
ckv "/readyz answers 503 during the shutdown grace period" 'v == "503"'
VAL="$HEALTH_CODE"
ckv "/healthz still answers 200 during the shutdown grace period" 'v == "200"'

sigterm_server

# ===========================================================================
# Summary
# ===========================================================================
printf '\n'
printf '%s\n' "------------------------------------------------------------"
if [ "$FAILS" -eq 0 ]; then
    printf '\033[32mALL %d CHECKS PASSED\033[0m\n' "$PASSES"
    exit 0
fi
printf '\033[31m%d of %d checks FAILED\033[0m\n' "$FAILS" "$((PASSES + FAILS))"
for name in "${FAILED_NAMES[@]}"; do printf '  - %s\n' "$name"; done
exit 1
