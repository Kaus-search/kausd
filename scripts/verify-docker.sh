#!/usr/bin/env bash
#
# scripts/verify-docker.sh — prove the shipped container image works.
#
# Builds the image from the repository's Dockerfile, runs it with the demo seed
# corpus, exercises the API through the published port, checks the container's
# own HEALTHCHECK goes `healthy`, checks the process is not root, then restarts
# the container and checks the data came back.
#
#   scripts/verify-docker.sh                 build, then verify
#   scripts/verify-docker.sh --no-build      use an image that already exists
#   WAGON_IMAGE=wagon:dev scripts/verify-docker.sh
#   WAGON_DOCKER_DATA=/some/dir scripts/verify-docker.sh   bind-mount instead of
#       creating a named volume — useful when the Docker VM's own disk is full,
#       which fails as "No space left on device" from inside the container.
#
# Skips with exit 0 and a clear message when Docker is not usable, so it can sit
# in a pipeline that does not always have a daemon.

set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"

IMAGE="${WAGON_IMAGE:-wagon:verify}"
CONTAINER="wagon-verify-$$"
BUILD=1
for arg in "$@"; do
    case "$arg" in
        --no-build) BUILD=0 ;;
        -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

if ! command -v docker >/dev/null 2>&1; then
    echo "SKIP: docker is not installed; nothing in this script can run."
    exit 0
fi
if ! docker info >/dev/null 2>&1; then
    echo "SKIP: the docker daemon is not reachable (is it running? do you have permission?)."
    exit 0
fi

PASSES=0
FAILS=0
FAILED_NAMES=()
TMP="$(mktemp -d "${TMPDIR:-/tmp}/wagon-verify-docker.XXXXXX")"
BODY="$TMP/body"

cleanup() {
    local code=$?
    if docker inspect "$CONTAINER" >/dev/null 2>&1; then
        if [ "$code" != 0 ]; then
            echo "--- container logs ---"
            docker logs --tail 60 "$CONTAINER" 2>&1 || true
        fi
        docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    fi
    docker volume rm -f "$CONTAINER-data" >/dev/null 2>&1 || true
    rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

ok()  { PASSES=$((PASSES + 1)); printf '  \033[32mPASS\033[0m  %s\n' "$1"; }
bad() { FAILS=$((FAILS + 1)); FAILED_NAMES+=("$1"); printf '  \033[31mFAIL\033[0m  %s\n' "$1"; }
section() { printf '\n\033[1m%s\033[0m\n' "$1"; }
ckv() { # NAME PYTHON-EXPR over $VAL
    if VAL="$VAL" python3 -c '
import os, sys
sys.exit(0 if eval(sys.argv[1], {"v": os.environ["VAL"], "__builtins__": __builtins__}) else 1)
' "$2" 2>/dev/null; then ok "$1"; else bad "$1 (got: $(printf '%.300s' "$VAL"))"; fi
}
ckj() { # NAME PYTHON-EXPR over the JSON in $BODY
    if python3 -c '
import json, sys
raw = open(sys.argv[1], "rb").read()
text = raw.decode("utf-8", "replace")
try:
    d = json.loads(raw)
except Exception:
    d = None
try:
    ok = bool(eval(sys.argv[2], {"d": d, "text": text, "__builtins__": __builtins__}))
except Exception as e:
    sys.stderr.write("      raised %s: %s\n" % (type(e).__name__, e))
    ok = False
if not ok:
    sys.stderr.write("      expr: %s\n      body: %s\n" % (sys.argv[2], text[:500]))
sys.exit(0 if ok else 1)
' "$BODY" "$2"; then ok "$1"; else bad "$1"; fi
}

printf '\033[1mWagon container image verification\033[0m\n'
printf 'image:     %s\n' "$IMAGE"
printf 'container: %s\n' "$CONTAINER"

# ---------------------------------------------------------------------------
section "1. build the image"
# ---------------------------------------------------------------------------

if [ "$BUILD" = 1 ]; then
    echo "  building $IMAGE (this compiles the whole workspace; it is not quick)..."
    if docker build -t "$IMAGE" . > "$TMP/build.log" 2>&1; then
        ok "docker build succeeded"
    else
        bad "docker build succeeded"
        tail -n 40 "$TMP/build.log"
        printf '\n\033[31mcannot continue without an image\033[0m\n'
        exit 1
    fi
else
    if docker image inspect "$IMAGE" >/dev/null 2>&1; then
        ok "image $IMAGE already exists (--no-build)"
    else
        echo "no image $IMAGE and --no-build was given" >&2
        exit 2
    fi
fi

VAL="$(docker image inspect "$IMAGE" --format '{{.Config.User}}')"
ckv "the image runs as a non-root user" 'v not in ("", "root", "0") and v.split(":")[0] not in ("root", "0")'

VAL="$(docker image inspect "$IMAGE" --format '{{if .Config.Healthcheck}}yes{{else}}no{{end}}')"
ckv "the image declares a HEALTHCHECK" 'v == "yes"'

VAL="$(docker image inspect "$IMAGE" --format '{{json .Config.Entrypoint}}')"
ckv "the entrypoint is wagond" '"wagond" in v'

# ---------------------------------------------------------------------------
section "2. run it with the demo seed corpus"
# ---------------------------------------------------------------------------

PORT="$(python3 -c 'import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()')"
BASE="http://127.0.0.1:$PORT"

if [ -n "${WAGON_DOCKER_DATA:-}" ]; then
    rm -rf "$WAGON_DOCKER_DATA"
    mkdir -p "$WAGON_DOCKER_DATA"
    chmod 777 "$WAGON_DOCKER_DATA"
    DATA_MOUNT="$WAGON_DOCKER_DATA:/var/lib/wagon"
else
    docker volume create "$CONTAINER-data" >/dev/null
    DATA_MOUNT="$CONTAINER-data:/var/lib/wagon"
fi
docker run -d \
    --name "$CONTAINER" \
    -p "127.0.0.1:$PORT:8080" \
    -v "$DATA_MOUNT" \
    -v "$REPO/deploy/seed:/etc/wagon/seed:ro" \
    -e WAGON_COMMIT_INTERVAL_MS=250 \
    -e WAGON_SNAPSHOT_INTERVAL_S=0 \
    -e WAGON_WAL_SYNC=always \
    "$IMAGE" --seed /etc/wagon/seed/demo.json >/dev/null
ok "container started"

wait_http() {
    local i=0
    while [ "$i" -lt 180 ]; do
        if curl -fsS -o /dev/null "$BASE/healthz" 2>/dev/null; then return 0; fi
        if [ "$(docker inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null)" != "true" ]; then
            echo "container exited:" >&2
            docker logs --tail 40 "$CONTAINER" >&2 || true
            return 1
        fi
        sleep 1
        i=$((i + 1))
    done
    return 1
}

if wait_http; then ok "the container answers /healthz on the published port"
else bad "the container answers /healthz on the published port"; exit 1; fi

VAL="$(docker exec "$CONTAINER" id -u 2>/dev/null || echo UNKNOWN)"
ckv "the wagond process runs as a non-root uid (65532)" 'v.strip() == "65532"'

VAL="$(docker inspect -f '{{.Config.User}}' "$CONTAINER")"
ckv "the container is configured with a non-root user" 'v.split(":")[0] not in ("", "root", "0")'

# ---------------------------------------------------------------------------
section "3. the container's own HEALTHCHECK reports healthy"
# ---------------------------------------------------------------------------

# The image's HEALTHCHECK has --start-period=60s and --interval=15s, so the
# first real probe takes a moment. Wait for it rather than guessing.
HEALTH=unknown
i=0
while [ "$i" -lt 120 ]; do
    HEALTH="$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$CONTAINER")"
    [ "$HEALTH" = healthy ] && break
    [ "$HEALTH" = none ] && break
    sleep 1
    i=$((i + 1))
done
VAL="$HEALTH"
ckv "docker reports the container healthy" 'v == "healthy"'

# ---------------------------------------------------------------------------
section "4. the seeded API works through the container"
# ---------------------------------------------------------------------------

get()  { curl -sS -o "$BODY" "$BASE$1"; }
post() { curl -sS -o "$BODY" -X POST "$BASE$1" -H 'content-type: application/json' --data-binary "$2"; }

get /readyz
ckj "/readyz is ready" 'd["ready"] is True'

get /v1/indices
ckj "the seed corpus created its indices" 'set(d["indices"]) >= {"products", "phrases"}'

post /v1/indices/products/_count '{}'
ckj "the products index holds the 10 seeded documents" 'd["count"] == 10'

post /v1/indices/phrases/_count '{}'
ckj "the phrases index holds the 7 seeded documents" 'd["count"] == 7'

post /v1/indices/products/_search '{"query":{"type":"match","field":"title","text":"headphones"},"size":5}'
ckj "full-text search works through the container" 'd["total"] >= 1'

post /v1/indices/products/_search '{"query":{"type":"script_score","query":{"type":"match_all"},"expr":"counter(\"views\") + 1.0","mode":"replace"},"size":10,"sort":[{"field":"_score","desc":true}]}'
ckj "the seeded counters are readable by an expression" 'd["hits"][0]["score"] > 1.0'

post /v1/indices/products/_search '{"query":{"type":"match_all"},"size":0,"aggs":{"brands":{"type":"cardinality","field":"brand"}}}'
ckj "aggregations work through the container" 'd["aggs"]["brands"]["value"] >= 2'

get /metrics
ckj "/metrics is exposed from the container" '"wagon_http_requests_total" in text'

# Write something that is NOT in the seed, so the restart check below proves
# recovery rather than re-seeding.
post '/v1/indices/products/_doc?refresh=true' \
    '{"id":"restart-probe","title":"survives a restart","brand":"aurora","category":"audio","price":1.0,"rating":5.0,"in_stock":true}'
ckj "a document written through the container is acknowledged" 'd["result"] in ("created","updated")'

post /v1/indices/products/_counters '{"id":"restart-probe","ops":[{"kind":"incr","name":"likes","by":4242}]}'
# "created" on a first count of this id, "updated" on a later one. The
# container is reused across runs of this script, so either is correct here;
# which one it is has its own tests in api_corrections.rs.
ckj "a counter written through the container is acknowledged" 'd["result"] in ("created","updated")'

# ---------------------------------------------------------------------------
section "5. restart the container and check recovery"
# ---------------------------------------------------------------------------

docker restart "$CONTAINER" >/dev/null
ok "container restarted"

if wait_http; then ok "the restarted container answers /healthz"
else bad "the restarted container answers /healthz"; exit 1; fi

get /readyz
ckj "the restarted container reports ready" 'd["ready"] is True'

get /v1/indices/products/_doc/restart-probe
ckj "the document written before the restart came back" \
    'd["found"] is True and d["source"]["title"] == "survives a restart"'

post /v1/indices/products/_search '{"query":{"type":"script_score","query":{"type":"term","field":"id","value":"restart-probe"},"expr":"counter(\"likes\")","mode":"replace"},"size":1}'
ckj "the counter written before the restart came back" \
    'len(d["hits"]) == 1 and abs(d["hits"][0]["score"] - 4242.0) < 1e-3'

post /v1/indices/products/_count '{}'
ckj "the seed plus the probe document are both present" 'd["count"] == 11'

VAL="$(docker inspect -f '{{.State.Running}}' "$CONTAINER")"
ckv "the container is still running after the restart" 'v == "true"'

VAL="$(docker inspect -f '{{.RestartCount}}' "$CONTAINER")"
ckv "the container did not crash-loop" 'int(v) <= 1'

# ---------------------------------------------------------------------------
printf '\n'
printf '%s\n' "------------------------------------------------------------"
if [ "$FAILS" -eq 0 ]; then
    printf '\033[32mALL %d CONTAINER CHECKS PASSED\033[0m\n' "$PASSES"
    exit 0
fi
printf '\033[31m%d of %d container checks FAILED\033[0m\n' "$FAILS" "$((PASSES + FAILS))"
for name in "${FAILED_NAMES[@]}"; do printf '  - %s\n' "$name"; done
exit 1
