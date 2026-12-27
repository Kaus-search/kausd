#!/usr/bin/env python3
"""The one-file operator install holds the right objects, in an order that works.

`kubeconform` validates each document against its schema and says nothing
about the sequence they appear in. Sequence is what matters in a bundle:
`kubectl apply -f` processes a multi-document file top to bottom, so if the
CustomResourceDefinition or the Namespace ever drifts below the objects that
depend on them, the install starts failing on a fresh cluster while
continuing to pass on every cluster that already has them -- the worst kind
of regression, invisible to everyone who could catch it.

kubeconform also ships no schema for a CustomResourceDefinition, so under
`-strict` it errors on the single object this bundle exists to deliver.
This check covers what that one cannot. The CRD's own contents are still
checked, by scripts/check-crd.py against operator/crds/ in the same job --
the bundle copies that file verbatim, so validating it twice would add
nothing.
"""

import sys
from pathlib import Path

try:
    import yaml
except ImportError:
    sys.exit("PyYAML is needed to check the operator bundle")

# In dependency order: each needs everything above it to exist first.
EXPECTED = [
    ("CustomResourceDefinition", "wagonclusters.wagon.sh"),
    ("Namespace", "wagon-system"),
    ("ServiceAccount", "wagon-operator"),
    ("ClusterRole", "wagon-operator"),
    ("ClusterRoleBinding", "wagon-operator"),
    ("Deployment", "wagon-operator"),
]


def main(path: str) -> int:
    docs = [d for d in yaml.safe_load_all(Path(path).read_text()) if d]
    found = [(d.get("kind"), d.get("metadata", {}).get("name")) for d in docs]

    if found == EXPECTED:
        print(f"operator bundle: {len(found)} objects, in dependency order")
        for kind, name in found:
            print(f"  {kind:<24} {name}")
        return 0

    print("The operator bundle is not what it must be.")
    print("\n  expected                                  found")
    for i in range(max(len(EXPECTED), len(found))):
        want = f"{EXPECTED[i][0]} {EXPECTED[i][1]}" if i < len(EXPECTED) else "--"
        got = f"{found[i][0]} {found[i][1]}" if i < len(found) else "--"
        mark = " " if want == got else "*"
        print(f"{mark} {want:<41} {got}")
    print("\nkubectl applies these in the order they appear. A CRD or namespace")
    print("below the objects that need it installs cleanly on a cluster that")
    print("already has them and fails on a fresh one.")
    print("Fix the order in scripts/build-operator-bundle.sh.")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else "operator.yaml"))
