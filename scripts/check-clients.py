#!/usr/bin/env python3
"""Drive a running wagond with an official client, unmodified.

    pip install opensearch-py        # or 'elasticsearch<8'
    python3 scripts/check-clients.py http://localhost:8080

The parity suite compares answers over raw HTTP. A client does more than send
the body: it probes the root to decide whether it is talking to something it
supports, adds its own parameters, and reads fields a person would not notice
were missing. This runs the calls an application makes first and exits
non-zero at the first one that does not work.
"""

import sys

URL = sys.argv[1] if len(sys.argv) > 1 else "http://localhost:8080"
INDEX = "client-check"

try:
    from opensearchpy import OpenSearch as Client
    from opensearchpy import NotFoundError, helpers
except ImportError:
    from elasticsearch import Elasticsearch as Client
    from elasticsearch import NotFoundError, helpers

client = Client([URL])
name = Client.__name__


def check(what, ok, got):
    print(f"  {'ok  ' if ok else 'FAIL'}  {what}")
    if not ok:
        sys.exit(f"{name}: {what}: got {got!r}")


print(f"{name} against {URL}")
info = client.info()
check("info", "version" in info, info)
client.indices.delete(index=INDEX, ignore=[404])
check("exists, absent", client.indices.exists(index=INDEX) is False, "True")

client.indices.create(
    index=INDEX,
    body={
        "mappings": {
            "properties": {
                "title": {"type": "text"},
                "colour": {"type": "keyword"},
                "price": {"type": "double"},
            }
        }
    },
)
check("exists, created", client.indices.exists(index=INDEX) is True, "False")

wrote = client.index(index=INDEX, id="1", body={"title": "red shoe", "colour": "red", "price": 9.5}, refresh=True)
check("index with an id", wrote["result"] == "created", wrote)
made = client.index(index=INDEX, body={"title": "blue shoe", "colour": "blue", "price": 12}, refresh=True)
check("index without one", bool(made["_id"]), made)
got = client.get(index=INDEX, id=made["_id"])
check("get it back by the id it was given", got["_source"]["colour"] == "blue", got)

done, failed = helpers.bulk(
    client,
    ({"_index": INDEX, "title": f"shoe {n}", "colour": "green", "price": n} for n in range(250)),
    refresh=True,
)
check("bulk helper", (done, failed) == (250, []), (done, failed))
count = client.count(index=INDEX)["count"]
check("count", count == 252, count)

found = client.search(
    index=INDEX,
    body={
        "query": {"match": {"title": "shoe"}},
        "post_filter": {"term": {"colour": "red"}},
        "aggs": {"colours": {"terms": {"field": "colour"}}},
    },
)
check("post_filter", [h["_id"] for h in found["hits"]["hits"]] == ["1"], found["hits"])
check("and its facets", len(found["aggregations"]["colours"]["buckets"]) == 3, found["aggregations"])

seen, after = [], None
while True:
    body = {"size": 100, "sort": [{"price": "asc"}, {"_id": "asc"}]}
    if after:
        body["search_after"] = after
    hits = client.search(index=INDEX, body=body)["hits"]["hits"]
    if not hits:
        break
    seen += [h["_id"] for h in hits]
    after = hits[-1]["sort"]
check("search_after walk", len(seen) == len(set(seen)) == 252, len(seen))
scanned = sum(1 for _ in helpers.scan(client, index=INDEX, size=100))
check("scan helper", scanned == 252, scanned)

client.update(index=INDEX, id="1", body={"doc": {"price": 1}}, refresh=True)
changed = client.get(index=INDEX, id="1")["_source"]
check("update", changed["price"] == 1 and changed["colour"] == "red", changed)
client.delete(index=INDEX, id="1", refresh=True)
try:
    client.get(index=INDEX, id="1")
    check("delete", False, "still there")
except NotFoundError:
    check("delete", True, None)
client.indices.delete(index=INDEX)
