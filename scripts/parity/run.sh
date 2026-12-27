#!/usr/bin/env bash
# Run the wagon-parity differential harness end to end.
#
#   scripts/parity/run.sh quick     # demo corpus, CI-friendly
#   scripts/parity/run.sh full      # the real benchmark, writes docs/benchmarks.md
#
# Any further arguments are passed through to wagon-parity.
set -euo pipefail

mode="${1:-full}"
shift || true

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target="${CARGO_TARGET_DIR:-$root/target}"

echo "==> building wagond and wagon-parity"
(cd "$root" && cargo build --release --bin wagond --bin wagon-parity)

case "$mode" in
  quick) args=(--quick) ;;
  full)  args=(--full --docs 50000) ;;
  *) echo "usage: $0 [quick|full] [extra wagon-parity flags...]" >&2; exit 2 ;;
esac

echo "==> running the harness (it brings OpenSearch up itself and waits for cluster health)"
exec "$target/release/wagon-parity" \
  "${args[@]}" \
  --wagond-bin "$target/release/wagond" \
  --thresholds "$root/scripts/parity/thresholds.json" \
  "$@"
