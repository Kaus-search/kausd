# Contributing

Issues and pull requests are welcome.

## Where to start

If you want to help and do not have something specific in mind, the issues
labelled [`good first issue`](https://github.com/wagondb/wagondb/labels/good%20first%20issue)
are the ones with a known shape: each says what the problem is, where the
code lives, and how you would know you had fixed it. The ones labelled
[`help wanted`](https://github.com/wagondb/wagondb/labels/help%20wanted)
are larger and less decided.

Three kinds of contribution are worth more here than their size suggests:

- **Telling us a measurement is wrong.** The performance claims in
  [docs/comparison.md](docs/comparison.md) are from one machine. If you run
  `scripts/compare-hardened.py` and get a materially different answer, that
  is a valuable issue even with no patch attached. A published number that
  nobody can reproduce is worse than no number.
- **Telling us the documentation lies.** This repository has more prose than
  most, and prose rots faster than code. A pull request that deletes a
  sentence which stopped being true is a good pull request.
- **Using it and saying what broke.** There are no production users yet. The
  first few bug reports from real workloads are worth more than any feature.

## A note on how this code is written

The comments here explain *why*, not *what* — the trade that was made, what
was rejected, and what breaks if you change it back. If you add a comment
that restates the line below it, a reviewer will ask you to delete it. If
you change behaviour a comment justifies, change the comment in the same
commit.

Tests follow one rule worth stating: **break your fix on purpose and watch
the test fail.** A test that passes whether or not the code is right is
worse than no test, because it stops anyone else from looking. Several tests
in this repository exist in their current form only because the first
version of them passed against deliberately broken code.

## The gate

Every change must pass these three, and CI runs them on every push:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all
```

### A faster test run

`cargo test` compiles every test target and then runs the resulting binaries
**one at a time**. Each binary threads its own tests, but this workspace has 61
of them and the longest takes 11 seconds, so the suite sums to 91s of work and
spends 95s of wall clock leaving most of a ten-core machine idle. Cargo has no
flag for running the binaries concurrently
([rust-lang/cargo#5609](https://github.com/rust-lang/cargo/issues/5609)).

```bash
./scripts/test-parallel.sh                 # 50s instead of 95s, same 1335 tests
./scripts/test-parallel.sh -p wagon-query  # cargo arguments pass through
JOBS=4 ./scripts/test-parallel.sh          # fewer at once
NO_DOCTESTS=1 ./scripts/test-parallel.sh   # skip the doctest pass
```

It asks cargo for the test executables it built and runs them across the
machine, then runs the doctests in a second pass, because `--no-run` does not
build those and a runner that forgets them quietly tests eight fewer things
than it claims. Output is captured per binary and only failures are reprinted;
the exit status is non-zero if any binary failed.

[`cargo-nextest`](https://nexte.st) does this properly, with retries,
per-test timeouts and JUnit output. It is worth installing
(`cargo install cargo-nextest --locked`) and the script exists so that a clone
with nothing but cargo still gets the parallelism. CI uses nextest; the script
is for a clone that has only cargo.

Neither runs doctests -- `--no-run` does not build them and nextest has no
interface for them -- so both follow up with `cargo test --doc`. A test runner
that quietly stops checking a category is worse than a slow one.

### When the suite outgrows this

CI jobs run in parallel, so the wall clock is the slowest job, not the sum.
Today that is the chart-on-a-cluster job at 8.2 minutes; `fmt, clippy, test`
is 3.7. **Tests can roughly double before they are what you wait for**, and
adding tests until then costs nothing in CI time.

When they do become the slowest job, split them across runners rather than
making any one of them faster -- nextest partitions a suite by design:

```yaml
strategy:
  matrix: { shard: [1, 2, 3, 4] }
steps:
  - run: cargo nextest run --workspace --partition count:${{ matrix.shard }}/4
```

That is linear in runners and needs no new build system. Reach for Bazel or
Buck2 when the argument is one those cannot answer -- caching *test results*
across commits so unchanged targets never re-run, or sharing a build cache
between machines. Both are real, and neither is what a 9-minute CI needs;
`crate_universe` over 420 locked dependencies is a standing cost to weigh
against whatever it buys.

The operator is a **separate cargo workspace**, so `cargo build -p wagon-operator`
from the repository root will tell you no such package exists:

```bash
cd operator && cargo test && cargo clippy --all-targets -- -D warnings
```

CI also runs the differential suite against a real OpenSearch, a real Kafka broker
and a real S3 server. The things worth getting right here are the ones that only
break against the real thing: an S3 client built with `AmazonS3Builder::new()`
passes every in-process test and cannot reach a bucket.

## End-to-end verification

`scripts/verify.sh` exercises every feature in the README against a real server —
it is the script that catches what unit tests agree with each other about.

```bash
# Everything, from a clean checkout. Builds first.
./scripts/verify.sh

# Against binaries you already built.
cargo build --release --bin wagond --bin wagonctl
./scripts/verify.sh --no-build

# Point it at binaries somewhere else.
WAGOND=/usr/local/bin/wagond WAGONCTL=/usr/local/bin/wagonctl ./scripts/verify.sh --no-build
```

It picks its own ephemeral port and its own directory under `$TMPDIR`, kills the
server from an `EXIT`/`INT`/`TERM` trap, and cleans up after itself. Nothing it does
touches `./data` or port 8080, so it is safe to run while you have a `wagond` up. On
failure it keeps the server log at `$TMPDIR/wagon-verify-failed.log` and says so.

```bash
# The same, against the container image.
./scripts/verify-docker.sh
WAGON_IMAGE=wagon:dev ./scripts/verify-docker.sh --no-build
```

`verify-docker.sh` exits 0 with a `SKIP:` line when Docker is not reachable, so it
can sit in a pipeline that does not always have one.

## Benchmarking

Three loops, fastest first. **Never report a number from a single run on a busy
machine** — the interleaved A/B exists because the machine lies.

```bash
# Wagon against an older Wagon, interleaved. The fast loop for optimisation work.
cargo build --release --bin wagond --bin wagon-bench
./target/release/wagon-bench --wagond-bin ./target/release/wagond \
  --compare-bin /path/to/older/wagond --docs 50000 --reps 200

# One shape, with a profiler attached. Profile before you optimise:
# the guess has been wrong more than once, and it is written down each time.
./target/release/wagon-bench --wagond-bin ./target/release/wagond \
  --only agg_terms_keyword --attach-secs 30 --reps 4000

# The honest comparison, against OpenSearch in Docker. ~17 minutes.
./scripts/parity/run.sh full
```

`--print-cases` dumps every query shape as JSON so a case can be replayed by hand.

The query cookbook is generated from that same suite, so it cannot drift from what
CI runs. Regenerate it when you add a case:

```bash
cargo run -p wagon-parity --bin wagon-queries -- --out docs/queries.md
```

## Working on the dashboard

No build step: edit a file and reload the page.

```bash
cargo run --release --bin wagond -- --data-dir /tmp/wagon --addr 127.0.0.1:8080
# edit dashboard/js/views/search.js, reload
```

`scripts/dashboard-check.mjs` drives it in a real browser against a running
`wagond`, and CI runs it. Its header says how.

```
dashboard/
  index.html            the shell: header, tabs, main, status bar
  css/wagon.css         every colour as a `light-dark()` custom property
  js/app.js             theme, index picker, hash routing, status bar
  js/api.js             the HTTP client and the Prometheus text parser
  js/dom.js             element helpers, formatting, the JSON/expression highlighters
  js/editor.js          the editor: a textarea over a highlighted <pre>
  js/session.js         what a view remembers, kept apart per index
  js/examples.js        the query, aggregation and analyzer libraries
  js/views/*.js         one module per view, each exporting `{ id, title, mount }`
```

A view is a module with `mount(root, ctx)`. `root` is a node of its own, detached
when the view is left, so `root.isConnected` is how a view with a timer knows to stop. `ctx` carries the selected index, a
cached `schema()`, `invalidate()`, `reloadIndices()`, `setIndex()` and `rerender()`.
Adding a view means adding the module, importing it in `app.js`, and adding a link
to the tab bar in `index.html`.

## Repository layout

```
crates/
  wagon-core       shared types and traits — the contract between every crate
  wagon-schema     schema definition, validation, registry
  wagon-analysis   Unicode tokenisers, filters, analyzer registry
  wagon-index      Tantivy wrapper: writer, commit cadence, atomic reader swap
  wagon-counters   in-place counter store
  wagon-docstore   versioned document store
  wagon-expr       the expression language
  wagon-query      query AST to Tantivy queries
  wagon-collect    collectors, collapse, aggregations, cursors
  wagon-ingest     write-ahead log, shared log, and the single writer
  wagon-snapshot   consistent snapshot and restore
  wagon-api        HTTP API and named queries
  wagon-server     the wagond binary
  wagon-cli        wagonctl
  wagon-parity     differential + benchmark harness, wagon-bench, wagon-queries
operator/          Kubernetes operator (WagonCluster CRD) — its own workspace
deploy/helm/wagon/  Helm chart
```

[`SPEC.md`](SPEC.md) is the source of truth for behaviour. If a change makes the
code disagree with it, one of the two is wrong — say which in the pull request.
