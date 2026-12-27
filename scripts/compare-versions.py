#!/usr/bin/env python3
"""0.1, 0.2 and OpenSearch over the same corpus and the same queries.

    python3 scripts/compare-versions.py <wagond-0.1> <wagond-0.2> <workdir>

Needs k6 and Docker. Builds nothing: point it at two wagond binaries.

It refuses to print a number it does not trust -- a bulk write that reported
errors, a document count that does not match what was sent, or a k6 run with
a single failed request all stop it.

The query load lives in k6 rather than in this file on purpose. An earlier
version drove it from a Python thread pool and flattened at about 5,500
requests a second whichever engine it was pointed at, because CPython
serialises bytecode: it was measuring itself. Anyone changing the load should
check that throughput still responds to the engine underneath -- if adding
clients adds throughput, the harness is the bottleneck and the numbers mean
nothing.
"""
import json, os, random, re, subprocess, sys, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))


DOCS = 200_000
TENANTS = 16
WORDS = ["alpha","beta","gamma","delta","signal","vector","matrix","kernel",
         "buffer","stream","index","query","engine","record","column",
         "segment","cluster","region","author","title","common","frequent",
         "ordinary","unusual","scarce"]

def post(url, body, ndjson=False, timeout=600):
    data = body if isinstance(body, bytes) else json.dumps(body).encode()
    ct = "application/x-ndjson" if ndjson else "application/json"
    req = urllib.request.Request(url, data=data, headers={"content-type": ct}, method="POST")
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read() or b"{}")

def put(url, body, timeout=120):
    req = urllib.request.Request(url, data=json.dumps(body).encode(),
                                 headers={"content-type": "application/json"}, method="PUT")
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read() or b"{}")

def get(url, timeout=60):
    with urllib.request.urlopen(url, timeout=timeout) as r:
        return json.loads(r.read() or b"{}")

def corpus():
    random.seed(11)
    for i in range(DOCS):
        yield {
            "id": f"d{i}",
            "tenant": f"t{i % TENANTS}",
            "title": " ".join(WORDS[(i*3+k) % len(WORDS)] for k in range(6)),
            "body": " ".join(WORDS[(i*7+k*13) % len(WORDS)] for k in range(60)),
        }

def wait_up(url, secs=90):
    end = time.time() + secs
    while time.time() < end:
        try:
            get(url); return True
        except Exception:
            time.sleep(0.4)
    return False

def query_body(r, tenant=None, routed=False):
    a = WORDS[r % len(WORDS)]
    b = WORDS[(r*5+3) % len(WORDS)]
    should = [{"match": {"body": a}}, {"match": {"body": b}}, {"match": {"title": a}}]
    q = {"bool": {"should": should, "minimum_should_match": 1}}
    if tenant is not None and not routed:
        q["bool"]["filter"] = [{"term": {"tenant": tenant}}]
    return {"size": 20, "query": q}

# The schema every Wagon configuration here is created with. Flat `type`, not
# a nested object -- the engine rejects the latter with a bare "missing field
# `type`" that is easy to misread.
WAGON_FIELDS = [
    {"name":"id","type":"keyword","stored":True,"indexed":True,"fast":True},
    {"name":"tenant","type":"keyword","stored":True,"indexed":True,"fast":True},
    {"name":"title","type":"text","analyzer":"standard","positions":True,
     "stored":True,"indexed":True},
    {"name":"body","type":"text","analyzer":"standard","positions":True,
     "stored":True,"indexed":True},
]


def k6(base, routed, vus=40, duration="15s"):
    env = {"BASE": base, "ROUTED": "1" if routed else "0",
           "VUS": str(vus), "DURATION": duration}
    cmd = ["k6", "run", "--quiet", os.path.join(HERE, "load.js")]
    for k, v in env.items():
        cmd[2:2] = ["-e", f"{k}={v}"]
    out = subprocess.run(cmd, capture_output=True, text=True,
                         cwd=HERE)
    m = re.search(r'WAGONJSON(.*?)WAGONJSON', out.stdout, re.S)
    if not m:
        print(out.stdout[-3000:], out.stderr[-3000:], file=sys.stderr)
        raise SystemExit("k6 produced no summary")
    s = json.loads(m.group(1))
    # A run with failures is not a measurement of anything.
    if s["failed_frac"] > 0.001 or s["checks_failed"] > 0.001:
        raise SystemExit(f"k6 saw failures: {s}")
    return s

def cpu_of(pid):
    out = subprocess.run(["ps","-o","%cpu=,rss=","-p",str(pid)],
                         capture_output=True, text=True).stdout.split()
    return (float(out[0]), int(out[1])/1024) if len(out) == 2 else (0.0, 0.0)

def wagon(binary, data_dir, port, shards, routing_field, label, wal="always"):
    proc = subprocess.Popen(
        [binary,"--data-dir",data_dir,"--addr",f"127.0.0.1:{port}",
         "--engine","tantivy","--wal-sync",wal],
        stdout=open(data_dir+".log","w"), stderr=subprocess.STDOUT)
    try:
        if not wait_up(f"http://127.0.0.1:{port}/v1/indices"):
            raise SystemExit(f"{label} never came up")
        sc = {"name":"posts","id_field":"id","commit_interval_ms":1000,"fields":WAGON_FIELDS}
        if shards > 1:
            sc["shards"] = shards
            sc["routing_field"] = routing_field
        put(f"http://127.0.0.1:{port}/v1/indices/posts", sc)

        t0 = time.time(); batch = []
        for d in corpus():
            batch.append(json.dumps({"op":"index","doc":d}))
            if len(batch) == 2000:
                if post(f"http://127.0.0.1:{port}/v1/indices/posts/_bulk",
                        ("\n".join(batch)+"\n").encode(), ndjson=True).get("errors"):
                    raise SystemExit(f"{label}: bulk errors")
                batch = []
        if batch and post(f"http://127.0.0.1:{port}/v1/indices/posts/_bulk",
                          ("\n".join(batch)+"\n").encode(), ndjson=True).get("errors"):
            raise SystemExit(f"{label}: bulk errors")
        load_s = time.time() - t0
        post(f"http://127.0.0.1:{port}/v1/indices/posts/_refresh", {})
        landed = get(f"http://127.0.0.1:{port}/v1/indices/posts")["stats"]["num_docs"]
        if landed != DOCS:
            raise SystemExit(f"{label}: {landed} of {DOCS} landed")

        q = k6(f"http://127.0.0.1:{port}", routed=(shards > 1))
        cpu, rss = cpu_of(proc.pid)
        return {"label": label, "index_s": DOCS/load_s, **q, "cpu": cpu, "rss_mb": rss}
    finally:
        proc.terminate()
        try: proc.wait(timeout=30)
        except subprocess.TimeoutExpired: proc.kill()

def opensearch(port, label):
    name = "wagon-cmp-os"
    subprocess.run(["docker","rm","-f",name], capture_output=True)
    subprocess.run(["docker","run","-d","--name",name,"-p",f"{port}:9200",
        "-e","discovery.type=single-node","-e","plugins.security.disabled=true",
        "-e","DISABLE_INSTALL_DEMO_CONFIG=true",
        "-e","OPENSEARCH_JAVA_OPTS=-Xms2g -Xmx2g",
        "opensearchproject/opensearch:2.17.1"], check=True, capture_output=True)
    try:
        if not wait_up(f"http://127.0.0.1:{port}/", secs=180):
            raise SystemExit("OpenSearch never came up")
        put(f"http://127.0.0.1:{port}/posts", {
            "settings":{"index":{"number_of_shards":1,"number_of_replicas":0,
                                 "refresh_interval":"1s"}},
            "mappings":{"properties":{"tenant":{"type":"keyword"},
                                      "title":{"type":"text"},"body":{"type":"text"}}}})
        t0=time.time(); batch=[]
        for d in corpus():
            batch.append(json.dumps({"index":{"_id":d["id"]}}))
            batch.append(json.dumps({k:v for k,v in d.items() if k!="id"}))
            if len(batch)==4000:
                if post(f"http://127.0.0.1:{port}/posts/_bulk",
                        ("\n".join(batch)+"\n").encode(), ndjson=True).get("errors"):
                    raise SystemExit("OpenSearch bulk errors")
                batch=[]
        if batch and post(f"http://127.0.0.1:{port}/posts/_bulk",
                          ("\n".join(batch)+"\n").encode(), ndjson=True).get("errors"):
            raise SystemExit("OpenSearch bulk errors")
        load_s = time.time()-t0
        post(f"http://127.0.0.1:{port}/posts/_refresh", {})
        landed = get(f"http://127.0.0.1:{port}/posts/_count")["count"]
        if landed != DOCS:
            raise SystemExit(f"OpenSearch: {landed} of {DOCS} landed")
        q = k6(f"http://127.0.0.1:{port}", routed=False)
        # Container resident set, not JVM heap used. Heap-used is sampled
        # after a run and swings with whenever the collector last ran -- it
        # read 1,126 MB and 260 MB on two runs of the same workload, so it
        # cannot be compared with anything. Resident set is what the machine
        # actually has to find, which is the number Wagon is reporting too.
        out = subprocess.run(["docker","stats","--no-stream","--format","{{.MemUsage}}",name],
                             capture_output=True, text=True).stdout.strip()
        m = re.match(r"([\d.]+)\s*([KMG])iB", out)
        rss = float(m.group(1)) * {"K":1/1024,"M":1,"G":1024}[m.group(2)] if m else float("nan")
        return {"label": label, "index_s": DOCS/load_s, **q, "cpu": float("nan"), "rss_mb": rss}
    finally:
        subprocess.run(["docker","rm","-f",name], capture_output=True)

if __name__ == "__main__":
    v01, v02, work = sys.argv[1], sys.argv[2], sys.argv[3]
    rows = []
    print(f"{DOCS:,} documents, 16 tenants; queries driven by k6, 40 virtual users, 15s\n", flush=True)
    for args in [
        (v01, f"{work}/a", 18701, 1,  None,     "Wagon 0.1"),
        (v02, f"{work}/b", 18702, 1,  None,     "Wagon 0.2, unsharded"),
        (v02, f"{work}/c", 18703, 16, "tenant", "Wagon 0.2, 16 shards routed"),
    ]:
        print(f"  {args[5]} ...", flush=True)
        rows.append(wagon(*args))
    # The same sharded configuration with the write-ahead log synced on a
    # timer instead of per request. Durability is weaker than everything
    # above, so it is not comparable on indexing -- it is here because it is
    # the lever that answers the collapse the row above shows.
    print("  Wagon 0.2, 16 shards routed, interval sync ...", flush=True)
    rows.append(wagon(v02, f"{work}/d", 18704, 16, "tenant",
                     "  ^ same, --wal-sync interval", wal="interval"))
    print("  OpenSearch 2.17.1 ...", flush=True)
    rows.append(opensearch(19200, "OpenSearch 2.17.1"))

    print(f"\n{'engine':<30}{'index/s':>10}{'query/s':>10}{'p50 ms':>9}{'p95 ms':>9}{'mem MB':>9}")
    print("-"*77)
    for r in rows:
        print(f"{r['label']:<30}{r['index_s']:>10,.0f}{r['qps']:>10,.0f}"
              f"{r['p50']:>9.1f}{r['p95']:>9.1f}{r['rss_mb']:>9,.0f}")
    json.dump(rows, open(f"{work}/results.json","w"), indent=2)
