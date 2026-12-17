#!/usr/bin/env bash
# The operator's Deployment pins the image it runs. Nothing rewrites that pin
# at release time, so it is hand-maintained -- and it drifted: it sat at
# 0.1.0, a tag that was never published, while releases tagged the operator
# image with the workspace version. Anyone following the install instructions
# got ImagePullBackOff with "manifest unknown".
#
# This fails the build when the pin stops matching the version that will be
# published, which is the only moment the mistake is cheap to fix.
set -euo pipefail
cd "$(dirname "$0")/.."

want=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
file=operator/deploy/deployment.yaml
got=$(grep -oE 'ghcr\.io/kaus-search/kaus-operator:[^ ]+' "$file" | head -1 | cut -d: -f2)

if [ "$want" != "$got" ]; then
  echo "FAIL: $file pins kaus-operator:$got, but this workspace is $want." >&2
  echo "      The release tags the operator image with the workspace version," >&2
  echo "      so :$got will not exist. Update the pin to :$want." >&2
  exit 1
fi
echo "operator image pin: $got matches the workspace version"
