# `scripts/parity`

Everything the `wagon-parity` differential harness needs to bring OpenSearch up
locally.

| File | What it is |
|---|---|
| `docker-compose.yml` | Single-node OpenSearch 2.17.1, security plugin disabled, demo config not installed. The harness runs `docker compose up -d` against this itself unless you pass `--no-manage-opensearch`. |
| `thresholds.json` | The pass/fail rules, as data. Pass it with `--thresholds` so a CI gate can be tightened without editing Rust. |
| `run.sh` | Build both binaries and run the harness. `run.sh quick` or `run.sh full`. |

`wagon-parity` is the honest comparison and it needs Docker and about seventeen
minutes. For optimisation work that is the wrong loop to sit in: use `wagon-bench`,
which runs the same corpus and the same query shapes against Wagon alone, and with
`--compare-bin` against a second Wagon binary **interleaved** — both answering each
case alternately so a noisy machine hits both. See
[`docs/benchmarks.md`](../../docs/benchmarks.md).
| `.opensearch-data/`, `.opensearch-logs/` | Created at run time, gitignored. |

## Why the compose file looks the way it does

- **1 shard, 0 replicas** is set by the harness when it creates the index, not
  here. It is the fairest configuration available for a BM25 comparison
  against an engine that computes IDF globally. See `docs/benchmarks.md`.
- **Security plugin disabled.** This is a local benchmark rig. Do not copy it
  anywhere that faces a network.
- **`/tmp` on tmpfs, index and logs bind-mounted to the host.** Named volumes
  live inside the Docker VM's disk image, which on a developer machine is
  often the thing that is full. A full VM disk stops OpenSearch during boot
  with a `No space left on device` out of `createTempDirectory`, which looks
  nothing like a disk problem. Host paths also mean `docker compose down -v`
  cannot silently discard an index you were still measuring.

## If OpenSearch will not start

```bash
docker compose -f scripts/parity/docker-compose.yml logs --tail 50
docker run --rm --entrypoint df opensearchproject/opensearch:2.17.1 -h
```

The harness polls `_cluster/health` for green or yellow rather than sleeping a
fixed interval, and gives up with a message rather than benchmarking half a
cluster. It will not produce a comparison it could not measure.
