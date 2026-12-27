#!/usr/bin/env bash
# Run the test suite across cores instead of one binary at a time.
#
# `cargo test` compiles every test target and then runs the resulting
# binaries strictly in sequence. Each binary threads its own tests, but a
# suite of 61 binaries where the longest takes 11s spends most of its wall
# clock with the machine idle: the suite summed to 91s of work and took 95s
# of wall time on ten cores.
#
# cargo has no flag for this (rust-lang/cargo#5609). cargo-nextest solves it
# properly and is worth installing. This script needs nothing that is not
# already here: ask cargo for the test executables it built, then run them
# at once.
#
#   scripts/test-parallel.sh                 # whole workspace
#   scripts/test-parallel.sh -p wagon-query  # cargo args pass through
#   JOBS=4 scripts/test-parallel.sh          # fewer at a time
#
# Exit status is non-zero if any binary failed, and every failing binary's
# output is reprinted at the end -- interleaving live output from sixty
# processes would be unreadable, so each one's output is captured and only
# the failures are shown.
#
# Doctests are run too, by cargo, in a second pass. `--no-run` does not build
# them, so a runner that only executes the binaries cargo hands it silently
# skips every one: this suite has eight, and the first version of this script
# reported 1327 where `cargo test` reported 1335.

set -uo pipefail

JOBS="${JOBS:-$( (sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null) || echo 4 )}"
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT

echo "building test binaries..."
# Not `mapfile`: macOS ships bash 3.2, where it does not exist.
cargo test "$@" --no-run --message-format=json 2>/dev/null |
  python3 -Ic '
import sys, json
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("profile", {}).get("test") and m.get("executable"):
        print(m["executable"])
' > "$OUT/bins"
built=${PIPESTATUS[0]}

COUNT=$(wc -l < "$OUT/bins" | tr -d " ")
# Not only when there are none: a build that stops half way, on an error or a
# full disk, leaves some, and running those alone would report a pass.
if [ "$built" -ne 0 ] || [ "$COUNT" -eq 0 ]; then
  echo "the tests did not all build" >&2
  cargo test "$@" --no-run
  exit 1
fi

echo "running $COUNT test binaries, $JOBS at a time"
start=$(date +%s)

xargs < "$OUT/bins" -P "$JOBS" -I {} bash -c '
  bin="$1"; out="$2/$(echo "$1" | md5 -q 2>/dev/null || echo "$1" | md5sum | cut -d" " -f1)"
  if "$bin" --test-threads=2 > "$out.log" 2>&1; then
    printf "."
  else
    printf "F"
    echo "$bin" >> "$2/failed"
  fi
' _ {} "$OUT"

echo
elapsed=$(( $(date +%s) - start ))

passed=$(cat "$OUT"/*.log 2>/dev/null | grep -hoE '^test result: ok\. [0-9]+ passed' | awk '{s+=$4} END{print s+0}')
failed=$(cat "$OUT"/*.log 2>/dev/null | grep -hoE '[0-9]+ failed' | awk '{s+=$1} END{print s+0}')

# Doctests: cargo only, and it compiles each one, so this is the slow part of
# a fast run. Skip it with NO_DOCTESTS=1 while iterating on a single crate.
doc_passed=0
if [ "${NO_DOCTESTS:-0}" != "1" ]; then
  echo "running doctests..."
  if cargo test "$@" --doc > "$OUT/doc.log" 2>&1; then
    doc_passed=$(grep -hoE '^test result: ok\. [0-9]+ passed' "$OUT/doc.log" | awk '{s+=$4} END{print s+0}')
  else
    echo "=== doctests failed ==="
    grep -E '^(test .*FAILED|failures:|----)' -A 6 "$OUT/doc.log" | head -40
    touch "$OUT/failed"
    doc_passed=$(grep -hoE '^test result: ok\. [0-9]+ passed' "$OUT/doc.log" | awk '{s+=$4} END{print s+0}')
    failed=$(( failed + $(grep -hoE '[0-9]+ failed' "$OUT/doc.log" | awk '{s+=$1} END{print s+0}') ))
  fi
  passed=$(( passed + doc_passed ))
  elapsed=$(( $(date +%s) - start ))
fi

if [ -f "$OUT/failed" ]; then
  echo
  echo "=== output of each binary that failed ==="
  while read -r bin; do
    key=$(echo "$bin" | md5 -q 2>/dev/null || echo "$bin" | md5sum | cut -d' ' -f1)
    echo "--- $bin"
    grep -E '^(test .*FAILED|failures:|----)' -A 6 "$OUT/$key.log" | head -40
  done < "$OUT/failed"
  echo
  echo "$passed passed, $failed failed, in ${elapsed}s"
  exit 1
fi

echo "$passed passed ($doc_passed of them doctests), 0 failed, in ${elapsed}s"
