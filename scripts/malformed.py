#!/usr/bin/env python3
"""Send a server requests that are almost right, and have it survive them all.

Each request starts as one that works and has a few of its parts replaced,
removed, renamed or repeated, or is cut short. What it is answered does not
matter as long as it is an answer: a 5xx, a connection closed without one, a
panic in the log, or a server that is gone is a bug here and not in the request.

One in four goes over the socket transport, where some have their frame spoiled
as well. docs/socket-protocol.md says what a frame is.

    cargo build -p wagon-server        # a debug build also checks arithmetic
    python3 scripts/malformed.py                        # 30 seconds
    python3 scripts/malformed.py --seconds 600 --seed 7
"""
import argparse
import copy
import http.client
import json
import random
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from failover import ROOT, free_ports

FIELDS = {"mappings": {"properties": {
    "title": {"type": "text"}, "tag": {"type": "keyword"}, "n": {"type": "long"}, "f": {"type": "double"},
    "b": {"type": "boolean"}, "d": {"type": "date"}, "v": {"type": "dense_vector", "dims": 3},
    "o": {"properties": {"x": {"type": "keyword"}, "y": {"type": "integer"}}},
    "nn": {"type": "nested", "properties": {"a": {"type": "keyword"}, "z": {"type": "integer"}}}}},
    "settings": {"number_of_shards": 1}}
NATIVE_INDEX = {
    "name": "y1", "id_field": "id", "shards": 2, "commit_interval_ms": 100, "routing_field": "r",
    "fields": [{"name": "id", "type": "keyword", "stored": True, "indexed": True, "fast": True},
               {"name": "r", "type": "keyword", "indexed": True}, {"name": "w", "type": "dense_vector", "dims": 4}],
    "counters": [{"name": "likes", "type": "i64", "default": 0}]}
QUERIES = [
    {"match_all": {}},
    {"match": {"title": {"query": "red fox", "operator": "and", "fuzziness": "AUTO", "minimum_should_match": "75%"}}},
    {"match_phrase": {"title": {"query": "red fox", "slop": 2}}},
    {"term": {"tag": "a"}}, {"terms": {"n": [1, 2, 3]}}, {"range": {"n": {"gte": 1, "lt": 20}}},
    {"range": {"d": {"gte": "2024-01-01||+1d/d", "lte": "now"}}},
    {"range": {"b": {"gte": False, "lt": True}}},
    {"prefix": {"tag": "a"}}, {"wildcard": {"tag": "a*"}}, {"regexp": {"tag": "[ab]+"}},
    {"fuzzy": {"title": {"value": "rad", "fuzziness": 1}}}, {"exists": {"field": "n"}}, {"ids": {"values": ["1", "2"]}},
    {"bool": {"must": [{"match": {"title": "fox"}}], "filter": [{"term": {"b": True}}],
              "should": [{"term": {"tag": "b"}}], "must_not": [{"term": {"n": 3}}], "minimum_should_match": 1}},
    {"multi_match": {"query": "red", "fields": ["title^2", "tag"], "type": "best_fields", "tie_breaker": 0.3}},
    {"function_score": {"query": {"match_all": {}}, "score_mode": "sum", "boost_mode": "multiply", "functions": [
        {"field_value_factor": {"field": "n", "factor": 1.2, "modifier": "log1p", "missing": 1}},
        {"gauss": {"n": {"origin": 5, "scale": 3, "decay": 0.5}}}]}},
    {"nested": {"path": "nn", "query": {"term": {"nn.a": "k"}}}},
    {"constant_score": {"filter": {"term": {"tag": "a"}}, "boost": 2}},
    {"dis_max": {"queries": [{"term": {"tag": "a"}}, {"term": {"tag": "b"}}]}},
    {"script_score": {"query": {"match_all": {}},
                      "script": {"source": "_score * doc['n'].value + params.k", "params": {"k": 2}}}}]
AGGREGATIONS = [
    {"terms": {"field": "tag", "size": 5, "order": {"_count": "desc"}}, "aggs": {"m": {"avg": {"field": "n"}}}},
    {"histogram": {"field": "n", "interval": 5, "min_doc_count": 0, "extended_bounds": {"min": 0, "max": 50}}},
    {"date_histogram": {"field": "d", "calendar_interval": "day", "time_zone": "+05:30", "offset": "1h"}},
    {"date_histogram": {"field": "d", "fixed_interval": "12h"}},
    {"range": {"field": "n", "ranges": [{"to": 5}, {"from": 5, "to": 10}]}},
    {"stats": {"field": "n"}}, {"percentiles": {"field": "n", "percents": [1, 50, 99]}},
    {"cardinality": {"field": "tag", "precision_threshold": 100}}, {"top_hits": {"size": 2, "from": 1}},
    {"filters": {"filters": {"x": {"term": {"tag": "a"}}}}},
    {"composite": {"size": 3, "sources": [{"t": {"terms": {"field": "tag"}}}]}},
    {"nested": {"path": "nn"}, "aggs": {"z": {"max": {"field": "nn.z"}}}}]
NATIVE_QUERIES = [
    {"type": "match", "field": "title", "query": "red"}, {"type": "term", "field": "tag", "value": "a"},
    {"type": "range", "field": "n", "gte": 1, "lt": 9}, {"type": "knn", "field": "v", "vector": [1, 2, 3], "k": 3},
    {"type": "bool", "must": [{"type": "match_all"}], "filter": [{"type": "terms", "field": "tag", "values": ["a"]}]},
    {"type": "function_score", "query": {"type": "match_all"}, "expr": "_score * n + ln(1+f)"}]
NATIVE_AGGREGATIONS = [
    {"type": "terms", "field": "tag", "size": 3}, {"type": "histogram", "field": "n", "interval": 4},
    {"type": "stats", "field": "n"}, {"type": "date_histogram", "field": "d", "interval": "day"}]
ODD = [None, -1, 0, 1, 2**31, 2**53, 2**63, 2**64, -2**63, 1e308, -1e308, 1e-320, 0.5, True, "", " ", "\u0000", "é",
       "😀" * 3, "a" * 5000, "*", "[", "(", "\\", "NaN", "now", "now-1000000000y", "2024-13-45", "9999999999999-01-01",
       "1e400", "-0", "100%", "-200%", "3<90%", "+99:99", [], {}, [[]], [None], {"": 1}, "_id", "_score", "title", "nope"]
ODD_PARAMETERS = ["size=-1", "from=99999999999999999999", "routing=", "refresh=maybe", "version=-1", "timeout=1x",
                  "q=(", "scroll=99999999999d", "if_seq_no=-1&if_primary_term=0"]


def document(i):
    return {"title": f"red fox {i} jumps", "tag": "abc"[i % 3], "n": i, "f": i / 3, "b": i % 2 == 0,
            "d": f"2024-01-{i % 28 + 1:02}T00:00:00Z", "o": {"x": "q", "y": i}, "nn": [{"a": "k", "z": i}]}


def a_request(rng):
    """One that works: how often it is picked, method, path and body. Lines are a list."""
    one = rng.randrange(40)
    search = {"query": rng.choice(QUERIES), "size": 10, "from": 0}
    for key, value in [("aggs", {"a": rng.choice(AGGREGATIONS)}), ("highlight", {"fields": {"title": {}}}),
                       ("sort", [{rng.choice(["n", "d", "tag", "_score"]): {"order": "desc", "missing": "_last"}}]),
                       ("collapse", {"field": "tag"}), ("search_after", [5]), ("_source", {"includes": ["o.*"]})]:
        if rng.random() < 0.2:
            search[key] = value
    native = {"query": rng.choice(NATIVE_QUERIES), "size": 5, "aggs": {"a": rng.choice(NATIVE_AGGREGATIONS)},
              "sort": [{"field": rng.choice(["n", "d", "tag", "_score", "_expr"]), "order": "asc", "expr": "n*2"}]}
    action = {rng.choice(["index", "create", "delete", "update"]): {"_index": "t", "_id": str(one), "routing": "x"}}
    kinds = [
        (40, "POST", "/t/_search", search), (20, "POST", "/v1/indices/t/_search", native),
        (12, "PUT", f"/t/_doc/{one}", document(one)), (8, "POST", "/_bulk", [action, document(one)] * 2),
        (5, "POST", "/_msearch", [{"index": "t"}, {"query": rng.choice(QUERIES)}] * 2),
        (4, "POST", f"/t/_update/{one}", {"doc": {"n": 1, "o": {"x": "w"}}, "doc_as_upsert": True}),
        (4, "POST", f"/t/_update/{one}", {"script": {"source": "ctx._source.n += params.c", "params": {"c": 4}}}),
        (3, "POST", "/t/_count", {"query": rng.choice(QUERIES)}), (2, "POST", "/t/_search?scroll=1m", {"size": 2}),
        (2, "POST", "/_mget", {"docs": [{"_index": "t", "_id": "1", "_source": ["n"]}]}),
        (1, "POST", "/t/_delete_by_query", {"query": {"term": {"n": 77}}}),
        (3, "POST", "/v1/indices/t/_counters", {"id": "3", "ops": [{"kind": "incr", "name": "likes", "by": 1}]}),
        (2, "POST", "/v1/indices/t/_analyze", {"field": "title", "text": "héllo wörld"}),
        (2, "POST", "/v1/indices/t/_suggest", {"field": "title", "text": "re", "size": 3}),
        (2, "POST", "/v1/indices/t/_explain", {"id": "1", "query": rng.choice(NATIVE_QUERIES)}),
        (2, "PUT", f"/x{one % 4}", FIELDS), (2, "DELETE", f"/x{one % 4}", None),
        (2, "PUT", f"/v1/indices/y{one % 4}", NATIVE_INDEX), (2, "DELETE", f"/v1/indices/y{one % 4}", None),
        (2, "PUT", "/t/_mapping", {"properties": {f"k{one % 6}": {"type": "keyword"}}}),
        (1, "PUT", "/t/_settings", {"index": {"refresh_interval": "1s", "number_of_replicas": 1}}),
        (2, "PUT", "/_component_template/c", {"template": FIELDS}),
        (2, "PUT", "/_index_template/z", {"index_patterns": ["zz*"], "composed_of": ["c"], "template": FIELDS}),
        (1, "PUT", f"/zz{one % 4}/_doc/1", document(one)), (1, "DELETE", f"/zz{one % 4}", None),
        (1, "POST", "/_aliases", {"actions": [{"add": {"index": "t", "alias": "al"}}]}),
        (1, "POST", "/_reindex", {"source": {"index": "t"}, "dest": {"index": "x1"}}),
        (1, "POST", "/t/_rollover", {"conditions": {"max_docs": 1000000, "max_age": "7d"}}),
        (1, "PUT", "/v1/q/q", {"index": "t", "query": {"query": rng.choice(NATIVE_QUERIES)}, "params": {"a": 1}}),
        (1, "GET", "/v1/q/q?a=3", None)]
    return copy.deepcopy(rng.choices(kinds, [k[0] for k in kinds])[0][1:])


def spoil(rng, value):
    """Change one thing somewhere in `value`."""
    luck = rng.random()
    if isinstance(value, dict) and value and luck < 0.85:
        key = rng.choice(list(value))
        if luck < 0.06:
            value.pop(key)
        elif luck < 0.12:
            value[rng.choice(["", "field", "query", "_name", "boost", "size", "zzz"])] = rng.choice(ODD)
        elif luck < 0.17:
            value[rng.choice(["n", "d", "title", "", "nope"])] = value.pop(key)
        else:
            value[key] = spoil(rng, value[key])
        return value
    if isinstance(value, list) and value and luck < 0.85:
        if luck < 0.1:
            return value * rng.choice([0, 2, 50])
        at = rng.randrange(len(value))
        value[at] = spoil(rng, value[at])
        return value
    return copy.deepcopy(rng.choice(ODD))


def a_frame(rng, method, path, body):
    """The request as the socket transport has it, and whether it is a good one."""
    def text(s):
        return struct.pack(">H", len(s)) + s

    body = (body or "").encode()
    parts = [b"\x01\x00", struct.pack(">Q", 7), text(method.encode()), text(path.encode("utf8", "replace")),
             struct.pack(">H", 1), text(b"content-type"), text(b"application/json"), struct.pack(">I", len(body)), body]
    if rng.random() < 0.7:
        payload = b"".join(parts)
        return struct.pack(">I", len(payload)) + payload, True
    at = rng.randrange(len(parts))
    odd = bytes(rng.randrange(256) for _ in range(rng.choice([1, 2, 4, 9])))
    parts[at] = rng.choice([b"", odd, parts[at] + odd, odd + parts[at], parts[at][:-1], b"\xff" * len(parts[at])])
    payload = b"".join(parts)
    length = rng.choice([len(payload)] * 3 + [0, 1, len(payload) - 1, len(payload) + 9, 2**26, 2**26 + 1, 2**32 - 1])
    return struct.pack(">I", max(length, 0)) + payload, False


def frames(data):
    """The kind, id, status and body of each frame in `data`, all of which are whole."""
    while data:
        size, _, kind, one, status, headers = struct.unpack_from(">IBBQHH", data)
        at = 18
        for _ in range(headers * 2):
            at += 2 + struct.unpack_from(">H", data, at)[0]
        length, = struct.unpack_from(">I", data, at)
        if at + 4 + length != size + 4 or len(data) < size + 4:
            raise ValueError(f"a frame of {size} bytes has {length} from {at + 4} on")
        yield kind, one, status, data[at + 4:at + 4 + length]
        data = data[size + 4:]


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--binary", type=Path, default=ROOT / "target/debug/wagond")
    p.add_argument("--seconds", type=int, default=30)
    p.add_argument("--seed", type=int, default=random.randrange(1 << 30))
    args = p.parse_args()
    rng = random.Random(args.seed)
    top = Path(tempfile.mkdtemp(prefix="malformed-"))
    port, framed = free_ports(2)
    log = open(top / "log", "wb")
    server = subprocess.Popen([str(args.binary), "--data-dir", str(top / "data"), "--addr", f"127.0.0.1:{port}",
                               "--socket-addr", f"127.0.0.1:{framed}"],
                              stdout=log, stderr=log)

    def call(method, path, body=None):
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        try:
            connection.request(method, path, body, {"content-type": "application/json"})
            answer = connection.getresponse()
            return answer.status, answer.read().decode("utf8", "replace")
        finally:
            connection.close()

    def send(frame, good):
        with socket.create_connection(("127.0.0.1", framed), timeout=30) as connection:
            connection.sendall(frame)
            connection.shutdown(socket.SHUT_WR)
            data = b"".join(iter(lambda: connection.recv(1 << 16), b""))
        answers = list(frames(data))
        if good and [a[:2] for a in answers] != [(1, 7)]:
            raise ValueError(f"a good frame got {answers}")
        return max((a[2] for a in answers), default=400), str(answers)

    def fill():
        call("PUT", "/t", json.dumps(FIELDS))
        for i in range(30):
            call("PUT", f"/t/_doc/{i}", json.dumps(document(i)))
        call("POST", "/t/_refresh")

    problems, sent = {}, 0
    try:
        for _ in range(300):
            try:
                call("GET", "/readyz")
                break
            except OSError:
                time.sleep(0.1)
        until, refill = time.monotonic() + args.seconds, 0
        while time.monotonic() < until and server.poll() is None:
            if sent >= refill:
                fill()  # what the requests deleted
                refill = sent + 1000
            method, path, body = a_request(rng)
            for _ in range(rng.choice([0, 1, 1, 1, 2, 3])):
                body = spoil(rng, body)
            if isinstance(body, list):
                text = "".join(json.dumps(line) + "\n" for line in body)
            else:
                text = None if body is None else json.dumps(body)
            if text and rng.random() < 0.03:
                text = text[:rng.randrange(len(text))]
            if rng.random() < 0.03:
                path += ("&" if "?" in path else "?") + rng.choice(ODD_PARAMETERS)
            sent += 1
            try:
                if rng.random() < 0.25:
                    status, answer = send(*a_frame(rng, method, path, text))
                else:
                    status, answer = call(method, path, text)
            except (OSError, ValueError, struct.error, http.client.HTTPException) as e:
                status, answer = "no answer", repr(e)
            if status == "no answer" or status >= 500:
                kind = f"{status} " + re.sub(r"\d+", "#", answer)[:120]
                problems.setdefault(kind, f"{method} {path} {str(text)[:600]}\n        {status}: {answer[:400]}")
        if server.poll() is not None:
            problems["gone"] = f"the server stopped with exit code {server.returncode}"
    finally:
        server.kill()
        server.wait()
    text = (top / "log").read_text(errors="replace")
    for panic in sorted(set(re.findall(r"panicked at [^\n]*\n[^\n]*", text))):
        problems[panic] = panic
    if problems:
        print(f"FAIL  {len(problems)} kinds of trouble in {sent} requests (seed {args.seed}); log kept in {top}")
        for problem in problems.values():
            print(f"      {problem}")
        sys.exit(1)
    print(f"ok    {sent} requests and an answer to each")
    shutil.rmtree(top)


if __name__ == "__main__":
    main()
