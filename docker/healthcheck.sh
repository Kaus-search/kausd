#!/bin/sh
# Resolve the port wagond is really listening on, then probe /healthz there.
#
# The obvious one-liner is wrong:
#
#     curl -fsS "http://127.0.0.1:${WAGON_ADDR##*:}/healthz"
#
# `--addr` wins over `WAGON_ADDR` (clap, crates/wagon-server/src/config.rs), so
# a container started with `--addr 0.0.0.0:9200` keeps WAGON_ADDR at its image
# default and the check probes 8080 forever. The container then serves every
# request perfectly while Docker reports it unhealthy -- and an orchestrator
# that believes the healthcheck takes it out of service.
#
# So resolve it in the same order the server does. wagond is PID 1 here, and
# its argv is readable, which is the only place the flag exists.
set -eu

port=""

if [ -r /proc/1/cmdline ]; then
  # NUL-separated argv. Both spellings: `--addr 1.2.3.4:9200` and `--addr=...`.
  addr=$(tr '\0' '\n' < /proc/1/cmdline | awk '
    /^--addr=/        { sub(/^--addr=/, ""); print; exit }
    found             { print; exit }
    /^--addr$/        { found = 1 }
  ')
  [ -n "${addr:-}" ] && port="${addr##*:}"
fi

# No flag: the environment, then the compiled-in default.
if [ -z "$port" ]; then
  addr="${WAGON_ADDR:-0.0.0.0:8080}"
  port="${addr##*:}"
fi

# A bare port, or an address that parsed to nothing, both land back on 8080
# rather than producing a URL that cannot be right.
case "$port" in
  ''|*[!0-9]*) port=8080 ;;
esac

exec curl -fsS -o /dev/null "http://127.0.0.1:${port}/healthz"
