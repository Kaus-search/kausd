#!/usr/bin/env python3
"""Cut the power under a node, over and over, on one machine.

SIGKILL proves recovery from a dead process and nothing more: the kernel still
has every byte that was written, synced or not. This runs wagond with synced.c
loaded, which keeps a copy of what each fsync covered, kills it at a random
moment, rebuilds the data directory from those copies alone, starts a node on
the result, and asks whether every acknowledged write is still there.

`scripts/power-loss-test.py` cuts the power of a real virtual machine. It is the
stronger test and needs a cloud account; this one runs anywhere there is Linux
and a C compiler, and can stop a node in the middle of anything.

    cargo build --release -p wagon-server
    python3 scripts/power-cut/run.py                       # every configuration
    python3 scripts/power-cut/run.py --rounds 20 --seed 7  # longer, repeatable

What must hold, for each configuration:

* `--wal-sync always`: nothing acknowledged is missing, documents or counters.
* `--wal-sync interval`: a write acknowledged longer ago than the interval is
  there. One acknowledged since may be missing, which is what the setting says.
* Always: the node starts, and what it accepts afterwards survives the next cut.
"""
import argparse
import json
import os
import random
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
WRITERS = 4
IDS = 12  # per writer: few, so most writes replace or delete something

CONFIGS = [
    # name, --wal-sync, --index-sync, --write-streams, shards
    ("always", "always", "every-commit", 1, 1),
    ("always, index on demand", "always", "on-demand", 1, 1),
    ("always, on demand, 3 shards, 4 streams", "always", "on-demand", 4, 3),
    ("interval", "interval", "every-commit", 1, 1),
    ("interval, on demand, 3 shards", "interval", "on-demand", 1, 3),
]


class Node:
    def __init__(self, binary, preload, data, copy, config):
        _, wal, index, streams, _ = config
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        self.base = f"http://127.0.0.1:{port}"
        self.log = open(data.parent / "wagond.log", "ab")
        env = dict(os.environ, LD_PRELOAD=str(preload), SYNCED_ROOT=str(data),
                   SYNCED_COPY=str(copy))
        self.process = subprocess.Popen(
            [str(binary), "--data-dir", str(data), "--addr", f"127.0.0.1:{port}",
             "--wal-sync", wal, "--index-sync", index, "--write-streams", str(streams),
             # Small, so that rolling to a new segment and dropping old ones
             # happen all the time and not once a day.
             "--wal-segment-bytes", "20000", "--snapshot-interval-s", "0",
             "--shutdown-grace-ms", "0"],
            env=env, stdout=self.log, stderr=self.log)

    def call(self, method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(self.base + path, data=data, method=method,
                                     headers={"content-type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=20) as r:
                return r.status, json.loads(r.read() or b"{}")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")

    def wait(self):
        for _ in range(600):
            if self.process.poll() is not None:
                raise Failure(f"the node did not start: exit {self.process.returncode}")
            try:
                if self.call("GET", "/readyz")[0] == 200:
                    return self
            except OSError:
                pass
            time.sleep(0.05)
        raise Failure("the node was not ready after 30 seconds")

    def cut(self):
        self.process.send_signal(signal.SIGKILL)
        self.process.wait()
        self.log.close()


class Failure(Exception):
    pass


def rebuild(copy, old, new):
    """What was synced, put back together."""
    def identity(path):
        return subprocess.run([str(copy.parent / "identity"), str(path)],
                              capture_output=True, text=True, check=True).stdout.strip()

    def directory(ident, into):
        into.mkdir()
        listing = copy / ident
        if not listing.exists():
            return  # Its name reached the disk; nothing it holds did.
        for line in listing.read_text().splitlines():
            kind, child, name = line.split(" ", 2)
            if kind == "d":
                directory(child, into / name)
            elif (copy / child).exists():
                shutil.copyfile(copy / child, into / name)
            else:
                (into / name).touch()

    directory(identity(old), new)


class Model:
    """What each id may hold. `sure` was acknowledged; `maybe` was sent since."""

    def __init__(self):
        self.docs = {}      # id -> list of (value or None, acknowledged at or None)
        self.counters = {}  # id -> list of (total, acknowledged at or None)
        self.indices = {}   # name -> acknowledged at

    def expect(self, history, sure_before):
        """The states allowed: the last sure one, or anything sent after it."""
        last = 0
        for i, (_, at) in enumerate(history):
            if at is not None and at < sure_before:
                last = i
        return [value for value, _ in history[last:]]


def work(node, index, model, me, stop, rng, problems):
    ids = [f"w{me}-{i}" for i in range(IDS)]
    n = 0
    while not stop.is_set():
        doc = rng.choice(ids)
        n += 1
        kind = rng.random()
        try:
            if kind < 0.45:
                value = f"{me}-{n}-{rng.random()}"
                entry = [value, None]
                model.docs.setdefault(doc, [[None, 0]]).append(entry)
                status, body = node.call("PUT", f"/{index}/_doc/{doc}",
                                         {"title": value, "pad": "x" * rng.choice([1, 500, 9000])})
            elif kind < 0.55:
                entry = [None, None]
                model.docs.setdefault(doc, [[None, 0]]).append(entry)
                # Deleting a document drops what was counted for it.
                counted = model.counters.setdefault(doc, [[0, 0]])
                zero = [0, None]
                counted.append(zero)
                status, body = node.call("DELETE", f"/{index}/_doc/{doc}")
                if status == 404:
                    # Nothing was written, so nothing was counted out either.
                    counted.remove(zero)
                    status = 200
                elif status == 200:
                    zero[1] = time.monotonic()
            else:
                counted = model.counters.setdefault(doc, [[0, 0]])
                entry = [counted[-1][0] + 1, None]
                counted.append(entry)
                status, body = node.call("POST", f"/v1/indices/{index}/_counters",
                                         {"id": doc, "ops": [{"kind": "incr", "name": "likes", "by": 1}]})
            if status not in (200, 201):
                problems.append(f"{doc}: a write was refused: {status} {body}")
                return
            entry[1] = time.monotonic()
        except (OSError, ValueError, urllib.error.URLError):
            return  # The power went. This one may or may not be there.
        except Exception as e:
            if stop.is_set() or node.process.poll() is not None:
                return
            problems.append(f"{doc}: {e!r}")
            return


def check(node, index, model, sure_before):
    """Read everything back, and settle the model on what is there."""
    problems = []
    for doc, history in model.docs.items():
        status, body = node.call("GET", f"/{index}/_doc/{doc}")
        have = body["_source"]["title"] if status == 200 else None
        allowed = model.expect(history, sure_before)
        if have not in allowed:
            problems.append(f"document {doc} is {have!r}, expected {allowed[0]!r}"
                            f" or one of {len(allowed) - 1} later writes")
        model.docs[doc] = [[have, 0]]
    for doc, history in model.counters.items():
        _, body = node.call("GET", f"/v1/indices/{index}/_counters/{doc}")
        have = (body.get("counters") or {}).get("likes", 0)
        allowed = model.expect(history, sure_before)
        if have not in allowed:
            problems.append(f"counter {doc} is {have}, expected one of {sorted(set(allowed))}")
        model.counters[doc] = [[have, 0]]
    # The index and the document store have to agree, and there is one of each.
    node.call("POST", f"/{index}/_refresh")
    _, body = node.call("POST", f"/{index}/_search",
                        {"size": 1000, "query": {"match_all": {}}})
    if "hits" not in body:
        return problems + [f"search failed: {body}"]
    found = sorted((h["_id"], h["_source"]["title"]) for h in body["hits"]["hits"])
    want = sorted((d, h[0][0]) for d, h in model.docs.items() if h[0][0] is not None)
    if found != want:
        problems.append(f"search finds {len(found)} documents and there are {len(want)}: "
                        f"{sorted(set(found) ^ set(want))[:4]}")
    for name, at in list(model.indices.items()):
        status, _ = node.call("GET", f"/{name}/_mapping")
        if at is not None and status != 200:
            problems.append(f"index {name} was created and is gone")
        if status != 200:
            del model.indices[name]
    return problems


def run(args, preload, identity, config, seed):
    name, wal, _, _, shards = config
    rng = random.Random(seed)
    top = Path(tempfile.mkdtemp(prefix="power-cut-"))
    copy = top / "synced"
    copy.mkdir()
    shutil.copy(identity, top / "identity")
    data = top / "data-0"
    data.mkdir()
    index = "things"
    model = Model()
    failed = []
    node = Node(args.binary, preload, data, copy, config).wait()
    keyword = {"type": "keyword", "stored": True, "indexed": True, "fast": True}
    status, body = node.call("PUT", f"/v1/indices/{index}", {
        "name": index, "id_field": "id", "shards": shards, "commit_interval_ms": 100,
        "fields": [dict(keyword, name="id"), dict(keyword, name="title"),
                   {"name": "pad", "type": "keyword", "stored": True, "indexed": False}],
        "counters": [{"name": "likes", "type": "i64", "default": 0}]})
    if status != 201:
        raise Failure(f"could not create the index: {status} {body}")
    try:
        for round_ in range(1, args.rounds + 1):
            stop, problems = threading.Event(), []
            writers = [threading.Thread(target=work, args=(
                node, index, model, w, stop, random.Random(rng.random()), problems))
                for w in range(WRITERS)]
            for w in writers:
                w.start()
            until = time.monotonic() + rng.uniform(0.1, 1.5)
            while time.monotonic() < until:
                time.sleep(rng.uniform(0, 0.2))
                what = rng.random()
                if what < 0.5:
                    node.call("POST", "/v1/_snapshot")
                elif what < 0.6:
                    other = f"extra-{round_}-{len(model.indices)}"
                    status, _ = node.call("PUT", f"/{other}", {"mappings": {"properties": {"a": {"type": "keyword"}}}})
                    model.indices[other] = time.monotonic() if status == 200 else None
                elif what < 0.7 and shards == 1:
                    # Rebuilds the index under every write in flight.
                    status, body = node.call("PUT", f"/{index}/_mapping", {
                        "properties": {f"added_{round_}": {"type": "keyword"}}})
                    if status != 200:
                        problems.append(f"adding a field was refused: {status} {body}")
            node.cut()
            at = time.monotonic()
            stop.set()
            for w in writers:
                w.join()
            # `interval` promises the interval, which is 200 ms, plus the time
            # the flush itself takes on a busy machine.
            sure_before = at + 1 if wal == "always" else at - 0.6

            old, data = data, top / f"data-{round_}"
            rebuild(copy, old, data)
            shutil.rmtree(old)
            for f in copy.iterdir():
                f.unlink()
            # What was rebuilt is on the disk already, by definition.
            subprocess.run([str(top / "identity"), "--seed", str(data)], check=True,
                           env=dict(os.environ, SYNCED_ROOT=str(data), SYNCED_COPY=str(copy)))
            node = Node(args.binary, preload, data, copy, config).wait()
            problems += check(node, index, model, sure_before)
            if problems:
                failed = [f"round {round_}: {p}" for p in problems]
                break
    except Failure as e:
        failed = [str(e)]
    finally:
        if node.process.poll() is None:
            node.cut()
    if failed:
        print(f"FAIL  {name} (seed {seed}); kept in {top}")
        for p in failed[:8]:
            print(f"      {p}")
    else:
        print(f"ok    {name}: {args.rounds} power cuts")
        shutil.rmtree(top)
    return not failed


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--binary", type=Path, default=ROOT / "target/release/wagond")
    p.add_argument("--rounds", type=int, default=6)
    p.add_argument("--seed", type=int, default=random.randrange(1 << 30))
    p.add_argument("--only", help="run the configurations whose name contains this")
    args = p.parse_args()
    if not sys.platform.startswith("linux"):
        sys.exit("this needs Linux: it reads /proc and preloads a library")
    with tempfile.TemporaryDirectory(prefix="power-cut-build-") as build:
        preload, identity = Path(build) / "synced.so", Path(build) / "identity"
        cc = [os.environ.get("CC", "cc"), "-O2", "-Wall"]
        subprocess.run([*cc, "-shared", "-fPIC", "-o", str(preload), str(HERE / "synced.c")],
                       check=True)
        subprocess.run([*cc, "-DMAIN", "-o", str(identity), str(HERE / "synced.c")], check=True)
        good = [run(args, preload, identity, c, args.seed) for c in CONFIGS
                if not args.only or args.only in c[0]]
    sys.exit(0 if good and all(good) else 1)


if __name__ == "__main__":
    main()
