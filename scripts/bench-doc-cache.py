#!/usr/bin/env python3
"""What a document-store miss costs, at several concurrency levels.

Issue #45 item 5. `--doc-cache-entries` and `--doc-cache-bytes` make the
store a cache: a read that misses is rebuilt from the index instead of
answered from a hash map. That the miss is more expensive is obvious. How
much more, and whether it degrades under concurrency, was not measured, so
the sizing advice in docs/memory.md was reasoning rather than evidence.

    wagond --data-dir /tmp/c1 --addr 127.0.0.1:9311 &                       # uncapped
    wagond --data-dir /tmp/c2 --addr 127.0.0.1:9312 --doc-cache-entries 64 &  # capped
    python3 scripts/bench-doc-cache.py --hit-url http://127.0.0.1:9311 \
        --miss-url http://127.0.0.1:9312 --docs 20000

Two servers rather than one, because a cap cannot be changed on a running
node and a cache that has been warmed is no longer a cache. Both are given
the same corpus and the same reads; the only difference is the cap. The
capped one is given a cap far below the corpus, so nearly every read misses
-- this measures the *floor*, the cost when the cache never helps, not a
realistic hit rate.

Reported per concurrency level: median, p95, p99 and throughput, for both,
with the ratio. The tail matters more than the median here: a miss that is
4x slower on average but 40x slower at p99 is a different operational
story, and p99 is what a queue in front of the engine will feel.

The server's own `doc_store_hits` and `doc_store_misses` are read before
and after, so the run states what fraction actually missed rather than
assuming the cap did what was intended.
"""
import argparse
import json
import statistics
import sys
import threading
import time
import urllib.error
import urllib.request

TIMEOUT = 30


def call(url, path, body=None, method=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(
        url + path,
        data=data,
        method=method or ("POST" if data else "GET"),
        headers={"content-type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=TIMEOUT) as r:
        raw = r.read()
    return json.loads(raw) if raw else None


def schema(name):
    return {
        "name": name,
        "id_field": "id",
        "fields": [
            {"name": "id", "type": "keyword", "stored": True},
            {"name": "title", "type": "text", "stored": True},
            {"name": "body", "type": "text", "stored": True},
        ],
    }


def load(url, index, docs, body_bytes):
    try:
        call(url, f"/v1/indices/{index}", method="DELETE")
    except urllib.error.HTTPError:
        pass
    call(url, f"/v1/indices/{index}", schema(index), method="PUT")
    filler = "x" * body_bytes
    # Batch by bytes, not by count. A thousand 8 KiB documents is an 8 MiB
    # request body; the server answers 413 and the run dies with a stack
    # trace that reads like a crash. It is not one -- the HTTP body limit
    # is not configurable, so the batch has to fit under it. 512 KiB is
    # comfortably below and still a useful batch.
    per_batch = max(1, min(1000, (512 * 1024) // max(1, body_bytes)))
    batch, sent = [], 0
    for i in range(docs):
        batch.append(
            {"op": "index", "doc": {"id": f"d{i}", "title": f"doc {i}", "body": filler}}
        )
        if len(batch) == per_batch:
            bulk(url, index, batch)
            sent += len(batch)
            batch = []
            # Commit as we go. Eviction runs only on a write, and a record
            # written since the last commit is pinned -- the index cannot
            # answer for it yet, so dropping it would lose an acknowledged
            # write. Load the whole corpus and commit once at the end and
            # nothing is ever evictable while the writes are happening, so
            # a capped store finishes holding every document and the cap
            # appears not to work. It did work; it was never allowed to run.
            call(url, f"/v1/indices/{index}/_refresh", method="POST")
    if batch:
        bulk(url, index, batch)
        sent += len(batch)
    call(url, f"/v1/indices/{index}/_refresh", method="POST")
    return sent


def bulk(url, index, ops):
    payload = "\n".join(json.dumps(o) for o in ops) + "\n"
    req = urllib.request.Request(
        url + f"/v1/indices/{index}/_bulk",
        data=payload.encode(),
        method="POST",
        headers={"content-type": "application/x-ndjson"},
    )
    with urllib.request.urlopen(req, timeout=TIMEOUT) as r:
        out = json.loads(r.read())
    if out.get("errors"):
        bad = [i for i in out["items"] if i.get("error")][:3]
        raise SystemExit(f"bulk load failed: {bad}")


def doc_store_counters(url, index):
    info = call(url, f"/v1/indices/{index}")
    st = info["stats"]
    return st.get("doc_store_hits", 0), st.get("doc_store_misses", 0)


def read_worker(url, index, ids, start, stride, deadline, out):
    """Read documents by id until the deadline, recording each latency."""
    lat = []
    i = start
    n = len(ids)
    while time.monotonic() < deadline:
        doc = ids[i % n]
        i += stride
        t0 = time.perf_counter()
        try:
            call(url, f"/v1/indices/{index}/_doc/{doc}")
        except urllib.error.HTTPError as e:
            if e.code != 404:
                raise
        lat.append((time.perf_counter() - t0) * 1000.0)
    out.append(lat)


def measure(url, index, ids, concurrency, seconds):
    before = doc_store_counters(url, index)
    buckets, threads = [], []
    deadline = time.monotonic() + seconds
    t0 = time.monotonic()
    for c in range(concurrency):
        t = threading.Thread(
            target=read_worker,
            args=(url, index, ids, c * 7919, 7919, deadline, buckets),
            daemon=True,
        )
        t.start()
        threads.append(t)
    for t in threads:
        t.join()
    elapsed = time.monotonic() - t0
    after = doc_store_counters(url, index)

    lat = [x for b in buckets for x in b]
    lat.sort()
    if not lat:
        raise SystemExit("no reads completed")

    def pct(p):
        return lat[min(len(lat) - 1, int(len(lat) * p))]

    hits = after[0] - before[0]
    misses = after[1] - before[1]
    return {
        "n": len(lat),
        "rps": len(lat) / elapsed,
        "p50": statistics.median(lat),
        "p95": pct(0.95),
        "p99": pct(0.99),
        "hits": hits,
        "misses": misses,
        "miss_rate": misses / max(1, hits + misses),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--hit-url", required=True, help="an uncapped node")
    ap.add_argument("--miss-url", required=True, help="a node capped far below the corpus")
    ap.add_argument("--index", default="doccache")
    ap.add_argument("--docs", type=int, default=20000)
    ap.add_argument("--body-bytes", type=int, default=256)
    ap.add_argument("--seconds", type=float, default=4.0)
    ap.add_argument("--concurrency", default="1,2,4,8,16,32")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()

    levels = [int(x) for x in args.concurrency.split(",")]
    ids = [f"d{i}" for i in range(args.docs)]

    for label, url in (("resident", args.hit_url), ("capped", args.miss_url)):
        n = load(url, args.index, args.docs, args.body_bytes)
        print(f"loaded {n} documents into {label} ({url})", file=sys.stderr)

    rows = []
    for c in levels:
        hit = measure(args.hit_url, args.index, ids, c, args.seconds)
        miss = measure(args.miss_url, args.index, ids, c, args.seconds)
        rows.append({"concurrency": c, "resident": hit, "capped": miss})
        print(f"  c={c:>3} done", file=sys.stderr)

    if args.json:
        print(json.dumps(rows, indent=2))
        return

    print()
    print("Document-store reads: resident vs capped (nearly every read a miss)")
    print()
    print(
        f"{'conc':>5} | {'resident p50':>12} {'p99':>8} {'rps':>9}"
        f" | {'capped p50':>10} {'p99':>8} {'rps':>9} | {'p50 x':>6} {'p99 x':>6} {'rps x':>6}"
    )
    print("-" * 104)
    for r in rows:
        h, m = r["resident"], r["capped"]
        print(
            f"{r['concurrency']:>5} | {h['p50']:>11.3f}m {h['p99']:>7.3f} {h['rps']:>9.0f}"
            f" | {m['p50']:>9.3f}m {m['p99']:>7.3f} {m['rps']:>9.0f}"
            f" | {m['p50'] / h['p50']:>5.2f}x {m['p99'] / h['p99']:>5.2f}x"
            f" {h['rps'] / max(1e-9, m['rps']):>5.2f}x"
        )
    print()
    print("miss rate actually observed, to show the cap did what was intended:")
    for r in rows:
        print(
            f"  c={r['concurrency']:>3}  resident {r['resident']['miss_rate'] * 100:5.1f}%"
            f"   capped {r['capped']['miss_rate'] * 100:5.1f}%"
        )


if __name__ == "__main__":
    main()
