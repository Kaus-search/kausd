#!/usr/bin/env python3
"""Move documents from a running OpenSearch or Elasticsearch index into Wagon.

The mapping is translated separately, by `wagonctl migrate schema`, which reports
what will not survive. This script moves the documents, and it does the four
things the report tells you to do and that a plain scroll-and-copy would not:

  - sends the source id as "id", wherever the source index keyed it;
  - converts every date field to epoch milliseconds, which is all Wagon takes;
  - copies each text field into its `.keyword` twin, since Wagon has no
    multi-fields and an unfilled twin aggregates to nothing;
  - drops the fields the translator dropped, rather than having every write
    rejected.

It reads with a scroll and writes with `_bulk`, and it verifies the count at the
end. Nothing is written to the source.

    ./scripts/migrate-from-opensearch.py \
        --from http://localhost:9200/my-index \
        --to   http://localhost:8080/v1/indices/my-index \
        --schema schema.json

Run it with --dry-run first: it reads one batch, shows you the first converted
document, and writes nothing.
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import json
import os
import ssl
import sys
import urllib.error
import urllib.parse
import urllib.request

TIMEOUT = 300

# Credentials per host, and whether that host's certificate is to be trusted
# blindly. Most OpenSearch clusters worth migrating off are behind
# authentication and a certificate signed by something only they know about,
# so a migrator that cannot speak to one is a migrator for toy clusters.
AUTH: dict[str, str] = {}
INSECURE: set[str] = set()


def split_credentials(url: str) -> str:
    """Take `user:pass@` out of a URL, remember it, return the clean URL.

    Credentials stay out of every later log line and error message this way,
    and `--from https://user:pass@host/index` keeps working as people expect
    it to from curl.
    """
    parts = urllib.parse.urlsplit(url)
    if not parts.username:
        return url
    secret = f"{parts.username}:{urllib.parse.unquote(parts.password or '')}"
    host = parts.hostname or ""
    if parts.port:
        host = f"{host}:{parts.port}"
    AUTH[host] = base64.b64encode(secret.encode()).decode()
    return urllib.parse.urlunsplit(
        (parts.scheme, host, parts.path, parts.query, parts.fragment)
    )


def _context(host: str):
    if host in INSECURE:
        ctx = ssl.create_default_context()
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        return ctx
    return None


def http(method: str, url: str, body: object = None, content_type: str = "application/json"):
    data = None
    if body is not None:
        data = body.encode() if isinstance(body, str) else json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, method=method)
    if data is not None:
        req.add_header("content-type", content_type)
    host = urllib.parse.urlsplit(url).netloc
    if host in AUTH:
        # Sent up front rather than waiting to be challenged: OpenSearch
        # answers an unauthenticated read with 401 and no WWW-Authenticate
        # that urllib will retry against.
        req.add_header("authorization", f"Basic {AUTH[host]}")
    try:
        with urllib.request.urlopen(req, timeout=TIMEOUT, context=_context(host)) as r:
            raw = r.read()
            return json.loads(raw) if raw else {}
    except urllib.error.HTTPError as e:
        detail = e.read().decode("utf-8", "replace")[:400]
        raise SystemExit(f"{method} {url} failed: {e.code} {detail}") from None
    except urllib.error.URLError as e:
        raise SystemExit(f"{method} {url} failed: {e.reason}") from None


def load_schema(path: str):
    """Return (date fields, text fields with a .keyword twin, every declared field)."""
    schema = json.load(open(path))
    declared, dates, texts = set(), set(), set()
    for f in schema.get("fields", []):
        name = f["name"]
        declared.add(name)
        if f.get("type") == "date":
            dates.add(name)
        if f.get("type") == "text":
            texts.add(name)
    twins = {t for t in texts if f"{t}.keyword" in declared}
    return schema, dates, twins, declared


def to_epoch_ms(value, field: str):
    """Wagon takes epoch milliseconds and nothing else."""
    if value is None:
        return None
    if isinstance(value, bool):
        raise SystemExit(f"field {field!r} is a date but holds a boolean")
    if isinstance(value, (int, float)):
        # Ten digits is seconds, thirteen is milliseconds. A date in 1970 is
        # almost always a seconds value that was not converted, so say so
        # rather than silently indexing it.
        n = int(value)
        if abs(n) < 100_000_000_000:
            return n * 1000
        return n
    if isinstance(value, str):
        s = value.strip()
        if s.endswith("Z"):
            s = s[:-1] + "+00:00"
        try:
            parsed = dt.datetime.fromisoformat(s)
        except ValueError:
            raise SystemExit(
                f"field {field!r}: cannot read {value!r} as a date. "
                "Convert it yourself, or drop the field."
            ) from None
        if parsed.tzinfo is None:
            parsed = parsed.replace(tzinfo=dt.timezone.utc)
        return int(parsed.timestamp() * 1000)
    raise SystemExit(f"field {field!r} is a date but holds {type(value).__name__}")


def convert(hit, dates, twins, declared, id_field):
    src = dict(hit.get("_source") or {})
    doc = {"id": str(src.get(id_field, hit["_id"]))}
    dropped = []
    for key, value in src.items():
        if key == id_field:
            continue
        if key not in declared:
            dropped.append(key)
            continue
        doc[key] = to_epoch_ms(value, key) if key in dates else value
    for text in twins:
        if text in doc and f"{text}.keyword" not in doc:
            doc[f"{text}.keyword"] = doc[text]
    return doc, dropped


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--from", dest="src", required=True,
                   help="source index URL, e.g. http://localhost:9200/my-index")
    p.add_argument("--to", dest="dst", required=True,
                   help="target index URL, e.g. http://localhost:8080/v1/indices/my-index")
    p.add_argument("--schema", required=True,
                   help="the Wagon schema from `wagonctl migrate schema`")
    p.add_argument("--batch", type=int, default=1000, help="documents per request")
    p.add_argument("--scroll", default="5m", help="how long the source holds the scroll open")
    p.add_argument("--dry-run", action="store_true",
                   help="read one batch, show the first converted document, write nothing")
    p.add_argument("--src-user", help="username for the source, if it wants one")
    p.add_argument("--src-password",
                   help="password for the source. Prefer SRC_PASSWORD in the "
                        "environment: an argument is visible to anyone who can "
                        "run ps")
    p.add_argument("--insecure", action="store_true",
                   help="do not verify the source's TLS certificate. For a "
                        "cluster with a private CA, and nothing else")
    p.add_argument("--limit", type=int,
                   help="stop after this many documents. For a first look at a "
                        "large index without copying all of it")
    args = p.parse_args()

    schema, dates, twins, declared = load_schema(args.schema)
    id_field = schema.get("id_field", "id")
    src, dst = args.src.rstrip("/"), args.dst.rstrip("/")

    # `user:pass@host` in either URL, or the explicit flags, or the
    # environment. The URL form is stripped before anything is printed.
    src, dst = split_credentials(src), split_credentials(dst)
    password = args.src_password or os.environ.get("SRC_PASSWORD")
    if args.src_user:
        secret = f"{args.src_user}:{password or ''}"
        AUTH[urllib.parse.urlsplit(src).netloc] = base64.b64encode(
            secret.encode()
        ).decode()
    elif password and not AUTH:
        raise SystemExit(
            "a password was given with no username: pass --src-user too, or "
            "put both in the --from URL"
        )
    if args.insecure:
        INSECURE.add(urllib.parse.urlsplit(src).netloc)

    base = src.rsplit("/", 1)[0]

    print(f"source      {src}", file=sys.stderr)
    print(f"target      {dst}", file=sys.stderr)
    print(f"id field    {id_field}", file=sys.stderr)
    print(f"dates       {', '.join(sorted(dates)) or '(none)'}", file=sys.stderr)
    print(f"keyword twins to fill  {', '.join(sorted(twins)) or '(none)'}", file=sys.stderr)

    available = http("GET", f"{src}/_count").get("count", 0)
    expected = min(args.limit, available) if args.limit else available
    if args.limit and args.limit < available:
        print(f"documents   {expected:,} of {available:,} (--limit)", file=sys.stderr)
        print("            a sample, not a migration: the count check at the "
              "end is against the sample\n", file=sys.stderr)
    else:
        print(f"documents   {expected:,}\n", file=sys.stderr)

    page = http("POST", f"{src}/_search?scroll={args.scroll}",
                {"size": args.batch, "query": {"match_all": {}},
                 "sort": ["_doc"]})
    scroll_id = page.get("_scroll_id")
    moved, warned = 0, set()

    try:
        while True:
            hits = page.get("hits", {}).get("hits", [])
            if not hits:
                break
            if args.limit:
                room = args.limit - moved
                if room <= 0:
                    break
                hits = hits[:room]

            lines = []
            for hit in hits:
                doc, dropped = convert(hit, dates, twins, declared, id_field)
                for d in dropped:
                    if d not in warned:
                        warned.add(d)
                        print(f"  dropping field {d!r} (not in the schema)", file=sys.stderr)
                lines.append(json.dumps({"op": "index", "doc": doc}, ensure_ascii=False))

            if args.dry_run:
                print("\n--- first converted document, nothing written ---")
                print(json.dumps(json.loads(lines[0])["doc"], ensure_ascii=False, indent=2))
                print(f"\n{len(lines)} documents in this batch. Re-run without --dry-run to move them.")
                return 0

            reply = http("POST", f"{dst}/_bulk", "\n".join(lines) + "\n")
            if reply.get("errors"):
                bad = [i for i in reply.get("items", []) if i.get("status", 200) >= 400]
                print(f"\n{len(bad)} of {len(lines)} documents were rejected. First two:",
                      file=sys.stderr)
                for item in bad[:2]:
                    print("  " + json.dumps(item), file=sys.stderr)
                raise SystemExit(
                    "stopping with the batch half-applied. Fix the schema or the "
                    "conversion and run again: re-indexing a document is idempotent."
                )

            moved += len(hits)
            print(f"\r  moved {moved:,} of {expected:,}", end="", file=sys.stderr, flush=True)
            if args.limit and moved >= args.limit:
                break

            page = http("POST", f"{base}/_search/scroll",
                        {"scroll": args.scroll, "scroll_id": scroll_id})
            scroll_id = page.get("_scroll_id", scroll_id)
    finally:
        if scroll_id and not args.dry_run:
            try:
                http("DELETE", f"{base}/_search/scroll",
                     {"scroll_id": [scroll_id]})
            except SystemExit:
                pass

    print(file=sys.stderr)
    http("POST", f"{dst}/_refresh")
    landed = http("POST", f"{dst}/_search",
                  {"query": {"type": "match_all"}, "size": 0}).get("total", 0)

    print(f"\nread    {expected:,} from the source"
          f"{' (sampled)' if args.limit and args.limit < available else ''}",
          file=sys.stderr)
    print(f"wrote   {moved:,}", file=sys.stderr)
    print(f"landed  {landed:,} in Wagon", file=sys.stderr)
    if landed != expected:
        print(f"\nMISMATCH: {expected - landed:,} documents did not arrive.", file=sys.stderr)
        print("Nothing was deleted from the source. Do not cut over.", file=sys.stderr)
        return 1
    if args.limit and args.limit < available:
        print(f"\nEvery document in the sample arrived. This was {expected:,} of "
              f"{available:,}; it tells you the schema and the conversion are "
              "right, and nothing about the whole index.", file=sys.stderr)
        return 0
    print("\nEvery document arrived. Compare queries before cutting over: "
          "scripts/parity/run.sh asks exactly that question.", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
