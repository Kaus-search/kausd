#!/usr/bin/env python3
"""The operator's examples apply cleanly to an empty cluster.

Issue #49: every example set `metadata.namespace: search`, nothing created
that namespace, and neither the site nor the docs said to. So the very first
command after installing the operator answered

    Error from server (NotFound): namespaces "search" not found

The old check, inline in ci.yml, asserted that every document was a
WagonCluster. That is what made the bug invisible: it enforced the exact
shape that could not work, and would have rejected the fix.

What matters about an example is that someone can paste it into a fresh
cluster and have it work. So the rule here is: a namespace a document is
placed in must be created by an earlier document in the same file. Order
counts -- kubectl applies a multi-document file top to bottom, so a
Namespace below the object that needs it is no better than no Namespace.
"""

import sys
from pathlib import Path

try:
    import yaml
except ImportError:
    sys.exit("PyYAML is needed to check the operator examples")

# Kinds an example may contain. Deliberately short: an example that needs a
# Deployment or a CronJob to make sense is not an example any more.
ALLOWED = {"Namespace", "WagonCluster", "Secret", "ConfigMap"}


def check(path: Path) -> list[str]:
    problems: list[str] = []
    try:
        docs = [d for d in yaml.safe_load_all(path.read_text()) if d]
    except yaml.YAMLError as e:
        return [f"is not valid YAML: {e}"]

    if not docs:
        return ["is empty"]

    if not any(d.get("kind") == "WagonCluster" for d in docs):
        problems.append("contains no WagonCluster, so it is not an example of one")

    created: set[str] = set()
    for i, doc in enumerate(docs):
        kind = doc.get("kind")
        meta = doc.get("metadata") or {}
        name = meta.get("name", "<unnamed>")
        where = f"document {i + 1} ({kind} {name})"

        if kind not in ALLOWED:
            problems.append(f"{where}: kind {kind!r} is not one an example should carry")

        if kind == "WagonCluster":
            api = doc.get("apiVersion", "")
            if not api.startswith("wagon.sh/"):
                problems.append(f"{where}: apiVersion is {api!r}")
            if "spec" not in doc:
                problems.append(f"{where}: has no spec")

        # The #49 invariant.
        ns = meta.get("namespace")
        if ns and ns not in created:
            problems.append(
                f"{where}: is placed in namespace {ns!r}, which no earlier document "
                f"in this file creates. Applying this to an empty cluster fails with "
                f'`namespaces "{ns}" not found`. Add a Namespace document above it.'
            )

        if kind == "Namespace":
            created.add(name)

    return problems


def main(paths: list[str]) -> int:
    failed = False
    for arg in paths:
        path = Path(arg)
        problems = check(path)
        if problems:
            failed = True
            for p in problems:
                print(f"::error file={path}::{path}: {p}")
        else:
            kinds = [
                d.get("kind")
                for d in yaml.safe_load_all(path.read_text())
                if d
            ]
            print(f"ok {path}: {', '.join(kinds)}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:] or ["operator/examples/wagoncluster-minimal.yaml"]))
