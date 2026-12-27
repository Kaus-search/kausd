#!/usr/bin/env python3
"""The one thing Wagon does that the Elasticsearch family does not do cheaply.

A product search ranked by relevance and popularity. Then a few thousand
people like one of the results. In Elasticsearch that number lives inside
the document, so changing it means rewriting the document and reindexing
it. Here it is a counter beside the document, the ranking expression reads
it live, and the document is never touched.

The demo proves that last claim rather than asserting it: it prints each
document's version before and after, and it **exits non-zero if the
ranking does not actually change or if a document version moves**. A demo
that cannot fail is a demo that can lie, and this one is going in front of
people.

    docker compose up -d && python3 scripts/demo.py
"""
import json
import os
import sys
import time
import urllib.error
import urllib.request

WAGON = os.environ.get("WAGON_URL", "http://localhost:8080")
FAST = bool(os.environ.get("DEMO_FAST"))
TERM = "aurora"
# Well below the likes the corpus already carries, so the curve is still
# climbing where the data sits. A pivot far above or below every value
# flattens every document to the same score and the demo shows nothing.
PIVOT = 1000.0
EXPR = f'1.0 + saturation(counter("likes"), {PIVOT})'

BOLD, DIM, GREEN, RED, OFF = "\033[1m", "\033[2m", "\033[32m", "\033[31m", "\033[0m"


def call(method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(WAGON + path, data=data, method=method)
    if data:
        req.add_header("content-type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        sys.exit(f"{RED}{method} {path} -> {e.code}: {e.read().decode()[:300]}{OFF}")
    except urllib.error.URLError as e:
        sys.exit(f"{RED}no wagond at {WAGON} ({e.reason}). Try: docker compose up -d{OFF}")


def search(use_likes):
    inner = {"type": "match", "field": "title", "text": TERM}
    query = (
        {"type": "script_score", "mode": "multiply", "query": inner, "expr": EXPR}
        if use_likes
        else inner
    )
    return call("POST", "/v1/indices/products/_search",
                {"index": "products", "size": 4, "query": query})["hits"]


def show(hits):
    for i, h in enumerate(hits, 1):
        likes = call("GET", f"/v1/indices/products/_doc/{h['id']}")
        print(f"  {i}.  {h['id']:<4} score {h['score']:>7.3f}   "
              f"{likes.get('source', {}).get('title', '')}")


def version(doc_id):
    return call("GET", f"/v1/indices/products/_doc/{doc_id}").get("version")


def beat(n, text):
    print(f"\n{BOLD}{n}. {text}{OFF}")


def pause(s=1.5):
    if not FAST:
        time.sleep(s)


call("GET", "/healthz")

beat(1, "A search, ranked the ordinary way: how well the text matches.")
print(f"{DIM}   POST /v1/indices/products/_search   \"{TERM}\"{OFF}\n")
plain = search(False)
show(plain)
pause(2)

beat(2, "Now rank by the text AND by how many people liked each one.")
print(f'{DIM}   script_score, mode=multiply, expr: {EXPR}{OFF}\n')
before = search(True)
show(before)
pause(2)

loser = before[-1]["id"]
winner_was = before[0]["id"]
v_before = {h["id"]: version(h["id"]) for h in before}

beat(3, f"Five thousand people like {loser}.")
print(f'{DIM}   POST /v1/indices/products/_counters   '
      f'{{"id":"{loser}","ops":[{{"kind":"incr","name":"likes","by":5000}}]}}{OFF}')
t0 = time.time()
call("POST", "/v1/indices/products/_counters",
     {"id": loser, "ops": [{"kind": "incr", "name": "likes", "by": 5000}]})
print(f"{DIM}   took {(time.time() - t0) * 1000:.1f} ms{OFF}")
pause(1)

beat(4, "The same search again.")
print()
after = search(True)
show(after)
pause(1)

beat(5, "What just happened, and what did not.")
v_after = {h["id"]: version(h["id"]) for h in after}

ok = True
if after[0]["id"] == loser and winner_was != loser:
    print(f"   ranking   {winner_was} -> {loser} first        {GREEN}changed{OFF}")
else:
    print(f"   ranking   still {after[0]['id']} first        {RED}DID NOT CHANGE{OFF}")
    ok = False

for doc_id in sorted(v_before):
    same = v_before[doc_id] == v_after.get(doc_id)
    mark = f"{GREEN}unchanged{OFF}" if same else f"{RED}REWRITTEN{OFF}"
    print(f"   {doc_id} version {v_before[doc_id]} -> {v_after.get(doc_id)}   {mark}")
    ok = ok and same

print(f"\n{DIM}   In Elasticsearch step 3 is a document rewrite: read it, change the\n"
      f"   number, index it again, wait for the refresh. Here the ranking moved\n"
      f"   and not one document did.{OFF}")

if not ok:
    sys.exit(f"\n{RED}The demo did not demonstrate what it claims. Not shipping this.{OFF}")
