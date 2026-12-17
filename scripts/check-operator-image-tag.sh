#!/usr/bin/env bash
# Every version a user is told to pull, checked against the version this
# workspace will publish.
#
# Nothing rewrites these at release time, so they are hand-maintained -- and
# they drifted. The operator Deployment sat at 0.1.0 and the README's CRD
# reference still does, both tags that were never published; the three
# examples sat at 1.0.0, nine releases behind. Each one hands somebody
# following the instructions an ImagePullBackOff with "manifest unknown",
# which reads like a broken operator rather than a stale string.
#
# This fails the build at the only moment the mistake is cheap to fix.
set -euo pipefail
cd "$(dirname "$0")/.."

want=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
fail=0

note() {
  echo "FAIL: $1" >&2
  echo "      The release publishes both images tagged with the workspace" >&2
  echo "      version, so :$2 will not exist. Use :$want." >&2
  fail=1
}

# The operator's own image, in the Deployment that installs it.
got=$(grep -oE 'ghcr\.io/kaus-search/kaus-operator:[^ ]+' operator/deploy/deployment.yaml \
      | head -1 | cut -d: -f2)
[ "$want" = "$got" ] || note "operator/deploy/deployment.yaml pins kaus-operator:$got" "$got"

# The same pin in the README's build instructions.
got=$(grep -oE 'ghcr\.io/kaus-search/kaus-operator:[^ ]+' operator/README.md \
      | head -1 | cut -d: -f2)
[ "$want" = "$got" ] || note "operator/README.md builds kaus-operator:$got" "$got"

# spec.version is the *kausd* image tag, in every example and in the CRD
# reference. A user copies one of these verbatim; all of them must resolve.
while IFS=: read -r file line rest; do
  got=$(printf '%s' "$rest" | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1)
  [ -n "$got" ] || continue
  [ "$want" = "$got" ] || note "$file:$line sets spec.version \"$got\"" "$got"
done < <(grep -rnE '^\s*version: "[0-9]+\.[0-9]+\.[0-9]+"' \
           operator/examples/*.yaml operator/README.md)

[ "$fail" -eq 0 ] || exit 1
echo "operator version pins: every one matches the workspace version, $want"
