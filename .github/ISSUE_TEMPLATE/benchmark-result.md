---
name: Benchmark result
about: A comparison run on hardware that is not the maintainer's laptop
title: "Benchmark: <your CPU>, <n> cores"
labels: benchmark
---

Every published number in `docs/comparison.md` comes from one laptop, which is
the weakest possible basis for a performance claim. This is how that gets
fixed. **A result that disagrees with the published table is the most useful
kind**, so please post it rather than assuming you ran it wrong.

## How

Needs Docker (it starts a real OpenSearch) and [k6](https://k6.io). No Rust
knowledge, and it builds nothing — point it at a `kausd` binary from
[releases](https://github.com/Kaus-search/kausd/releases).

```bash
python3 scripts/compare-hardened.py ./kausd /tmp/out
```

It prints a block between `--- copy from here ---` and `--- to here ---` that
already carries your CPU, core count, RAM and version. Paste it below.

## Your result

<!-- paste the block here, and fill in the disk type -->

## Anything odd?

<!-- Optional. A warm/cold machine, a laptop on battery, a noisy VM
     neighbour, a container CPU limit — all worth saying, and all things
     that would otherwise look like a real difference. -->
