#!/usr/bin/env python3
"""Kill the nodes of a cluster one after another, and lose nothing.

Three nodes hold three copies of every shard, and four clients write to all of
them without a pause. Each round kills one node with SIGKILL, promotes a
survivor for the shards it led, starts it again, and waits for its copies to be
what the leaders have. Then every document and counter is read back.

The node that was killed comes back believing it leads what it led, its log goes
back only as far as its last snapshot, and the survivors have gone on without
it, so each round also needs a stale leader to step down and copies to be made
again from nothing.

    cargo build --release -p wagon-server
    python3 scripts/failover.py                       # five rounds
    python3 scripts/failover.py --rounds 30 --seed 7  # longer, repeatable
    python3 scripts/failover.py --shards 1            # and add fields meanwhile

What must hold: a write that was acknowledged is there at the end of the round,
whichever nodes were lost. One that was refused, or whose connection broke, may
or may not be.
"""
import argparse
import json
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

ROOT = Path(__file__).resolve().parent.parent
NAMES = ["a", "b", "c"]
WRITERS = 4
IDS = 12  # per writer
INDEX = "things"


class Failure(Exception):
    pass


def free_ports(n):
    held = [socket.socket() for _ in range(n)]
    for s in held:
        s.bind(("127.0.0.1", 0))
    ports = [s.getsockname()[1] for s in held]
    for s in held:
        s.close()
    return ports


class Node:
    def __init__(self, args, top, name, ports):
        self.args, self.name, self.ports = args, name, ports
        self.data = top / name
        self.base = f"http://127.0.0.1:{ports[name]}"
        self.log = open(top / f"{name}.log", "ab")
        self.process = None

    def start(self):
        command = [str(self.args.binary), "--data-dir", str(self.data),
                   "--addr", f"127.0.0.1:{self.ports[self.name]}", "--node-id", self.name,
                   "--write-streams", str(self.args.streams),
                   # Small and often, so that a node that was away for a second
                   # wants log its leader no longer has.
                   "--wal-segment-bytes", "5000", "--snapshot-interval-s", "1",
                   "--shutdown-grace-ms", "0"]
        for peer, port in self.ports.items():
            if peer != self.name:
                command += ["--peer", f"{peer}=http://127.0.0.1:{port}"]
        self.process = subprocess.Popen(command, stdout=self.log, stderr=self.log)
        for _ in range(600):
            if self.process.poll() is not None:
                raise Failure(f"{self.name} did not start: exit {self.process.returncode}")
            try:
                if self.call("GET", "/readyz")[0] == 200:
                    return self
            except OSError:
                pass
            time.sleep(0.05)
        raise Failure(f"{self.name} was not ready after 30 seconds")

    def call(self, method, path, body=None, itself=False):
        """`itself`: answered from what this node holds, and not by a leader."""
        data = None if body is None else json.dumps(body).encode()
        headers = {"content-type": "application/json"}
        if itself:
            headers["x-wagon-forwarded-by"] = "failover.py"
        req = urllib.request.Request(self.base + path, data=data, method=method, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=40) as r:
                return r.status, json.loads(r.read() or b"{}")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")

    def kill(self):
        self.process.send_signal(signal.SIGKILL)
        self.process.wait()

    def up(self):
        return self.process is not None and self.process.poll() is None


class Writer(threading.Thread):
    """The only one that writes to its ids, so it knows what they may hold."""

    def __init__(self, me, nodes, rng, new_fields):
        super().__init__(daemon=True)
        self.me, self.nodes, self.rng, self.new_fields = me, nodes, rng, new_fields
        self.docs = {f"w{me}-{i}": [None] for i in range(IDS)}    # every value it may have
        self.likes = {f"c{me}-{i}": [0, 0] for i in range(IDS)}  # least and most
        self.stop, self.idle, self.acknowledged, self.refused = False, True, 0, 0
        self.pause = threading.Event()
        self.pause.set()

    def run(self):
        n = 0
        while not self.stop:
            if self.pause.is_set():
                self.idle = True
                time.sleep(0.01)
                continue
            self.idle = False
            n += 1
            node = self.rng.choice(self.nodes)
            kind = self.rng.random()
            try:
                if kind < 0.5:
                    doc = self.rng.choice(list(self.docs))
                    value = f"{self.me}-{n}" if kind < 0.42 else None
                    self.docs[doc].append(value)
                    if value is None:
                        status, body = node.call("DELETE", f"/{INDEX}/_doc/{doc}")
                        # It was not there, which is as good.
                        status = 200 if status == 404 and body.get("result") == "not_found" else status
                    else:
                        pad = "x" * self.rng.choice([1, 500, 9000])
                        source = {"title": value, "pad": pad}
                        if self.rng.random() < self.new_fields:
                            # One the index has never seen, which rebuilds it.
                            source[f"new_{self.me}_{n}"] = "x"
                        status, body = node.call("PUT", f"/{INDEX}/_doc/{doc}", source)
                    if status in (200, 201):
                        self.docs[doc] = [value]
                else:
                    doc = self.rng.choice(list(self.likes))
                    self.likes[doc][1] += 1
                    status, body = node.call("POST", f"/v1/indices/{INDEX}/_counters",
                                             {"id": doc, "ops": [{"kind": "incr", "name": "likes", "by": 1}]})
                    if status == 200:
                        self.likes[doc][0] += 1
                if status in (200, 201):
                    self.acknowledged += 1
                else:
                    self.refused += 1
            except (OSError, ValueError):
                self.refused += 1


def placement(node):
    status, body = node.call("GET", f"/v1/indices/{INDEX}")
    if status != 200:
        raise Failure(f"{node.name} cannot describe the index: {status} {body}")
    return body["schema"]["shard_nodes"], body["schema"].get("placement_version", 0)


def settled(nodes, streams):
    """Whether every copy is where its leader is.

    With nothing being written, two copies of one history at one offset are the
    same. That is not yet enough. Right after a shard changes leader both of its
    copies are at the start of a history that neither has been sent, and agree.
    """
    placements = {json.dumps(placement(n)) for n in nodes}
    if len(placements) != 1:
        return "the nodes go by different placements"
    if len({json.dumps(n.call("GET", f"/{INDEX}/_mapping")[1]) for n in nodes}) != 1:
        return "the nodes have different fields"
    shards, version = json.loads(placements.pop())
    for stream in ["wal"] if streams == 1 else [f"wal#{i}" for i in range(streams)]:
        at = {}
        for node in nodes:
            for leader in NAMES:
                if leader == node.name:
                    continue
                status, body = node.call("POST", f"/_internal/{INDEX}/_replicate", {
                    "from_node": leader, "stream": stream, "events": [],
                    "placement": {"version": version, "nodes": shards}})
                if status != 200:
                    return f"{node.name} does not say where it is: {status} {body}"
                for shard, copy in body["shards"].items():
                    at.setdefault(shard, []).append((copy["next"], json.dumps(copy["lineage"])))
        for shard, copies in at.items():
            if len(copies) != 2 or copies[0] != copies[1]:
                return f"the copies of shard {shard} differ on {stream}: {copies}"
        if len(at) != len(shards):
            return f"only shards {sorted(at)} have copies on {stream}"
    # Over every shard, led here or copied, so it is the same on all of them
    # once each copy has all that its leader wrote.
    ends = [n.call("GET", f"/v1/indices/{INDEX}")[1]["stats"]["last_offset"] for n in nodes]
    if len(set(ends)) != 1:
        return f"the copies are behind their leaders: {dict(zip(NAMES, ends))}"
    return None


def check(node, writers, holds_all=True):
    """What a client is told at this node, and what the node's own copies hold.

    The second only of a node that has a copy of every shard.
    """
    problems = []
    for itself in (False, True) if holds_all else (False,):
        where = f"{node.name}'s own copy" if itself else node.name
        for w in writers:
            for doc, allowed in w.docs.items():
                status, body = node.call("GET", f"/{INDEX}/_doc/{doc}", itself=itself)
                have = body["_source"]["title"] if status == 200 else None
                if status not in (200, 404) or have not in allowed:
                    problems.append(f"{doc} is {have!r} ({status}) at {where}, expected {allowed[0]!r}"
                                    f" or one of {len(allowed) - 1} unacknowledged writes")
                w.docs[doc] = [have]
            for doc, (least, most) in w.likes.items():
                _, body = node.call("GET", f"/v1/indices/{INDEX}/_counters/{doc}", itself=itself)
                have = (body.get("counters") or {}).get("likes", 0)
                if not least <= have <= most:
                    problems.append(f"counter {doc} is {have} at {where}, expected {least} to {most}")
                w.likes[doc] = [have, have]
    want = sorted((d, v[0]) for w in writers for d, v in w.docs.items() if v[0] is not None)
    node.call("POST", f"/{INDEX}/_refresh")
    everything = {"size": 1000, "query": {"match_all": {}}}
    _, body = node.call("POST", f"/{INDEX}/_search", everything)
    if "hits" not in body:
        return problems + [f"search failed: {body}"]
    found = sorted((h["_id"], h["_source"]["title"]) for h in body["hits"]["hits"])
    if found != want:
        problems.append(f"a search at {node.name} finds {len(found)} documents and there are {len(want)}: "
                        f"{sorted(set(found) ^ set(want))[:4]}")
    if not holds_all:
        return problems
    # The index of a copy is not the store its documents are read from by id.
    # One shard at a time, because a node asks the others for the rest.
    for doc in {d for w in writers for d in w.docs}:
        _, body = node.call("POST", f"/{INDEX}/_search?routing={doc}", everything, itself=True)
        found = [(h["_id"], h["_source"]["title"]) for h in body["hits"]["hits"]]
        if len(set(found)) != len(found) or not set(found) <= set(want) or doc in dict(want) and doc not in dict(found):
            problems.append(f"a search of {node.name}'s own copy, in the shard of {doc}, finds "
                            f"{sorted(set(found) - set(want))[:4]} and {len(found)} documents")
    return problems


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--binary", type=Path, default=ROOT / "target/release/wagond")
    p.add_argument("--rounds", type=int, default=5)
    p.add_argument("--streams", type=int, default=1, help="write streams per index")
    p.add_argument("--shards", type=int, default=3,
                   help="with one, documents also add fields to the index as they go")
    p.add_argument("--new-fields", type=float, default=0.03,
                   help="how many of those documents have one, from 0 to 1")
    p.add_argument("--seed", type=int, default=random.randrange(1 << 30))
    args = p.parse_args()
    rng = random.Random(args.seed)
    top = Path(tempfile.mkdtemp(prefix="failover-"))
    ports = dict(zip(NAMES, free_ports(len(NAMES))))
    nodes = [Node(args, top, name, ports) for name in NAMES]
    writers, problems, round_ = [], [], 0
    try:
        for node in nodes:
            node.start()
        keyword = {"type": "keyword", "stored": True, "indexed": True, "fast": True}
        status, body = nodes[0].call("PUT", f"/v1/indices/{INDEX}", {
            "name": INDEX, "id_field": "id", "shards": args.shards, "commit_interval_ms": 100,
            "shard_nodes": [NAMES[i % 3:] + NAMES[:i % 3] for i in range(args.shards)],
            "fields": [dict(keyword, name="id"), dict(keyword, name="title"),
                       {"name": "pad", "type": "keyword", "stored": True, "indexed": False}],
            "counters": [{"name": "likes", "type": "i64", "default": 0}]})
        if status != 201:
            raise Failure(f"could not create the index: {status} {body}")
        writers = [Writer(i, nodes, random.Random(rng.random()), args.new_fields if args.shards == 1 else 0) for i in range(WRITERS)]
        for w in writers:
            w.start()
        for round_ in range(1, args.rounds + 1):
            for w in writers:
                w.pause.clear()
            time.sleep(rng.uniform(0.3, 1.5))
            victim = rng.choice(nodes)
            victim.kill()
            time.sleep(rng.uniform(0, 1))
            heir = rng.choice([n for n in nodes if n is not victim])
            shards, _ = placement(heir)
            for shard, copies in enumerate(shards):
                if copies[0] != victim.name:
                    continue
                status, body = heir.call("POST", "/v1/_cluster/promote", {"index": INDEX, "shard": shard})
                if status != 200 or len(body["promoted"]) != 1:
                    raise Failure(f"{heir.name} could not take over shard {shard}: {status} {body}")
            time.sleep(rng.uniform(0, 2.5))
            victim.start()
            time.sleep(rng.uniform(0, 1.5))
            for w in writers:
                w.pause.set()
            until = time.monotonic() + 60
            while not all(w.idle for w in writers):
                time.sleep(0.01)
            while (why := settled(nodes, args.streams)) is not None:
                if time.monotonic() > until:
                    raise Failure(f"a minute after {victim.name} came back, {why}")
                time.sleep(0.1)
            for node in nodes:
                problems += check(node, writers)
            if problems:
                break
    except Failure as e:
        problems.append(str(e))
    finally:
        for w in writers:
            w.stop = True
        for node in nodes:
            if node.up():
                node.kill()
    wrote, refused = sum(w.acknowledged for w in writers), sum(w.refused for w in writers)
    if problems:
        print(f"FAIL  round {round_} (seed {args.seed}); logs and data kept in {top}")
        for problem in problems[:10]:
            print(f"      {problem}")
        sys.exit(1)
    print(f"ok    {args.rounds} nodes killed, {wrote} writes acknowledged and all there, {refused} refused")
    shutil.rmtree(top)


if __name__ == "__main__":
    main()
