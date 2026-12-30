#!/usr/bin/env python3
"""Move shards between nodes while they are written to, and lose nothing.

Three nodes share an index and four clients write to all of them without a
pause. Each round moves a few shards to another node. Some moves are asked for
two at a time, and some have a node killed under them with SIGKILL: the one that
drives the move, the one it is from, the one it is to, or none of these. The node
is started again and has to find out what became of the move. Then every document
and counter is read back from every node.

    cargo build --release -p wagon-server
    python3 scripts/move_shards.py                       # five rounds
    python3 scripts/move_shards.py --rounds 30 --seed 7  # longer, repeatable
    python3 scripts/move_shards.py --copies 2            # with a replica of each

What must hold: a write that was acknowledged is there at the end of the round,
and once. One that was refused, which is what a move does to them while it
copies, or whose connection broke, may or may not be.
"""
import argparse
import json
import random
import shutil
import sys
import tempfile
import threading
import time
from pathlib import Path

from failover import INDEX, NAMES, ROOT, WRITERS, Failure, Node, Writer, check, free_ports


def placement(node):
    """The nodes of every shard, the one that leads it first."""
    status, rows = node.call("GET", "/_cat/shards?format=json")
    if status != 200:
        raise Failure(f"{node.name} does not list its shards: {status} {rows}")
    shards = {}
    for row in rows:
        shards.setdefault(int(row["shard"]), []).append((row["prirep"] != "p", row["node"]))
    return [[name for _, name in sorted(shards[i])] for i in sorted(shards)]


def agreed(nodes):
    """The placement, once every node goes by the same one."""
    until = time.monotonic() + 60
    while True:
        seen = {json.dumps(placement(n)) for n in nodes}
        if len(seen) == 1:
            return json.loads(seen.pop())
        if time.monotonic() > until:
            raise Failure(f"after a minute the nodes go by different placements: {sorted(seen)}")
        time.sleep(0.1)


def answers(node, writers):
    """Everything there is to read, as this node has it."""
    got = {}
    for w in writers:
        for doc in w.docs:
            status, body = node.call("GET", f"/{INDEX}/_doc/{doc}")
            got[doc] = body["_source"]["title"] if status == 200 else status
        for doc in w.likes:
            got[doc] = node.call("GET", f"/v1/indices/{INDEX}/_counters/{doc}")[1].get("counters")
    node.call("POST", f"/{INDEX}/_refresh")
    _, body = node.call("POST", f"/{INDEX}/_search", {"size": 1000, "query": {"match_all": {}}})
    got["search"] = sorted((h["_id"], h.get("_source", {}).get("title")) for h in body["hits"]["hits"])
    return got


def settle(nodes, writers):
    """Wait until every node answers alike.

    A copy that was away is behind for a moment after it is back, and a node
    reads from the copy it has.
    """
    until = time.monotonic() + 30
    while True:
        seen = [answers(n, writers) for n in nodes]
        differ = {k: [s[k] for s in seen] for k in seen[0] if any(s[k] != seen[0][k] for s in seen)}
        if not differ:
            return
        if time.monotonic() > until:
            raise Failure(f"after 30 seconds the nodes differ on {str(differ)[:800]}")
        time.sleep(0.3)


def move(node, shard, source, target):
    return node.call("POST", f"/v1/indices/{INDEX}/_schema",
                     {"op": "relocate", "shard": shard, "from": source, "to": target})


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--binary", type=Path, default=ROOT / "target/release/wagond")
    p.add_argument("--rounds", type=int, default=5)
    p.add_argument("--shards", type=int, default=6)
    p.add_argument("--copies", type=int, default=1, choices=[1, 2])
    p.add_argument("--seed", type=int, default=random.randrange(1 << 30))
    args = p.parse_args()
    args.streams = 1  # a move refuses an index with more
    rng = random.Random(args.seed)
    top = Path(tempfile.mkdtemp(prefix="move-shards-"))
    ports = dict(zip(NAMES, free_ports(len(NAMES))))
    nodes = [Node(args, top, name, ports) for name in NAMES]
    writers, problems, round_, moved, turned_down = [], [], 0, 0, 0
    try:
        for node in nodes:
            node.start()
        keyword = {"type": "keyword", "stored": True, "indexed": True, "fast": True}
        status, body = nodes[0].call("PUT", f"/v1/indices/{INDEX}", {
            "name": INDEX, "id_field": "id", "shards": args.shards, "commit_interval_ms": 100,
            "shard_nodes": [(NAMES * 2)[i % 3:][:args.copies] for i in range(args.shards)],
            "fields": [dict(keyword, name="id"), dict(keyword, name="title"),
                       {"name": "pad", "type": "keyword", "stored": True, "indexed": False}],
            "counters": [{"name": "likes", "type": "i64", "default": 0}]})
        if status != 201:
            raise Failure(f"could not create the index: {status} {body}")
        writers = [Writer(i, nodes, random.Random(rng.random()), False) for i in range(WRITERS)]
        for w in writers:
            w.start()
        for round_ in range(1, args.rounds + 1):
            for w in writers:
                w.pause.clear()
            for _ in range(rng.randint(1, 3)):
                time.sleep(rng.uniform(0.1, 0.6))
                shards = agreed(nodes)
                # Every node keeps a shard: one that held none would have no
                # index, and could not be asked for a document in it.
                leads = [c[0] for c in shards]
                movable = [i for i, c in enumerate(shards) if sum(c[0] in o for o in shards) > 1]
                picks = rng.sample(movable, min(len(movable), 1 + (rng.random() < 0.4)))
                if len({leads[i] for i in picks}) == 1 and leads.count(leads[picks[0]]) <= len(picks):
                    picks = picks[:1]
                results = []

                def one(shard, target, through):
                    try:
                        results.append((shard, target, *move(through, shard, leads[shard], target)))
                    except (OSError, ValueError) as e:
                        results.append((shard, target, 0, str(e)))

                victim = rng.choice(nodes) if rng.random() < 0.4 else None

                threads = [threading.Thread(target=one, args=(
                    i, rng.choice([n for n in NAMES if n not in shards[i]]), rng.choice(nodes))) for i in picks]
                for t in threads:
                    t.start()
                if victim:
                    time.sleep(rng.uniform(0, 0.3))
                    victim.kill()
                    time.sleep(rng.uniform(0, 0.5))
                    victim.start()
                for t in threads:
                    t.join()
                for shard, target, status, body in results:
                    if status == 200:
                        moved += 1
                        if body["not_told"] and not victim:
                            raise Failure(f"moving shard {shard} to {target} left nodes untold: {body}")
                    elif victim or len(picks) > 1:
                        turned_down += 1
                    else:
                        raise Failure(f"could not move shard {shard} to {target}: {status} {body}")
            time.sleep(rng.uniform(0, 0.5))
            if rng.random() < 0.7:
                victim = rng.choice(nodes)
                victim.kill()
                victim.start()
                time.sleep(rng.uniform(0, 0.5))
            for w in writers:
                w.pause.set()
            while not all(w.idle for w in writers):
                time.sleep(0.01)
            agreed(nodes)
            settle(nodes, writers)
            for node in nodes:
                problems += check(node, writers, holds_all=False)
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
    print(f"ok    {moved} shards moved and {turned_down} given up, "
          f"{wrote} writes acknowledged and all there, {refused} refused")
    shutil.rmtree(top)


if __name__ == "__main__":
    main()
