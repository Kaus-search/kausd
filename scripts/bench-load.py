#!/usr/bin/env python3
"""Memory and latency under a traffic spike, and whether memory comes back.

The sizing table in docs/sizing.md measures a node at rest. This measures one
under load, which is the figure that decides what you have to provision: an
engine whose memory triples during a burst has to be bought for the burst,
all year.

    wagond --data-dir /tmp/bench --addr 127.0.0.1:9200 &
    python3 scripts/bench-load.py --docs 200000 --cycles 12

Three phases:

  steady    a light read load, for a baseline
  spike     the same load at 16x concurrency, for the peak
  recovery  back to light, to see whether latency and memory return

then `--cycles` repetitions of the spike with writes mixed in, to answer the
question a single spike cannot: does memory plateau, or climb?

The writes **overwrite existing ids**. A benchmark that appends while it
measures is measuring its own data growth, which looks exactly like a leak
and is not one.

The workload is a filter-and-rank query over keyword, date, boolean and
rank_feature fields -- no full-text search. That is the shape where an engine
is paying for its ranking rather than its analysis, and it is the shape most
feed and catalogue workloads have.
"""
import argparse, json, random, statistics, subprocess, sys, threading, time, urllib.error, urllib.request

DAY_MS = 86_400_000


def rss_mb(pid):
    out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True)
    try:
        return int(out.stdout.strip()) / 1024
    except ValueError:
        return float("nan")


class Client:
    def __init__(self, base):
        self.base = base.rstrip("/")

    def call(self, method, path, body=None, ndjson=False, timeout=60):
        data = None
        ctype = "application/json"
        if body is not None:
            if ndjson:
                data, ctype = body.encode(), "application/x-ndjson"
            else:
                data = json.dumps(body).encode()
        req = urllib.request.Request(self.base + path, data=data, method=method,
                                     headers={"content-type": ctype})
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return json.loads(r.read() or b"{}")


MAPPING = {"mappings": {"properties": {
    "id": {"type": "keyword"}, "created_at": {"type": "date"},
    "start_date": {"type": "date"}, "end_date": {"type": "date"},
    "views_count": {"type": "rank_feature"}, "shares_count": {"type": "rank_feature"},
    "priority": {"type": "rank_feature"}, "owner_id": {"type": "keyword"},
    "asset_ids": {"type": "keyword"}, "audience_ids": {"type": "keyword"},
    "active": {"type": "boolean"}, "format": {"type": "keyword"},
    "slot": {"type": "keyword"}, "exclusive": {"type": "boolean"},
    "audience_ranks": {"type": "keyword"}, "free": {"type": "boolean"},
    "region": {"type": "keyword"}, "kind": {"type": "keyword"}}}}

AUDIENCES = 50_000


def make_doc(i, now, rnd):
    aud = [str(rnd.randint(1, AUDIENCES)) for _ in range(rnd.randint(1, 5))]
    return {"id": f"d{i}", "created_at": now - rnd.randint(0, 90) * DAY_MS,
            "start_date": now - rnd.randint(0, 30) * DAY_MS,
            "end_date": now + rnd.randint(1, 60) * DAY_MS,
            "views_count": rnd.randint(1, 100_000), "shares_count": rnd.randint(1, 5_000),
            "priority": rnd.randint(1, 100), "owner_id": f"o{i}",
            "asset_ids": [f"a{i}", f"a{i}b"], "audience_ids": aud,
            "active": rnd.random() > 0.1, "format": rnd.choice(["image", "video"]),
            "slot": rnd.choice(["feed", "story", "banner"]),
            "exclusive": rnd.random() > 0.7,
            "audience_ranks": [f"{a}:{rnd.randint(1, 9)}" for a in aud],
            "free": rnd.random() > 0.5, "region": str(rnd.randint(1, 500)),
            "kind": rnd.choice(["post", "greeting", "ad"])}


def search_body(now, rnd):
    aud = [str(rnd.randint(1, AUDIENCES)) for _ in range(rnd.randint(1, 10))]
    return {"size": 20, "query": {"bool": {
        "filter": [{"terms": {"audience_ids": aud}}, {"term": {"active": True}},
                   {"range": {"end_date": {"gte": now}}}],
        "should": [{"rank_feature": {"field": "views_count", "boost": 2,
                                     "saturation": {"pivot": 5000}}},
                   {"rank_feature": {"field": "priority",
                                     "saturation": {"pivot": 50}}}]}},
        "aggs": {"kinds": {"terms": {"field": "kind"}},
                 "slots": {"terms": {"field": "slot"}}}}


def load(c, index, ndocs, now, batch=2000):
    rnd = random.Random(7)
    try:
        c.call("DELETE", f"/{index}")
    except urllib.error.HTTPError:
        pass
    c.call("PUT", f"/{index}", MAPPING)
    t0 = time.time()
    for start in range(0, ndocs, batch):
        lines = []
        for i in range(start, min(start + batch, ndocs)):
            d = make_doc(i, now, rnd)
            lines.append(json.dumps({"index": {"_index": index, "_id": d["id"]}}))
            lines.append(json.dumps(d))
        c.call("POST", "/_bulk", "\n".join(lines) + "\n", ndjson=True, timeout=180)
    c.call("POST", f"/{index}/_refresh")
    return time.time() - t0


class Load:
    """Readers, and writers that overwrite rather than append."""

    def __init__(self, c, index, ndocs, now):
        self.c, self.index, self.ndocs, self.now = c, index, ndocs, now
        self.stop = False
        self.reads = self.writes = self.errors = 0
        self.lat = []
        self._lock = threading.Lock()

    def _reader(self, rnd):
        while not self.stop:
            t = time.time()
            try:
                self.c.call("POST", f"/{self.index}/_search", search_body(self.now, rnd), timeout=60)
                with self._lock:
                    self.lat.append((time.time() - t) * 1000)
                    self.reads += 1
            except Exception:
                with self._lock:
                    self.errors += 1

    def _writer(self, rnd):
        while not self.stop:
            try:
                lines = []
                for _ in range(200):
                    d = make_doc(rnd.randrange(self.ndocs), self.now, rnd)
                    lines.append(json.dumps({"index": {"_index": self.index, "_id": d["id"]}}))
                    lines.append(json.dumps(d))
                self.c.call("POST", "/_bulk", "\n".join(lines) + "\n", ndjson=True, timeout=120)
                with self._lock:
                    self.writes += 200
            except Exception:
                with self._lock:
                    self.errors += 1

    def run(self, pid, readers, writers, seconds):
        self.stop = False
        self.reads = self.writes = self.errors = 0
        self.lat = []
        ts = [threading.Thread(target=self._reader, args=(random.Random(100 + i),), daemon=True)
              for i in range(readers)]
        ts += [threading.Thread(target=self._writer, args=(random.Random(900 + i),), daemon=True)
               for i in range(writers)]
        for t in ts:
            t.start()
        peak, end = 0.0, time.time() + seconds
        while time.time() < end:
            peak = max(peak, rss_mb(pid))
            time.sleep(0.25)
        self.stop = True
        for t in ts:
            t.join(timeout=10)
        s = sorted(self.lat)
        pct = lambda p: s[min(int(len(s) * p), len(s) - 1)] if s else float("nan")
        return {"peak": peak, "qps": self.reads / seconds, "wps": self.writes / seconds,
                "p50": pct(0.50), "p99": pct(0.99), "errors": self.errors}


def find_pid(url):
    """The node's pid from the port it listens on.

    A port can have more than one process against it -- a Docker proxy in
    front of a container is the usual one -- so candidates whose executable
    is not the node are dropped, and anything still ambiguous is reported
    rather than guessed. Measuring the memory of the wrong process silently
    would be worse than not measuring it.
    """
    port = url.rsplit(":", 1)[-1].split("/")[0]
    out = subprocess.run(["lsof", "-ti", f"tcp:{port}", "-sTCP:LISTEN"],
                         capture_output=True, text=True)
    pids = [int(p) for p in out.stdout.split() if p.strip().isdigit()]
    if not pids:
        sys.exit(f"nothing is listening on port {port}. Start the node, or pass --pid.")

    def command(p):
        r = subprocess.run(["ps", "-o", "command=", "-p", str(p)], capture_output=True, text=True)
        return r.stdout.strip()

    named = [p for p in pids if "wagond" in command(p)]
    if len(named) == 1:
        return named[0]
    if len(pids) == 1:
        return pids[0]
    rows = "\n".join(f"    {p}  {command(p)[:70]}" for p in (named or pids))
    sys.exit(f"several processes hold port {port} -- pass --pid to say which is the node:\n{rows}")


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--url", default="http://127.0.0.1:9200")
    ap.add_argument("--pid", type=int, help="the node's pid; found from --url if omitted")
    ap.add_argument("--index", default="bench")
    ap.add_argument("--docs", type=int, default=200_000)
    ap.add_argument("--cycles", type=int, default=12)
    ap.add_argument("--readers", type=int, default=28)
    ap.add_argument("--writers", type=int, default=4)
    ap.add_argument("--seconds", type=int, default=10)
    a = ap.parse_args()

    pid = a.pid
    if pid is None:
        pid = find_pid(a.url)

    c, now = Client(a.url), int(time.time() * 1000)
    print(f"node pid {pid}, {a.url}")
    print(f"  empty node                   {rss_mb(pid):7.1f} MB")
    secs = load(c, a.index, a.docs, now)
    print(f"  indexed {a.docs:,} docs in {secs:5.1f}s  ({a.docs / secs:,.0f}/s)")
    print(f"  after indexing               {rss_mb(pid):7.1f} MB\n")

    lg = Load(c, a.index, a.docs, now)
    print(f"  {'phase':<10} {'threads':>7} {'q/s':>7} {'p50':>9} {'p99':>9} {'peak RSS':>10} {'errors':>7}")
    for name, r in (("steady", 2), ("SPIKE", a.readers + a.writers), ("recovery", 2)):
        m = lg.run(pid, r, 0, a.seconds)
        print(f"  {name:<10} {r:7d} {m['qps']:7.0f} {m['p50']:8.1f}ms {m['p99']:8.1f}ms "
              f"{m['peak']:9.1f}MB {m['errors']:7d}")

    print(f"\n  {a.cycles} cycles, {a.readers} readers + {a.writers} writers, corpus fixed at {a.docs:,}")
    settled = []
    for i in range(1, a.cycles + 1):
        m = lg.run(pid, a.readers, a.writers, a.seconds)
        time.sleep(6)
        s = rss_mb(pid)
        settled.append(s)
        print(f"    cycle {i:2d}: peak {m['peak']:7.1f}  settled {s:7.1f} MB   "
              f"{m['qps']:4.0f} q/s + {m['wps']:5.0f} docs/s   errors {m['errors']}")

    n = max(1, min(3, len(settled) // 2))
    first, last = sum(settled[:n]) / n, sum(settled[-n:]) / n
    count = c.call("GET", f"/{a.index}/_count")["count"]
    print(f"\n  documents at the end         {count:,}" +
          ("" if count == a.docs else f"   ** CORPUS GREW -- drift below is not a leak measurement **"))
    print(f"  settled, first {n}             {first:7.1f} MB")
    print(f"  settled, last {n}              {last:7.1f} MB")
    print(f"  drift                        {last - first:+7.1f} MB")
    time.sleep(25)
    print(f"  idle, 25s later              {rss_mb(pid):7.1f} MB")


if __name__ == "__main__":
    main()
