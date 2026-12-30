#!/usr/bin/env python3
"""Ask Wagon and a real OpenSearch the same questions and compare the answers.

Both are given the same documents and then the same searches, put together at
random from the queries, sorts and aggregations Wagon says it supports. An
answer that differs is a failure. A search that Wagon refuses with an error is
not: it is counted, and what it said is listed with `--refused`.

    docker run -d -p 9200:9200 -e discovery.type=single-node \\
      -e DISABLE_INSTALL_DEMO_CONFIG=true -e DISABLE_SECURITY_PLUGIN=true \\
      -e cluster.routing.allocation.disk.threshold_enabled=false \\
      opensearchproject/opensearch:2.17.1
    python3 scripts/compare-opensearch.py --searches 3000 --seed 1

It makes and deletes an index called `compare` on both.
"""
import argparse
import calendar
import collections
import json
import random
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

from failover import ROOT, free_ports

INDEX = "compare"
WORDS = ("red fox jumps over the lazy dog and runs from a quick brown bear in winter snow while "
         "children's boats sail west to open seas running café naïve e-mail 2024 v2.0").split()
BEGINNINGS = sorted({w[:2] for w in WORDS if w[:2].isalpha()})
TAGS = ["a", "b", "ab", "abc", "B", "red", "red-fox", "x y"]
MAPPING = {"settings": {"number_of_shards": 1, "number_of_replicas": 0, "analysis": {"analyzer": {
    # Wagon's own `english` keeps stop words, and says so when asked for it.
    "en": {"type": "english", "stopwords": "_english_"}}}}, "mappings": {"properties": {
    "title": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
    "body": {"type": "text", "analyzer": "en"},
    "tag": {"type": "keyword"}, "tags": {"type": "keyword"}, "n": {"type": "long"}, "i": {"type": "integer"},
    "f": {"type": "double"}, "b": {"type": "boolean"}, "d": {"type": "date"},
    "o": {"properties": {"x": {"type": "keyword"}, "y": {"type": "integer"}}}}}}


def documents(rng, count):
    out = []
    for i in range(count):
        doc = {"title": " ".join(rng.choices(WORDS, k=rng.randint(1, 12))),
               "body": "fox " + " ".join(rng.choices(WORDS, k=rng.randint(1, 30))),
               "tag": rng.choice(TAGS), "tags": rng.sample(TAGS, rng.randint(1, 3)),
               "n": rng.randint(-20, 60), "i": i, "f": round(rng.uniform(-3, 9), 2), "b": rng.random() < 0.5,
               "d": time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(1.68e9 + rng.randint(0, 4 * 10**7))) + "Z",
               "o.x": rng.choice("pqr"), "o.y": rng.randint(0, 9)}
        for field in ["n", "f", "d"]:
            if rng.random() < 0.08:
                del doc[field]
        out.append(doc)
    return out


def text(rng, most=3):
    return " ".join(rng.choices(WORDS, k=rng.randint(1, most)))


def bounds(rng, low, high, make=lambda v: v):
    a, b = sorted(rng.uniform(low, high) for _ in range(2))
    out = {}
    if rng.random() < 0.8:
        out[rng.choice(["gt", "gte"])] = make(a)
    if rng.random() < 0.8 or not out:
        out[rng.choice(["lt", "lte"])] = make(b)
    return out


def a_date(rng):
    def make(at):
        moment = time.gmtime(at)
        form = rng.choice(["%Y-%m-%d", "%Y-%m-%dT%H:%M:%SZ", "%Y-%m", "%Y", "ms", "%Y-%m-%d||/M", "%Y-%m-%d||+1M-3d"])
        return int(at) * 1000 if form == "ms" else time.strftime(form, moment)
    return make


def a_query(rng, depth=2):
    kinds = {
        "match_all": lambda: {},
        "match": lambda: {rng.choice(["title", "body"]): rng.choice([
            text(rng), {"query": text(rng), "operator": rng.choice(["and", "or"])},
            {"query": text(rng, 5), "minimum_should_match": rng.choice([1, 2, "50%", "-1", "-25%", "2<75%"])},
            {"query": text(rng, 1), "fuzziness": rng.choice(["AUTO", 0, 1, 2])},
            {"query": text(rng), "boost": 2.5}])},
        "match_phrase": lambda: {rng.choice(["title", "body"]): rng.choice([
            text(rng), {"query": text(rng), "slop": rng.randint(0, 3)}])},
        "match_phrase_prefix": lambda: {"title": text(rng, 2) + " " + rng.choice(BEGINNINGS)},
        "match_bool_prefix": lambda: {"title": text(rng, 2) + " " + rng.choice(BEGINNINGS)},
        "multi_match": lambda: {"query": text(rng), "fields": rng.sample(["title^3", "body", "tag"], 2),
                                "type": rng.choice(["best_fields", "most_fields", "cross_fields", "phrase"]),
                                **({"tie_breaker": 0.3} if rng.random() < 0.3 else {})},
        "term": lambda: rng.choice([
            {"tag": rng.choice(TAGS)}, {"tags": rng.choice(TAGS)}, {"n": rng.randint(-20, 60)}, {"b": rng.random() < 0.5},
            {"title": rng.choice(WORDS)}, {"o.x": "p"}, {"tag": {"value": rng.choice(TAGS), "boost": 2}},
            {"b": "true"}, {"n": str(rng.randint(-20, 60))}, {"f": 1.5}]),
        "terms": lambda: rng.choice([{"tag": rng.sample(TAGS, 3)}, {"tags": rng.sample(TAGS, 2)},
                                     {"n": [1, 2, 3, "4", 50]}, {"tag": []}, {"o.y": [1, 2]}]),
        "range": lambda: rng.choice([
            {"n": bounds(rng, -20, 60, round)}, {"f": bounds(rng, -3, 9)}, {"i": bounds(rng, -5, 400, round)},
            {"n": bounds(rng, -20, 60)}, {"tag": bounds(rng, 0, 8, lambda v: sorted(TAGS)[round(v) % len(TAGS)])},
            {"d": bounds(rng, 1.68e9, 1.72e9, a_date(rng))}, {"d": bounds(rng, 1.68e9, 1.72e9, a_date(rng))},
            {"b": bounds(rng, 0, 1, lambda v: v > 0.5)}]),
        "prefix": lambda: rng.choice([{"tag": rng.choice(["a", "r", "red", ""])}, {"title": "r"}]),
        "wildcard": lambda: rng.choice([{"tag": rng.choice(["a*", "*b*", "?", "r?d*", "*"])}, {"title": "*n*"}]),
        "regexp": lambda: {rng.choice(["tag", "title"]): rng.choice(["[ab]+", "r.*", "a|b", "ab?c?", "red.fox", ".*n.*"])},
        "fuzzy": lambda: {"title": {"value": rng.choice(["fix", "dogs", "red", "snw", "qiuck"]),
                                    "fuzziness": rng.choice([1, 2, "AUTO"])}},
        "exists": lambda: {"field": rng.choice(["tag", "tags", "n", "title", "o.x", "b", "d"])},
        "ids": lambda: {"values": [str(rng.randint(0, 420)) for _ in range(5)]}}
    nested = {
        "bool": lambda: {**{k: [a_query(rng, depth - 1) for _ in range(rng.randint(1, 2))]
                            for k in ["must", "should", "filter", "must_not"] if rng.random() < 0.45},
                         **({"minimum_should_match": rng.choice([0, 1, 2])} if rng.random() < 0.2 else {}),
                         **({"boost": 1.7} if rng.random() < 0.1 else {})},
        "constant_score": lambda: {"filter": a_query(rng, depth - 1), "boost": rng.choice([1, 2.5])},
        "dis_max": lambda: {"queries": [a_query(rng, depth - 1) for _ in range(2)], "tie_breaker": rng.choice([0, 0.4])},
        "boosting": lambda: {"positive": a_query(rng, depth - 1), "negative": a_query(rng, depth - 1),
                             "negative_boost": 0.3},
        "function_score": lambda: {
            "query": a_query(rng, depth - 1), "score_mode": rng.choice(["sum", "multiply", "max", "min", "avg", "first"]),
            "boost_mode": rng.choice(["multiply", "sum", "replace", "max", "min", "avg"]),
            "functions": rng.sample([
                {"field_value_factor": {"field": "i", "factor": 1.2, "modifier": "log1p", "missing": 1}},
                {"field_value_factor": {"field": "i", "modifier": "sqrt"}},
                {"weight": 3, "filter": {"term": {"b": True}}}, {"weight": 2},
            ], rng.randint(1, 2))}}
    if depth and rng.random() < 0.45:
        kinds = nested
    kind = rng.choice(list(kinds))
    return {kind: kinds[kind]()}


def an_aggregation(rng, depth=1):
    number = rng.choice(["n", "f", "i", "o.y"])
    kinds = {
        "terms": lambda: {"field": rng.choice(["tag", "tags", "n", "b", "o.x", "title.raw"]), "size": rng.choice([2, 10, 50]),
                          **rng.choice([{}, {}, {"order": {"_key": "asc"}}, {"min_doc_count": 5}])},
        "histogram": lambda: {"field": number, "interval": rng.choice([1, 5, 7.5]),
                              **rng.choice([{}, {"min_doc_count": 1}, {"offset": 2},
                                            {"extended_bounds": {"min": -30, "max": 70}}])},
        "date_histogram": lambda: {"field": "d", **rng.choice([
            {"calendar_interval": "month"}, {"calendar_interval": "1w"}, {"calendar_interval": "day"},
            {"fixed_interval": "10d"}, {"calendar_interval": "quarter", "time_zone": "+05:30"},
            {"calendar_interval": "month", "min_doc_count": 1}, {"fixed_interval": "36h", "offset": "+6h"}])},
        "range": lambda: {"field": number, "ranges": [{"to": 5}, {"from": 5, "to": 20.5}, {"from": 20.5}, {"from": 0}]},
        "filters": lambda: {"filters": {"x": a_query(rng, 0), "y": a_query(rng, 0)}},
        "filter": lambda: a_query(rng, 0)}
    plain = {
        **{k: (lambda: {"field": number}) for k in ["avg", "min", "max", "sum", "stats", "value_count"]},
        "cardinality": lambda: {"field": rng.choice(["tag", "tags", "n"])},
        "percentiles": lambda: {"field": number}}
    if rng.random() < (0.4 if depth else 1):
        kind = rng.choice(list(plain))
        return {kind: plain[kind]()}
    kind = rng.choice(list(kinds))
    out = {kind: kinds[kind]()}
    if depth and rng.random() < 0.5:
        out["aggs"] = {"in": an_aggregation(rng, depth - 1)}
    return out


# Wagon marks the words that were asked for: not those a pattern found, nor those
# of a filter, and those of a phrase wherever they are.
MARKED_OTHERWISE = 'prefix|wildcard|regexp|fuzz|phrase|"filter"'
# Wagon finds the same documents with these and gives all of them the same
# score, or for `slop` one that is worked out a little differently.
SCORED_ALIKE = "phrase_prefix|fuzz|slop"


def a_search(rng):
    out = {"query": a_query(rng), "size": rng.choice([10, 10, 50, 500])}
    if rng.random() < 0.4:
        # `i` differs in every document, so there is one right order.
        out["sort"] = [rng.choice([{"n": "desc"}, {"d": {"order": "asc"}}, {"tag": "asc"}, {"_score": "desc"},
                                   {"n": {"order": "asc", "missing": "_first"}},
                                   {"f": "desc"}, {"b": "asc"}]), {"i": "asc"}]
        if rng.random() < 0.3:
            out["from"] = rng.randint(1, 20)
    if rng.random() < 0.3:
        out["aggs"] = {"a": an_aggregation(rng)}
    if rng.random() < 0.1:
        out["_source"] = rng.choice([False, ["n", "o.*"], {"includes": ["t*"], "excludes": ["tags"]}, "title"])
    # With `min_score`, OpenSearch counts documents that it does not find in the
    # buckets of a `date_histogram`, and in no other aggregation.
    if rng.random() < 0.05 and not re.search(SCORED_ALIKE + "|date_histogram", json.dumps(out)):
        out["min_score"] = 1
    if rng.random() < 0.05:
        out["post_filter"] = {"term": {"b": True}}
    if rng.random() < 0.05:
        out["track_total_hits"] = True
    if rng.random() < 0.1 and not re.search(MARKED_OTHERWISE, json.dumps(out["query"])):
        out["highlight"] = {"fields": {"title": {"fragment_size": 1000}}}
    return out


# What OpenSearch sorts a document without the field by, where Wagon has null.
EMPTY = {"-Infinity": None, "Infinity": None, -2**63: None, 2**63 - 1: None}


def near(a, b):
    """Scores are 32-bit in both, and added up in a different order."""
    return a == b or (a is not None and b is not None and abs(a - b) <= 2e-4 * max(abs(a), abs(b), 1e-3))


def differences(ours, theirs, path=""):
    """What `theirs` has that `ours` does not have, or has another value for."""
    if isinstance(theirs, dict) and isinstance(ours, dict):
        for key, value in theirs.items():
            if key not in ours:
                if value not in (None, [], {}):
                    yield f"{path}.{key}: missing, should be {json.dumps(value)[:80]}"
            else:
                yield from differences(ours[key], value, f"{path}.{key}")
    elif isinstance(theirs, list) and isinstance(ours, list):
        if len(ours) != len(theirs):
            yield f"{path}: {len(ours)} of them, should be {len(theirs)}"
        else:
            for at, (a, b) in enumerate(zip(ours, theirs)):
                yield from differences(a, b, f"{path}[{at}]")
    elif isinstance(theirs, (int, float)) and isinstance(ours, (int, float)):
        # Both estimate a percentile, each with a sketch of its own.
        if not near(ours, theirs) and ".values." not in path:
            yield f"{path}: {ours}, should be {theirs}"
    elif ours != theirs:
        yield f"{path}: {json.dumps(ours)[:80]}, should be {json.dumps(theirs)[:80]}"


def comparable(answer, search):
    """The part of an answer that both are to agree on."""
    hits = answer["hits"]
    for hit in hits["hits"]:
        # Wagon answers with the instant, in milliseconds.
        at = hit.get("_source", {}).get("d")
        if isinstance(at, str):
            hit["_source"]["d"] = calendar.timegm(time.strptime(at, "%Y-%m-%dT%H:%M:%SZ")) * 1000
    listed = [{"id": h["_id"], "score": h.get("_score"), **{k: h[k] for k in ("_source", "highlight") if k in h},
               **({"sort": [EMPTY.get(v, v) for v in h["sort"]]} if "sort" in search else {})} for h in hits["hits"]]
    out = {"total": hits["total"], "max_score": hits.get("max_score"), "aggregations": answer.get("aggregations", {})}
    asked = json.dumps(search)
    if re.search(SCORED_ALIKE, asked):
        del out["max_score"]
        if "sort" not in search or "_score" in asked:
            return out
    if {"_score": "desc"} in search.get("sort", []):
        # What is equal in one may differ in its last digit in the other.
        out["scores"] = [h["score"] for h in listed]
        return out
    if "sort" not in search:
        # Equal scores come in any order, and the last page may cut through
        # some of them. So the order is looked at by itself, and then each
        # document beside itself. Putting them in order of a rounded score set
        # 2.17500 beside 2.17499 a whole step apart.
        scores = [h["score"] for h in listed]
        out["best_first"] = scores == sorted(scores, reverse=True)
        if hits["total"]["value"] > len(listed):
            out["scores"] = sorted(scores)
            return out
        listed.sort(key=lambda h: int(h["id"]))
    out["hits"] = listed
    return out


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--opensearch", default="http://127.0.0.1:9200")
    p.add_argument("--binary", type=Path, default=ROOT / "target/release/wagond")
    p.add_argument("--searches", type=int, default=2000)
    p.add_argument("--documents", type=int, default=400)
    p.add_argument("--shards", type=int, default=1, help="that Wagon has; OpenSearch scores alike only from one")
    p.add_argument("--seed", type=int, default=random.randrange(1 << 30))
    p.add_argument("--refused", action="store_true", help="list what Wagon refused")
    p.add_argument("--kinds", type=int, default=20, help="how many kinds of difference to print")
    args = p.parse_args()
    rng = random.Random(args.seed)
    top = Path(tempfile.mkdtemp(prefix="compare-"))
    ours = f"http://127.0.0.1:{free_ports(1)[0]}"
    log = open(top / "log", "wb")
    server = subprocess.Popen([str(args.binary), "--data-dir", str(top / "data"), "--addr", ours[7:]],
                              stdout=log, stderr=log)

    def call(base, method, path, body=None):
        data = body if body is None or isinstance(body, bytes) else json.dumps(body).encode()
        request = urllib.request.Request(base + path, data, {"content-type": "application/json"}, method=method)
        try:
            with urllib.request.urlopen(request, timeout=60) as answer:
                return answer.status, json.loads(answer.read() or b"{}")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")

    differ, refused, same = collections.defaultdict(list), collections.Counter(), 0
    try:
        for base, ready in [(ours, "/readyz"), (args.opensearch, "/_cluster/health")]:
            for _ in range(120):
                try:
                    if call(base, "GET", ready)[0] == 200:
                        break
                except (OSError, ValueError):
                    pass
                time.sleep(1)
        lines = "".join(json.dumps({"index": {"_index": INDEX, "_id": str(i)}}) + "\n" + json.dumps(doc) + "\n"
                        for i, doc in enumerate(documents(rng, args.documents))).encode()
        call(args.opensearch, "DELETE", f"/{INDEX}")
        for base in [ours, args.opensearch]:
            shards = args.shards if base == ours else 1
            settings = {**MAPPING["settings"], "number_of_shards": shards}
            status, answer = call(base, "PUT", f"/{INDEX}", {**MAPPING, "settings": settings})
            assert status == 200, answer
            status, answer = call(base, "POST", "/_bulk?refresh=true", lines)
            assert status == 200 and not answer["errors"], str(answer)[:500]
        for _ in range(args.searches):
            search = a_search(rng)
            theirs, wagon = (call(base, "POST", f"/{INDEX}/_search", search) for base in [args.opensearch, ours])
            notes = [n for n in wagon[1].get("wagon_notes", []) if n.get("ignored")]
            if notes:
                # Answered, and said not to be the answer to all of it.
                refused[f"noted: {notes[0]['key']}"] += 1
            elif wagon[0] == 200 and theirs[0] == 200:
                found = list(differences(comparable(wagon[1], search), comparable(theirs[1], search)))
                if found:
                    kind = " ".join([re.sub(r"\[.*?]|:.*", "", found[0]), *sorted(names(search))])
                    differ[kind].append((len(json.dumps(search)), json.dumps(search), found[:4]))
                else:
                    same += 1
            elif wagon[0] == 200 and theirs[0] >= 500:
                # A fault of its own, and so no answer to compare with.
                refused[f"OpenSearch itself failed: {str(theirs[1])[:150]}"] += 1
            elif wagon[0] == 200:
                reason = theirs[1]["error"]["root_cause"][0]["reason"][:150]
                differ[f"only OpenSearch refuses: {reason[:60]}"].append((0, json.dumps(search), [reason]))
            elif wagon[0] >= 500:
                differ["a 500: " + str(wagon[1])[-60:]].append((len(json.dumps(search)), json.dumps(search), [str(wagon[1])[:200]]))
            elif theirs[0] == 200:
                refused[str(wagon[1].get("error", wagon[1]).get("reason"))[:230]] += 1
            else:
                same += 1
        call(args.opensearch, "DELETE", f"/{INDEX}")
    finally:
        server.kill()
        server.wait()
    if args.refused:
        for reason, count in refused.most_common():
            print(f"refused {count:4}  {reason}")
    wrong = sum(map(len, differ.values()))
    for kind, cases in sorted(differ.items(), key=lambda kv: min(kv[1])[0])[:args.kinds]:
        _, search, found = min(cases)
        print(f"differs {len(cases):4}  {search[:700]}")
        for line in found:
            print(f"              {line}")
    print(f"{'FAIL' if wrong else 'ok  '}  {same} answers alike, {wrong} differ, {sum(refused.values())} refused "
          f"(seed {args.seed})")
    shutil.rmtree(top)
    sys.exit(bool(wrong))


def names(search):
    """Every kind of query, sort and aggregation in a search."""
    known = set(json.dumps(search).replace('"', " ").split())
    return known & {"match", "match_phrase", "match_phrase_prefix", "match_bool_prefix", "multi_match", "term", "terms",
                    "range", "prefix", "wildcard", "regexp", "fuzzy", "exists", "ids", "bool", "constant_score", "dis_max",
                    "boosting", "function_score", "aggs", "sort", "highlight", "post_filter", "min_score", "_source"}


if __name__ == "__main__":
    main()
