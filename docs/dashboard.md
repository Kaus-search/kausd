# The Kaus Dashboard

A web UI for operating one Kaus node: health and replay state, schemas, a search
explorer, a ranking playground, counters, aggregations, the analyzer, documents
and snapshots.

It is plain HTML, CSS and ES modules. There is no build step, no npm, no
bundler and nothing fetched from a CDN at runtime, so it works on an air-gapped
machine and a Rust project does not acquire a Node toolchain to ship its UI.

```
http://localhost:8080/          the dashboard
http://localhost:8080/v1/...    the API, unchanged
```

## Running it

The dashboard is on by default and served from `./dashboard` relative to the
server's working directory:

```bash
cargo build --release --bin kausd
./target/release/kausd --data-dir /var/lib/kaus        # http://localhost:8080/
```

| Flag | Environment | Default | Meaning |
|---|---|---|---|
| `--dashboard=true\|false` | `KAUS_DASHBOARD` | `true` | Serve the dashboard at all. |
| `--dashboard-dir <path>` | `KAUS_DASHBOARD_DIR` | `./dashboard` | Where the static assets live. |

```bash
kausd --dashboard=false                      # API only; `/` is the API's JSON 404
kausd --dashboard-dir /opt/kaus/dashboard    # assets somewhere else
```

If the directory is missing, the server says so at `/` — which file it wanted,
which directory it looked in, the working directory it resolved against, and the
two flags — instead of serving a 404 wall. The API is unaffected.

## How the assets are served

`crates/kaus-api/src/dashboard.rs` reads the files off disk per request.
`rust-embed` is **not** used: it is not in `Cargo.lock`, and the brief was to add
no dependency for this. The consequence is the one you would expect — the
`dashboard/` directory has to travel with the binary:

- `cargo run`/`cargo build` from the repository root already works, because the
  working directory is the repository root.
- The Docker image does **not** currently carry it. `Dockerfile` copies `crates`
  and `examples` only, and `WORKDIR` is `/var/lib/kaus`, so a container serves
  the "assets not found" page at `/`. Adding `COPY dashboard /usr/share/kaus/dashboard`
  to the runtime stage and `ENV KAUS_DASHBOARD_DIR=/usr/share/kaus/dashboard`
  fixes it; that file is outside this change's remit, so it has been left alone.

Responses are `cache-control: no-store`. The assets are tens of kilobytes off
local disk, and the alternative is an operator editing a file and being served
the old one because the response carried no validator.

### Routing

`kaus_api::router` wraps `kaus_api::routes::router` (which is also exported as
`api_router`) and adds two routes:

```
GET /             -> dashboard/index.html
GET /{*path}      -> dashboard/{path}
```

Axum's router prefers the more specific route, so every API path still reaches
its own handler. A path under an API prefix — `v1`, `healthz`, `readyz`,
`metrics`, `openapi.yaml` — that matched no API route gets the same JSON
envelope it always did:

```console
$ curl -s localhost:8080/v1/nope
{"error":{"type":"not_found","message":"no such route"}}
```

Path traversal is refused before touching the filesystem: `..`, absolute paths
and Windows prefixes are rejected outright.

The dashboard routes are added after the metrics middleware, so asset requests
do not appear in `/metrics`. Only API calls are counted, which is what the
request-rate panel on the Overview is measuring.

### Configuration seam, stated plainly

`DashboardConfig::from_process` reads the flags from the process's own command
line and environment rather than being handed a value by `kaus-server`. The
flags are declared on `kausd`'s `Config` so `--help` documents them and clap
validates them, but `Config` is not threaded into `kaus_api::router`, which
takes only `AppState`. Both forms work (`--dashboard-dir=X`, `--dashboard-dir X`,
`KAUS_DASHBOARD_DIR=X`), and the parsing is unit-tested in `dashboard.rs`. If
the dashboard ever grows settings worth plumbing properly, the right fix is a
field on `AppState`.

## The views

| View | What it is for |
|---|---|
| **Overview** | `/healthz`, `/readyz` and the replay state, per-index doc / doc-store / counter-row counts, committed vs last offset, the checkpoint offsets a restart would replay from, and request rate, latency quantiles and write counts scraped from `/metrics`. |
| **Indices** | The declared schema — every field, its type, whether it is `fast`, and the counters with their defaults — plus the stats. Create an index by pasting or uploading a schema; delete one by typing its name. |
| **Search** | A JSON editor with hand-rolled highlighting, a library of one-click examples built from the live schema, and a results table with id, score, sort values and source. Collapse inner hits render nested under their group. `took_ms`, the round trip and `timed_out` are always shown. |
| **Ranking** | The expression editor. Run it, edit it, run it again, and every hit is shown with where it was, where it is, the score delta and how far it moved. Rank features are insertable snippets with their formulas. |
| **Counters** | Read a document's counters, stage and apply ops, and run the demonstration: score a document, bump a counter, score it again, and see the score and the rank change while the doc-store version and the indexed-document count do not. |
| **Aggregations** | Build terms / range / cardinality / value_count / stats / filter aggregations; results as tables plus bar charts drawn as inline SVG. `cardinality` is labelled exact wherever it appears. |
| **Analyzer** | `_analyze` with token chips, positions and byte offsets, the input marked up with each token's span, and multilingual samples: Telugu, Tamil, Kannada, Malayalam, Hindi, English and a mixed one. |
| **Documents** | Get, mget, index, field-level update and delete, with `?refresh=` and the `if_version` precondition for create-if-absent and compare-and-set. The doc-store version is shown on every read. |
| **Snapshots** | `POST /v1/_snapshot`, the id it returns, and the current checkpoint offsets against each index's last offset. |

### Conventions

- **Errors are shown verbatim.** Every failure renders the status, the
  `error.type`, the `error.message` and the raw response body. Nothing is
  swallowed and nothing is paraphrased.
- **Cmd/Ctrl+Enter** runs the query in any editor.
- **Themes** follow `prefers-color-scheme`; the toggle cycles auto → light →
  dark and is kept in `localStorage`. Colour for state (ready, error, warning)
  is kept separate from the accent colour used for things you can click.
- **Phone width** works without horizontal page scroll; tables and editors
  scroll inside their own container.
- The status bar reports the last API call: status, method, path and duration.

## Things the API made awkward

Reported, not worked around in other crates:

1. **There is no counter read route.** `POST _counters` writes them; nothing
   reads them. The Counters view reads them with a search that puts each counter
   in a `sort: _expr` key and reads the values back out of `sort_values`:

   ```json
   { "query": { "type": "term", "field": "id", "value": "p1" },
     "size": 1, "source": [],
     "sort": [ { "field": "_expr", "expr": "counter(\"likes\")" },
               { "field": "_expr", "expr": "size(counter(\"liked_by\"))" } ] }
   ```

   This works, but it only reaches documents that are in the *searchable* index,
   and an `i64_set` cannot be read at all — an array is not a sort value, so the
   view shows `size()` and says so. A `GET /v1/indices/{index}/_counters/{id}`
   would make this view honest and the demonstration shorter.

2. **`_id` is documented as a sort key but rejected.** `openapi.yaml` says a
   `SortKey.field` may be "a field name, `_score`, `_id`, or `_expr`", and
   `kaus_core::search::SortKey` says "`_score`, or `_expr`". The engine agrees
   with the latter:

   ```console
   $ curl -sXPOST localhost:8080/v1/indices/posts/_search \
       -d '{"query":{"type":"match_all"},"sort":[{"field":"_id"}]}'
   {"error":{"type":"schema","message":"schema error: field \"_id\" is not declared in index \"posts\""}}
   ```

   The dashboard's examples use the schema's own id field instead, and only when
   it is declared `fast`. Either the engine should accept `_id` or `openapi.yaml`
   should stop promising it.

3. **Opening a cursor is `"cursor": ""`.** The response only carries a cursor if
   the request already had one, so the first page of a paged iteration has to
   send an empty string. That is reasonable but undocumented; `openapi.yaml`
   describes `cursor` without saying how to open one.

4. **`case_insensitive` needs `"lowercase": true` on the field.** Asking for it
   on any other keyword field is a 400. The error message says exactly what to
   do, which is good; the examples only offer it where the schema allows it.

5. **Named queries are listed but not editable here.** `GET /v1/q` and
   `PUT /v1/q/{name}` exist; the dashboard does not yet have a view for them.

## Working on it

There is no build step, so editing a file and reloading the page is the whole
loop:

```bash
cargo run --release --bin kausd -- --data-dir /tmp/kaus --addr 127.0.0.1:8080
# edit dashboard/js/views/search.js, reload
```

Layout:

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

A view is a module with `mount(root, ctx)`. `ctx` carries the selected index,
a cached `schema()`, `invalidate()`, `reloadIndices()`, `setIndex()` and
`rerender()`. Adding a view means adding the module, importing it in `app.js`
and adding a link to the tab bar in `index.html`.
