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

# CHANGELOG.md is excluded too, for the opposite reason: it is a record of
# what happened, so it names old tags on purpose -- the 1.7.0 entry quotes
# the `wagond:1.0.0` the Helm chart used to render. Nobody installs from a
# changelog. Without this, every future entry about a stale pin would fail
# the check that entry exists to describe.
#
# `.claude/` is excluded alongside `target/`: it holds agent worktrees,

# which are whole checkouts of this repository at other commits. Their
# READMEs name whatever version they were cut at, nobody is told to pull
# from them, and a stale one failed this check locally while CI -- which
# has no such directory -- passed. A check that only fails on the
# developer's machine teaches people to ignore it.
#
# wagond's own image, in the README's "no clone" one-liner. The most

# copied command in the project and the one nothing was checking: it is
# not under operator/, so the loops below never looked at it, and a
# release that bumped the workspace version left it pointing at the
# previous one.
while IFS= read -r line; do
  file=${line%%:*}; rest=${line#*:}; ln=${rest%%:*}
  got=$(printf '%s' "$line" | grep -oE 'wagond:[0-9]+\.[0-9]+\.[0-9]+' | head -1 | cut -d: -f2)
  [ -n "$got" ] || continue
  [ "$want" = "$got" ] || note "$file:$ln pulls wagond:$got" "$got"
done < <(grep -rnE 'ghcr\.io/wagonse/wagond:[0-9]+\.[0-9]+\.[0-9]+' \
           --include='*.md' --include='*.yml' --include='*.yaml' . \
           2>/dev/null | grep -vE '^\./(target|\.claude)/' | grep -v '^\./CHANGELOG\.md:')



# The operator's own image, in the Deployment that installs it.
got=$(grep -oE 'ghcr\.io/wagonse/wagon-operator:[^ ]+' operator/deploy/deployment.yaml \
      | head -1 | cut -d: -f2)
[ "$want" = "$got" ] || note "operator/deploy/deployment.yaml pins wagon-operator:$got" "$got"

# The same pin in the README's build instructions.
got=$(grep -oE 'ghcr\.io/wagonse/wagon-operator:[^ ]+' operator/README.md \
      | head -1 | cut -d: -f2)
[ "$want" = "$got" ] || note "operator/README.md builds wagon-operator:$got" "$got"

# spec.version is the *wagond* image tag, in every example and in the CRD
# reference. A user copies one of these verbatim; all of them must resolve.
while IFS=: read -r file line rest; do
  got=$(printf '%s' "$rest" | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1)
  [ -n "$got" ] || continue
  [ "$want" = "$got" ] || note "$file:$line sets spec.version \"$got\"" "$got"
done < <(grep -rnE '^\s*version: "[0-9]+\.[0-9]+\.[0-9]+"' \
           operator/examples/*.yaml operator/README.md)

# The Helm chart's appVersion, which is the default image tag. values.yaml
# leaves `image.tag` empty and the template reads
#   default .Chart.AppVersion .Values.image.tag
# so appVersion alone decides what `helm install wagon deploy/helm/wagon`
# pulls. It sat at 1.0.0 while the engine went to 1.6.7, and because 1.0.0
# is a real published tag the install did not fail -- it quietly ran an
# engine seven minor releases old. The chart job in CI cannot see this: it
# installs with `--set image.tag=ci`, so the default is never the thing
# under test. Hence a static check here.
chart=deploy/helm/wagon/Chart.yaml
got=$(grep -m1 '^appVersion:' "$chart" | cut -d'"' -f2)
[ "$want" = "$got" ] || note "$chart sets appVersion \"$got\", the default image tag" "$got"
got=$(grep -m1 '^version:' "$chart" | awk '{print $2}')
[ "$want" = "$got" ] || note "$chart sets chart version \"$got\"" "$got"

# And a direct check of the rendered default, when helm is available, so
# this survives a change to how the template picks the tag.
if command -v helm >/dev/null 2>&1; then
  rendered=$(helm template wagon "$(dirname "$(dirname "$chart")")/wagon" 2>/dev/null \
             | grep -oE 'ghcr\.io/wagonse/wagond:[0-9]+\.[0-9]+\.[0-9]+' | head -1 | cut -d: -f2)
  if [ -n "$rendered" ] && [ "$want" != "$rendered" ]; then
    note "a plain \`helm install\` renders wagond:$rendered" "$rendered"
  fi
fi

[ "$fail" -eq 0 ] || exit 1
echo "version pins (wagond, operator and the Helm chart): every one matches the workspace version, $want"

