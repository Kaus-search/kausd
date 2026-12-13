# Contributing

Issues and pull requests are welcome.

## The gate

Every change must pass these three, and CI runs them on every push:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all
```

The operator is a **separate cargo workspace**, so `cargo build -p kaus-operator`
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
cargo build --release --bin kausd --bin kausctl
./scripts/verify.sh --no-build

# Point it at binaries somewhere else.
KAUSD=/usr/local/bin/kausd KAUSCTL=/usr/local/bin/kausctl ./scripts/verify.sh --no-build
```

It picks its own ephemeral port and its own directory under `$TMPDIR`, kills the
server from an `EXIT`/`INT`/`TERM` trap, and cleans up after itself. Nothing it does
touches `./data` or port 8080, so it is safe to run while you have a `kausd` up. On
failure it keeps the server log at `$TMPDIR/kaus-verify-failed.log` and says so.

```bash
# The same, against the container image.
./scripts/verify-docker.sh
KAUS_IMAGE=kaus:dev ./scripts/verify-docker.sh --no-build
```

`verify-docker.sh` exits 0 with a `SKIP:` line when Docker is not reachable, so it
can sit in a pipeline that does not always have one.

## Benchmarking

Three loops, fastest first. **Never report a number from a single run on a busy
machine** — the interleaved A/B exists because the machine lies.

```bash
# Kaus against an older Kaus, interleaved. The fast loop for optimisation work.
cargo build --release --bin kausd --bin kaus-bench
./target/release/kaus-bench --kausd-bin ./target/release/kausd \
  --compare-bin /path/to/older/kausd --docs 50000 --reps 200

# One shape, with a profiler attached. Profile before you optimise:
# the guess has been wrong more than once, and it is written down each time.
./target/release/kaus-bench --kausd-bin ./target/release/kausd \
  --only agg_terms_keyword --attach-secs 30 --reps 4000

# The honest comparison, against OpenSearch in Docker. ~17 minutes.
./scripts/parity/run.sh full
```

`--print-cases` dumps every query shape as JSON so a case can be replayed by hand.

The query cookbook is generated from that same suite, so it cannot drift from what
CI runs. Regenerate it when you add a case:

```bash
cargo run -p kaus-parity --bin kaus-queries -- --out docs/queries.md
```

## Working on the dashboard

No build step: edit a file and reload the page.

```bash
cargo run --release --bin kausd -- --data-dir /tmp/kaus --addr 127.0.0.1:8080
# edit dashboard/js/views/search.js, reload
```

```
dashboard/
  index.html            the shell: header, tabs, main, status bar
  css/kaus.css          every colour as a `light-dark()` custom property
  js/app.js             theme, index picker, hash routing, status bar
  js/api.js             the HTTP client and the Prometheus text parser
  js/dom.js             element helpers, formatting, the JSON/expression highlighters
  js/editor.js          the editor: a textarea over a highlighted <pre>
  js/examples.js        the query, aggregation and analyzer libraries
  js/views/*.js         one module per view, each exporting `{ id, title, mount }`
```

A view is a module with `mount(root, ctx)`. `ctx` carries the selected index, a
cached `schema()`, `invalidate()`, `reloadIndices()`, `setIndex()` and `rerender()`.
Adding a view means adding the module, importing it in `app.js`, and adding a link
to the tab bar in `index.html`.

## Repository layout

```
crates/
  kaus-core        shared types and traits — the contract between every crate
  kaus-schema      schema definition, validation, registry
  kaus-analysis    Unicode tokenisers, filters, analyzer registry
  kaus-index       Tantivy wrapper: writer, commit cadence, atomic reader swap
  kaus-counters    in-place counter store
  kaus-docstore    versioned document store
  kaus-expr        the expression language
  kaus-query       query AST to Tantivy queries
  kaus-collect     collectors, collapse, aggregations, cursors
  kaus-ingest      write-ahead log, shared log, and the single writer
  kaus-snapshot    consistent snapshot and restore
  kaus-api         HTTP API and named queries
  kaus-server      the kausd binary
  kaus-cli         kausctl
  kaus-parity      differential + benchmark harness, kaus-bench, kaus-queries
operator/          Kubernetes operator (KausCluster CRD) — its own workspace
deploy/helm/kaus/  Helm chart
```

[`SPEC.md`](SPEC.md) is the source of truth for behaviour. If a change makes the
code disagree with it, one of the two is wrong — say which in the pull request.
