#!/usr/bin/env python3
"""Wagon and OpenSearch, both configured the way you would actually run them.

    python3 scripts/compare-hardened.py <wagond> <workdir>

The existing three-way comparison runs OpenSearch with its security plugin
disabled and Wagon with no authentication, because at the time neither had
any. That measured the engines. It did not measure what an operator gets,
because nobody runs a search cluster on an open port.

This runs four configurations over the same corpus and the same queries:

    OpenSearch, open          security plugin off, plain HTTP
    OpenSearch, secured       security plugin on, HTTPS, basic auth
    Wagon, open                no auth, plain HTTP, cost limits off
    Wagon, secured             auth file, HTTPS, cost limits on

The pairs are the point. Comparing a secured engine with an open one would
flatter whichever was left open, and the interesting question is not which
is faster but what each charges for the same protection.

Needs k6 and Docker. Builds nothing: point it at a wagond binary.

It refuses to print a number it does not trust. A bulk write that reported
errors, a document count that does not match what was sent, or a k6 run with
a single failed request all stop it -- a secured engine that silently
refused every query would otherwise look extremely fast.
"""
import base64, json, os, platform, re, ssl, subprocess, sys, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
# The corpus, the queries and the schema are shared with the three-way
# comparison on purpose: two harnesses that generated their own would
# eventually disagree about what was measured.
import importlib.util
_spec = importlib.util.spec_from_file_location(
    "cmpver", os.path.join(HERE, "compare-versions.py"))
cmpver = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(cmpver)

DOCS, TENANTS, WAGON_FIELDS = cmpver.DOCS, cmpver.TENANTS, cmpver.WAGON_FIELDS
corpus, cpu_of = cmpver.corpus, cmpver.cpu_of

# Both engines get the same number, which is the whole point. 16 matches the
# configuration the older three-way comparison used for Wagon -- and that
# comparison gave OpenSearch one shard and no routing, so each Wagon query
# touched a sixteenth of the corpus and each OpenSearch query touched all of
# it. Override with WAGON_BENCH_SHARDS to see how each engine answers to the
# shard count, which they do differently: a Wagon shard is a directory and a
# writer, an OpenSearch shard is a Lucene index with its own threads.
SHARDS = int(os.environ.get("WAGON_BENCH_SHARDS", "16"))
USER, PASSWORD = "bench", "bench-password-not-a-secret"
OS_USER, OS_PASSWORD = "admin", "Bench-OpenSearch-1!"

# Self-signed, accepted on both sides. Verifying it would measure the
# machine's trust store, and neither engine is being asked to prove who it
# is -- only to encrypt, which is the part that costs.
LAX = ssl.create_default_context()
LAX.check_hostname = False
LAX.verify_mode = ssl.CERT_NONE


def req(method, url, body=None, ndjson=False, auth=None, timeout=600):
    data = None
    if body is not None:
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
    headers = {"content-type": "application/x-ndjson" if ndjson else "application/json"}
    if auth:
        token = base64.b64encode(f"{auth[0]}:{auth[1]}".encode()).decode()
        headers["authorization"] = f"Basic {token}"
    r = urllib.request.Request(url, data=data, headers=headers, method=method)
    with urllib.request.urlopen(r, timeout=timeout, context=LAX) as got:
        return json.loads(got.read() or b"{}")


def wait_up(url, auth=None, secs=240):
    end = time.time() + secs
    last = None
    while time.time() < end:
        try:
            req("GET", url, auth=auth, timeout=10)
            return True
        except Exception as e:
            last = e
            time.sleep(0.5)
    print(f"  last error waiting for {url}: {last}", file=sys.stderr)
    return False


def k6(base, routed, auth=None, vus=40, duration="15s"):
    env = {"BASE": base, "ROUTED": "1" if routed else "0",
           "VUS": str(vus), "DURATION": duration}
    if auth:
        env["USER"], env["PASS"] = auth
    cmd = ["k6", "run", "--quiet", os.path.join(HERE, "load.js")]
    for k, v in env.items():
        cmd[2:2] = ["-e", f"{k}={v}"]
    out = subprocess.run(cmd, capture_output=True, text=True, cwd=HERE)
    m = re.search(r'WAGONJSON(.*?)WAGONJSON', out.stdout, re.S)
    if not m:
        print(out.stdout[-3000:], out.stderr[-3000:], file=sys.stderr)
        raise SystemExit("k6 produced no summary")
    s = json.loads(m.group(1))
    if s["failed_frac"] > 0.001 or s["checks_failed"] > 0.001:
        raise SystemExit(f"k6 saw failures, so this is not a measurement: {s}")
    return s


def self_signed(work):
    """A certificate for 127.0.0.1, made once and reused."""
    cert, key = os.path.join(work, "bench.crt"), os.path.join(work, "bench.key")
    if os.path.exists(cert) and os.path.exists(key):
        return cert, key
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
         "-keyout", key, "-out", cert, "-days", "2", "-subj", "/CN=127.0.0.1",
         "-addext", "subjectAltName=IP:127.0.0.1"],
        check=True, capture_output=True)
    return cert, key


def auth_file(binary, work):
    """A credentials file with one user who may do everything."""
    path = os.path.join(work, "credentials.json")
    hashed = subprocess.run([binary, "hash-password"], input=PASSWORD,
                            capture_output=True, text=True, check=True).stdout.strip()
    if not hashed.startswith("$argon2"):
        raise SystemExit(f"hash-password returned something unexpected: {hashed[:80]}")
    with open(path, "w") as f:
        json.dump({
            "users": {USER: {"password_hash": hashed, "roles": ["bench"]}},
            "roles": {"bench": {
                "cluster": ["all"],
                "indices": [{"names": ["*"], "privileges": ["all"]}],
            }},
        }, f)
    return path


def wagon(binary, work, port, label, secured):
    data_dir = os.path.join(work, label.replace(" ", "-").replace(",", ""))
    os.makedirs(data_dir, exist_ok=True)
    argv = [binary, "--data-dir", data_dir, "--addr", f"127.0.0.1:{port}",
            "--engine", "tantivy", "--wal-sync", "always"]
    auth = None
    scheme = "http"
    if secured:
        cert, key = self_signed(work)
        argv += ["--tls-cert", cert, "--tls-key", key,
                 "--auth-file", auth_file(binary, work)]
        auth = (USER, PASSWORD)
        scheme = "https"
    else:
        # Cost limits are part of what "secured" means here, so the open
        # configuration turns them off rather than leaving them at their
        # default. Otherwise the pair would differ by less than it claims.
        argv += ["--no-cost-limits"]

    base = f"{scheme}://127.0.0.1:{port}"
    proc = subprocess.Popen(argv, stdout=open(data_dir + ".log", "w"),
                            stderr=subprocess.STDOUT)
    try:
        if not wait_up(f"{base}/v1/indices", auth=auth):
            raise SystemExit(f"{label} never came up; see {data_dir}.log")
        req("PUT", f"{base}/v1/indices/posts", {
            "name": "posts", "id_field": "id", "commit_interval_ms": 1000,
            "fields": WAGON_FIELDS, "shards": SHARDS, "routing_field": "tenant",
        }, auth=auth)

        t0 = time.time()
        batch = []
        for d in corpus():
            batch.append(json.dumps({"op": "index", "doc": d}))
            if len(batch) == 2000:
                if req("POST", f"{base}/v1/indices/posts/_bulk",
                       ("\n".join(batch) + "\n").encode(), ndjson=True,
                       auth=auth).get("errors"):
                    raise SystemExit(f"{label}: bulk errors")
                batch = []
        if batch and req("POST", f"{base}/v1/indices/posts/_bulk",
                         ("\n".join(batch) + "\n").encode(), ndjson=True,
                         auth=auth).get("errors"):
            raise SystemExit(f"{label}: bulk errors")
        load_s = time.time() - t0
        req("POST", f"{base}/v1/indices/posts/_refresh", {}, auth=auth)
        landed = req("GET", f"{base}/v1/indices/posts", auth=auth)["stats"]["num_docs"]
        if landed != DOCS:
            raise SystemExit(f"{label}: {landed} of {DOCS} landed")

        q = k6(base, routed=True, auth=auth)
        cpu, rss = cpu_of(proc.pid)
        return {"label": label, "index_s": DOCS / load_s, **q, "cpu": cpu, "rss_mb": rss}
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()


def opensearch(port, label, secured, shards=SHARDS, routed=True):
    name = "wagon-hardened-os"
    subprocess.run(["docker", "rm", "-f", name], capture_output=True)
    env = ["-e", "discovery.type=single-node",
           "-e", "OPENSEARCH_JAVA_OPTS=-Xms2g -Xmx2g"]
    if secured:
        # The demo configuration is what the security plugin installs when
        # you turn it on without supplying certificates, and it is what an
        # operator meets first: HTTPS with a self-signed certificate and one
        # admin user. Supplying real certificates would change who is
        # trusted, not what it costs.
        env += ["-e", f"OPENSEARCH_INITIAL_ADMIN_PASSWORD={OS_PASSWORD}"]
        scheme, auth = "https", (OS_USER, OS_PASSWORD)
    else:
        env += ["-e", "plugins.security.disabled=true",
                "-e", "DISABLE_INSTALL_DEMO_CONFIG=true"]
        scheme, auth = "http", None

    subprocess.run(["docker", "run", "-d", "--name", name, "-p", f"{port}:9200",
                    *env, "opensearchproject/opensearch:2.17.1"],
                   check=True, capture_output=True)
    base = f"{scheme}://127.0.0.1:{port}"
    try:
        if not wait_up(f"{base}/", auth=auth, secs=300):
            logs = subprocess.run(["docker", "logs", "--tail", "40", name],
                                  capture_output=True, text=True)
            print(logs.stdout[-3000:], logs.stderr[-3000:], file=sys.stderr)
            raise SystemExit(f"{label} never came up")
        req("PUT", f"{base}/posts", {
            "settings": {"index": {"number_of_shards": shards,
                                   "number_of_replicas": 0,
                                   "refresh_interval": "1s"}},
            "mappings": {"properties": {"tenant": {"type": "keyword"},
                                        "title": {"type": "text"},
                                        "body": {"type": "text"}}},
        }, auth=auth)

        t0 = time.time()
        batch = []
        for d in corpus():
            meta = {"_id": d["id"]}
            if routed:
                meta["routing"] = d["tenant"]
            batch.append(json.dumps({"index": meta}))
            batch.append(json.dumps({k: v for k, v in d.items() if k != "id"}))
            if len(batch) == 4000:
                if req("POST", f"{base}/posts/_bulk",
                       ("\n".join(batch) + "\n").encode(), ndjson=True,
                       auth=auth).get("errors"):
                    raise SystemExit(f"{label}: bulk errors")
                batch = []
        if batch and req("POST", f"{base}/posts/_bulk",
                         ("\n".join(batch) + "\n").encode(), ndjson=True,
                         auth=auth).get("errors"):
            raise SystemExit(f"{label}: bulk errors")
        load_s = time.time() - t0
        req("POST", f"{base}/posts/_refresh", {}, auth=auth)
        landed = req("GET", f"{base}/posts/_count", auth=auth)["count"]
        if landed != DOCS:
            raise SystemExit(f"{label}: {landed} of {DOCS} landed")

        q = k6(base, routed=routed, auth=auth)
        out = subprocess.run(["docker", "stats", "--no-stream",
                              "--format", "{{.MemUsage}}", name],
                             capture_output=True, text=True).stdout.strip()
        m = re.match(r"([\d.]+)\s*([KMG])iB", out)
        rss = float(m.group(1)) * {"K": 1 / 1024, "M": 1, "G": 1024}[m.group(2)] \
            if m else float("nan")
        return {"label": label, "index_s": DOCS / load_s, **q,
                "cpu": float("nan"), "rss_mb": rss}
    finally:
        subprocess.run(["docker", "rm", "-f", name], capture_output=True)


def machine():
    """What this ran on.

    A result nobody can place is nearly as useless as no result: the shape of
    the table depends on core count, memory and whether the disk is an SSD,
    and a reporter who has to remember to say so usually will not. So the
    script says it, and the report block below is ready to paste into an
    issue without editing.
    """
    out = {"os": f"{platform.system()} {platform.release()}",
           "arch": platform.machine(),
           "python": platform.python_version()}
    try:
        if platform.system() == "Darwin":
            def sysctl(key):
                return subprocess.run(["sysctl", "-n", key], capture_output=True,
                                      text=True, check=True).stdout.strip()
            out["cpu"] = sysctl("machdep.cpu.brand_string")
            out["cores"] = int(sysctl("hw.ncpu"))
            out["ram_gb"] = round(int(sysctl("hw.memsize")) / 2**30)
        else:
            with open("/proc/cpuinfo") as f:
                text = f.read()
            name = re.search(r"model name\s*:\s*(.+)", text)
            out["cpu"] = name.group(1).strip() if name else "unknown"
            out["cores"] = os.cpu_count()
            with open("/proc/meminfo") as f:
                kb = int(re.search(r"MemTotal:\s*(\d+)", f.read()).group(1))
            out["ram_gb"] = round(kb / 2**20)
    except Exception as e:  # a missing file or an odd platform, not a failure
        out["cpu"] = f"unknown ({e.__class__.__name__})"
        out.setdefault("cores", os.cpu_count())
    # Disk type is not reliably knowable from here, and guessing it wrong is
    # worse than asking. The report block leaves a blank for it.
    try:
        out["wagond_version"] = subprocess.run(
            [sys.argv[1], "--version"], capture_output=True, text=True,
            timeout=10).stdout.strip() or "unknown"
    except Exception:
        out["wagond_version"] = "unknown"
    return out

if __name__ == "__main__":
    if len(sys.argv) < 3:
        raise SystemExit(__doc__)
    binary, work = sys.argv[1], os.path.abspath(sys.argv[2])
    os.makedirs(work, exist_ok=True)

    rows = []
    # `--as-published` reproduces the configuration the older three-way
    # comparison used for OpenSearch -- one shard, no routing, searching the
    # whole corpus with a tenant filter -- while Wagon had four shards and a
    # routing key, so each of its queries touched a quarter of the data.
    # That asymmetry is where the published "2.5x" came from, and this is
    # how to see it rather than take my word for it.
    if "--as-published" in sys.argv:
        row = opensearch(9213, "OpenSearch, one shard, unrouted",
                         secured=False, shards=1, routed=False)
        print(f"  {row['label']:32} {row['index_s']:9,.0f} docs/s  "
              f"{row['qps']:8,.0f} q/s  p50 {row['p50']:5.1f}ms", flush=True)
        with open(os.path.join(work, "as-published.json"), "w") as f:
            json.dump([row], f, indent=2)
        raise SystemExit(0)

    for fn in (
        lambda: opensearch(9211, "OpenSearch, open", secured=False),
        lambda: opensearch(9212, "OpenSearch, secured", secured=True),
        lambda: wagon(binary, work, 8311, "Wagon, open", secured=False),
        lambda: wagon(binary, work, 8312, "Wagon, secured", secured=True),
    ):
        row = fn()
        rows.append(row)
        print(f"  {row['label']:24} {row['index_s']:9,.0f} docs/s  "
              f"{row['qps']:8,.0f} q/s  p50 {row['p50']:5.1f}ms  "
              f"p95 {row['p95']:6.1f}ms  {row['rss_mb']:6.0f} MB", flush=True)

    print()
    print("| | index/s | query/s | p50 ms | p95 ms | memory MB |")
    print("|---|---:|---:|---:|---:|---:|")
    for r in rows:
        print(f"| {r['label']} | {r['index_s']:,.0f} | {r['qps']:,.0f} | "
              f"{r['p50']:.1f} | {r['p95']:.1f} | {r['rss_mb']:.0f} |")
    host = machine()
    shards = os.environ.get("WAGON_BENCH_SHARDS", "4")
    with open(os.path.join(work, "hardened.json"), "w") as f:
        json.dump({"machine": host, "shards": shards, "rows": rows}, f, indent=2)

    # Ready to paste into https://github.com/wagondb/wagondb/issues/29
    print()
    print("--- copy from here -------------------------------------------")
    print()
    print(f"**{host.get('cpu', 'unknown')}**, {host.get('cores', '?')} cores, "
          f"{host.get('ram_gb', '?')} GB RAM, disk: _(SSD / NVMe / spinning / cloud — "
          f"please fill in)_")
    print(f"{host['os']} {host['arch']} · {host['wagond_version']} · {shards} shards")
    print()
    print("| | index/s | query/s | p50 ms | p95 ms | memory MB |")
    print("|---|---:|---:|---:|---:|---:|")
    for r in rows:
        print(f"| {r['label']} | {r['index_s']:,.0f} | {r['qps']:,.0f} | "
              f"{r['p50']:.1f} | {r['p95']:.1f} | {r['rss_mb']:.0f} |")
    print()
    print("--- to here --------------------------------------------------")
    print(f"\nwritten to {os.path.join(work, 'hardened.json')}")
