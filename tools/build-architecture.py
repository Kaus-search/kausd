#!/usr/bin/env python3
"""Build site/architecture/: the picture-first explanation of how Wagon works.

The existing docs/ pages are reference: correct, dense, and useless to
somebody who does not already know what a segment is. These pages are the
other thing -- one diagram per idea, a caption that states the claim, and as
few words as the idea survives.

Run: python3 tools/build-architecture.py
"""
import os, pathlib, html

VERSION = "1.7.0"
REPO = "https://github.com/wagonse/wagon"
OUT = pathlib.Path("site/architecture")

HEAD = """<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} &middot; Wagon architecture</title>
<meta name="description" content="{desc}">
<link rel="icon" href="../img/favicon-32.png" sizes="32x32">
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Manrope:wght@400;500;600;700;800&family=Geist+Mono:wght@400;500;600&display=swap">
<link rel="stylesheet" href="../style.css">
<link rel="stylesheet" href="arch.css">
</head>
<body>
<a class="skip" href="#main">Skip to content</a>
<header class="nav">
  <div class="wrap nav-inner">
    <a class="brand" href="../"><img src="../img/wagon-mark-dark.svg" alt="" width="26" height="26"><span>wagond</span></a>
    <nav class="nav-links" aria-label="Sections">
      <a href="../#why">Why</a>
      <a href="../#numbers">Numbers</a>
      <a href="./" aria-current="page">Architecture</a>
      <a href="../docs/">Docs</a>
    </nav>
    <div class="nav-right">
      <a class="ver" href="{repo}/releases">v{version}</a>
      <a class="btn btn-ghost" href="{repo}">GitHub</a>
    </div>
  </div>
</header>
<main id="main" class="arch">
<nav class="arch-crumb" aria-label="Breadcrumb"><a href="./">Architecture</a> <span>/</span> {title}</nav>
"""

FOOT = """
<nav class="arch-next" aria-label="Next">{nextlinks}</nav>
</main>
<footer class="foot">
  <div class="wrap">
    <p class="foot-fine">Apache-2.0 &middot; v{version} &middot; Rust and Tantivy</p>
  </div>
</footer>
</body>
</html>
"""

def page(slug, title, desc, body, nextlinks=""):
    OUT.mkdir(parents=True, exist_ok=True)
    doc = (HEAD.format(title=html.escape(title), desc=html.escape(desc),
                       version=VERSION, repo=REPO)
           + body
           + FOOT.format(nextlinks=nextlinks, version=VERSION))
    (OUT / f"{slug}.html").write_text(doc)
    return slug

# ---------------------------------------------------------------------------
# Shared SVG pieces. currentColor everywhere, so the drawing follows the page
# into light or dark; one accent hue is reserved for the thing under
# discussion, never for decoration.
# ---------------------------------------------------------------------------

DEFS = """<defs>
<marker id="a" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
  <polygon points="0,1 9,5 0,9" fill="currentColor"/>
</marker>
<marker id="ah" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
  <polygon points="0,1 9,5 0,9" fill="#35baf3"/>
</marker>
</defs>"""

def fig(svg, caption, label, w, h):
    return f"""<figure class="dia">
<svg role="img" aria-label="{html.escape(label)}" viewBox="0 0 {w} {h}" xmlns="http://www.w3.org/2000/svg">
{DEFS}
{svg}
</svg>
<figcaption>{caption}</figcaption>
</figure>"""

def box(x, y, w, h, title, sub="", accent=False):
    cls = "bx acc" if accent else "bx"
    t = f'<rect class="{cls}" x="{x}" y="{y}" width="{w}" height="{h}" rx="9"/>'
    if sub:
        t += f'<text class="bt" x="{x+w/2}" y="{y+h/2-4}" text-anchor="middle">{title}</text>'
        t += f'<text class="bs" x="{x+w/2}" y="{y+h/2+13}" text-anchor="middle">{sub}</text>'
    else:
        t += f'<text class="bt" x="{x+w/2}" y="{y+h/2+5}" text-anchor="middle">{title}</text>'
    return t

def arrow(x1, y1, x2, y2, label="", accent=False, dash=False, above=True):
    style = ' stroke="#35baf3"' if accent else ""
    d = ' stroke-dasharray="5 4"' if dash else ""
    m = "url(#ah)" if accent else "url(#a)"
    s = f'<line class="ar" x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" marker-end="{m}"{style}{d}/>'
    if label:
        mx, my = (x1+x2)/2, (y1+y2)/2
        dy = -8 if above else 16
        cls = "al acc-t" if accent else "al"
        s += f'<text class="{cls}" x="{mx}" y="{my+dy}" text-anchor="middle">{label}</text>'
    return s

# ---------------------------------------------------------------------------
# 1. What a search engine is, for somebody who has never used one
# ---------------------------------------------------------------------------

def p_basics():
    svg = (
      '<text class="h" x="20" y="24">A database</text>'
      + box(20, 40, 150, 56, "WHERE name", "= &#39;Ravi Kumar&#39;")
      + arrow(170, 68, 240, 68, "exact")
      + box(240, 40, 150, 56, "1 row", "or none")
      + '<text class="n" x="20" y="124">It matches, or it does not.</text>'

      + '<text class="h" x="470" y="24">A search engine</text>'
      + box(470, 40, 150, 56, "ravi kumr", "misspelt", accent=True)
      + arrow(620, 68, 690, 68, "ranked", accent=True)
      + box(690, 40, 170, 56, "Ravi Kumar  0.91", "Ravi Kumari  0.44", accent=True)
      + '<text class="n" x="470" y="124">Everything matches a little.</text>'
      + '<text class="n" x="470" y="142">The score is the answer.</text>'
    )
    body = """<h1>What this thing actually is</h1>
<p class="lede">Start here if &ldquo;search engine&rdquo; and &ldquo;database&rdquo; sound like the same thing.</p>
""" + fig(svg,
    "A database answers <em>which rows match</em>. A search engine answers <em>which rows match best</em>, "
    "and that word <em>best</em> is the whole subject. Everything else on these pages exists to compute it quickly.",
    "A database returns rows that match exactly; a search engine returns rows ranked by a score",
    880, 160) + """
<h2>The three words you need</h2>
<div class="cards3">
  <div class="c"><b>Document</b><p>One thing you can search for. A user, a post, a product. In Wagon it is a JSON object.</p></div>
  <div class="c"><b>Index</b><p>A collection of documents of the same shape, plus the machinery that makes them findable.</p></div>
  <div class="c"><b>Score</b><p>A number per document per query. Higher means <em>better match</em>. Sorting by it is the result.</p></div>
</div>

<h2>Why not just use a database?</h2>
""" + fig(
      box(20, 30, 180, 50, "SELECT ... LIKE", "'%ravi%'")
      + arrow(200, 55, 290, 55, "every row")
      + box(290, 30, 170, 50, "60,000,000 rows", "scanned")
      + arrow(460, 55, 550, 55, "slow")
      + box(550, 30, 150, 50, "answer", "eventually")
      + box(20, 120, 180, 50, "match ravi", "", accent=True)
      + arrow(200, 145, 290, 145, "reads a list", accent=True)
      + box(290, 145-25, 170, 50, "inverted index", "“ravi” → [4, 19, 88]", accent=True)
      + arrow(460, 145, 550, 145, "fast", accent=True)
      + box(550, 120, 150, 50, "answer", "milliseconds", accent=True),
    "The top row is what a database does with a text search: look at every row and test it. "
    "The bottom row is what an index does: the word was written down once, with the list of documents "
    "that contain it, so the lookup skips straight there. This one idea is the reason search engines exist.",
    "A database scans every row; an inverted index jumps straight to a precomputed list",
    720, 190) + """
<p>That precomputed list is called an <b>inverted index</b> &mdash; inverted because instead of
document&nbsp;&rarr;&nbsp;words, it stores word&nbsp;&rarr;&nbsp;documents. Wagon does not implement one;
it uses <a href="https://github.com/quickwit-oss/tantivy">Tantivy</a>, a Rust library that does, in the same
way OpenSearch uses Lucene.</p>
"""
    return page("basics", "What this thing actually is", "A search engine explained for somebody who has only used databases.", body,
        '<a class="nx" href="search.html">Next: how a search runs &rarr;</a>')

# ---------------------------------------------------------------------------
# 2. A search, end to end
# ---------------------------------------------------------------------------

def p_search():
    stages = [
        ("HTTP", "POST /i/_search", "wagon-api"),
        ("Translate", "ES JSON → Wagon", "wagon-es"),
        ("Compile", "AST → Tantivy", "wagon-query"),
        ("Match", "which documents", "tantivy"),
        ("Score", "how good each is", "wagon-expr"),
        ("Collect", "top k + aggs", "wagon-collect"),
        ("Respond", "ES-shaped JSON", "wagon-api"),
    ]
    svg, x = "", 14
    for i, (t, s, crate) in enumerate(stages):
        acc = t in ("Match", "Score")
        svg += box(x, 46, 122, 58, t, s, accent=acc)
        svg += f'<text class="cr" x="{x+61}" y="124" text-anchor="middle">{crate}</text>'
        if i < len(stages) - 1:
            svg += arrow(x+122, 75, x+136, 75)
        x += 136
    svg += '<text class="n" x="14" y="24">One request, left to right. The two blue stages are where the time goes.</text>'
    body = """<h1>How a search runs</h1>
<p class="lede">Seven stages. You can hold all of them in your head.</p>
""" + fig(svg,
      "A search request crosses seven stages, each owned by one crate. <b>Match</b> finds the candidate "
      "documents; <b>Score</b> decides their order. Everything either side of those two is plumbing.",
      "A search request passes through seven stages from HTTP to response",
      980, 140) + """
<h2>Match and score are different jobs</h2>
<p>This is the distinction most people miss, and the rest of Wagon is organised around it.</p>
""" + fig(
      box(20, 34, 170, 54, "MATCH", "is this a candidate?")
      + '<text class="n" x="20" y="108">yes / no, per document</text>'
      + '<text class="n" x="20" y="128">uses the inverted index</text>'
      + '<text class="n" x="20" y="148">cheap, runs on millions</text>'
      + arrow(190, 61, 290, 61, "survivors")
      + box(290, 34, 170, 54, "SCORE", "how good is it?", accent=True)
      + '<text class="n" x="290" y="108">a number, per survivor</text>'
      + '<text class="n" x="290" y="128">reads stored values</text>'
      + '<text class="n" x="290" y="148">costly, runs on thousands</text>'
      + arrow(460, 61, 560, 61, "top k")
      + box(560, 34, 150, 54, "COLLECT", "keep the best"),
    "A filter answers yes or no and runs over everything. A score answers how-good and runs only over what "
    "survived. Putting an expensive test in the first column instead of the second is the most common way "
    "to make a search slow.",
    "Matching filters documents cheaply, scoring ranks the survivors expensively",
    730, 165) + """
<h2>Where your query body goes</h2>
<table class="t">
<thead><tr><th>You write</th><th>It becomes</th><th>Runs in</th></tr></thead>
<tbody>
<tr><td><code>{"term": {...}}</code></td><td>a Tantivy <code>TermQuery</code></td><td>Match</td></tr>
<tr><td><code>{"bool": {"filter": [...]}}</code></td><td>an intersection, unscored</td><td>Match</td></tr>
<tr><td><code>{"range": {...}}</code></td><td>a fast-field range scan</td><td>Match</td></tr>
<tr><td><code>{"script_score": {...}}</code></td><td>a compiled Wagon expression</td><td>Score</td></tr>
<tr><td><code>{"aggs": {...}}</code></td><td>a collector that sees every hit</td><td>Collect</td></tr>
</tbody></table>
"""
    return page("search", "How a search runs", "The seven stages a search request crosses, and why matching and scoring are different jobs.", body,
        '<a class="nx" href="basics.html">&larr; Basics</a><a class="nx" href="write.html">Next: how a write lands &rarr;</a>')

# ---------------------------------------------------------------------------
# 3. A write, end to end
# ---------------------------------------------------------------------------

def p_write():
    svg = (
      box(16, 40, 120, 52, "POST /_bulk", "your documents")
      + arrow(136, 66, 196, 66, "append", accent=True)
      + box(196, 40, 130, 52, "write-ahead log", "wagon-ingest", accent=True)
      + arrow(326, 66, 386, 66, "acked")
      + box(386, 24, 130, 40, "doc store", "the JSON")
      + box(386, 76, 130, 40, "counters", "fast numbers")
      + arrow(516, 44, 576, 44, "")
      + arrow(516, 96, 576, 96, "")
      + box(576, 40, 130, 52, "segment", "every 2s")
      + arrow(706, 66, 766, 66, "visible")
      + box(766, 40, 110, 52, "searchable", "")
      + '<text class="n" x="196" y="128">durable here —</text>'
      + '<text class="n" x="196" y="146">before it is searchable</text>'
    )
    body = """<h1>How a write lands</h1>
<p class="lede">The log is the point. Everything after it can be rebuilt.</p>
""" + fig(svg,
      "A document is durable the moment it reaches the <b>write-ahead log</b> &mdash; which is before it can be "
      "found by a search. The gap between those two moments is the refresh interval, about two seconds. "
      "If the process dies in between, the log replays and nothing is lost.",
      "A write goes to the log first, then to the stores, then becomes searchable after a refresh",
      890, 155) + """
<h2>Why writing is not the same as being findable</h2>
<p>A search engine cannot add one document to an inverted index cheaply &mdash; the list for every word in
it would have to be rewritten. So it batches: documents accumulate, and every couple of seconds a new
immutable <b>segment</b> is written containing all of them. Searching means searching every segment and
merging the results.</p>
""" + fig(
      '<text class="h" x="16" y="22">Segments accumulate</text>'
      + box(16, 36, 70, 44, "seg 1", "")
      + box(96, 36, 70, 44, "seg 2", "")
      + box(176, 36, 70, 44, "seg 3", "")
      + box(256, 36, 70, 44, "seg 4", "")
      + arrow(340, 58, 400, 58, "merge")
      + box(410, 36, 110, 44, "one segment", "", accent=True)
      + '<text class="n" x="16" y="104">more segments = slower search</text>'
      + '<text class="n" x="410" y="104">merging costs I/O</text>',
    "Each refresh writes a new segment, so segments pile up and every search must visit all of them. "
    "A background merge rewrites several into one. That is a constant trade between search speed and write cost, "
    "and it is why benchmark numbers taken before merging finishes are meaningless.",
    "Segments accumulate with each refresh and are periodically merged into fewer, larger ones",
    560, 120) + """
<h2>One writer per index</h2>
<p>Wagon allows exactly one writer per index. Not a limitation that was worked around &mdash; a decision.
Two writers mean two orderings, and two orderings mean the log cannot be replayed into a known state.
Reads scale across replicas; writes do not need to, because a single writer already saturates the disk
long before it saturates the CPU.</p>
<p class="meas">Measured: <b>60,000,000 documents</b> written in 56 minutes on a 32-core machine, holding
about <b>18,000&ndash;20,000 documents a second</b>, resident memory 4.9&nbsp;GB.
<a href="../docs/scale-testing.html">The run, in detail &rarr;</a></p>
"""
    return page("write", "How a write lands", "The write-ahead log, segments, refresh, and why there is one writer per index.", body,
        '<a class="nx" href="search.html">&larr; Search</a><a class="nx" href="storage.html">Next: where data lives &rarr;</a>')

# ---------------------------------------------------------------------------
# 4. Where data lives
# ---------------------------------------------------------------------------

def p_storage():
    svg = (
      '<text class="h" x="16" y="22">One document, stored four ways</text>'
      + box(16, 36, 180, 44, "{ “name”: “Ravi”,", "  “views”: 91 }")
      + arrow(196, 58, 250, 58, "")
      + box(260, 14, 180, 40, "inverted index", "“ravi” → this doc")
      + box(260, 62, 180, 40, "fast fields", "views = 91, columnar")
      + box(260, 110, 180, 40, "doc store", "the original JSON")
      + box(260, 158, 180, 40, "counters", "views, updated in place", accent=True)
      + '<text class="n" x="456" y="39">answers “who matches?”</text>'
      + '<text class="n" x="456" y="87">answers “what value?” fast</text>'
      + '<text class="n" x="456" y="135">returned in _source</text>'
      + '<text class="n acc-t" x="456" y="183">changes without reindexing</text>'
    )
    body = """<h1>Where the data lives</h1>
<p class="lede">The same document is written four times, because four questions need four shapes.</p>
""" + fig(svg,
      "Storing a document once would make three of the four questions slow. The inverted index finds it, "
      "fast fields read its numbers during scoring, the doc store returns it, and counters let a number "
      "change without rewriting any of the other three.",
      "One document is stored in an inverted index, fast fields, a doc store and counters",
      720, 212) + """
<h2>Counters: the part OpenSearch has no answer for</h2>
<p>A view count changes constantly. In OpenSearch, changing a field means reindexing the document:
read it, modify it, write a new version, mark the old one deleted, and eventually merge away the
tombstone. For a number that changes every few seconds on a million documents, that is the whole
machine doing nothing else.</p>
""" + fig(
      '<text class="h" x="16" y="20">OpenSearch: a counter change</text>'
      + box(16, 34, 92, 40, "read doc", "")
      + arrow(108, 54, 128, 54)
      + box(128, 34, 92, 40, "modify", "")
      + arrow(220, 54, 240, 54)
      + box(240, 34, 100, 40, "write new", "")
      + arrow(340, 54, 360, 54)
      + box(360, 34, 110, 40, "tombstone old", "")
      + arrow(470, 54, 490, 54)
      + box(490, 34, 92, 40, "merge", "later")
      + '<text class="h" x="16" y="108">Wagon: a counter change</text>'
      + box(16, 122, 160, 40, "add 1 to a slot", "", accent=True)
      + '<text class="n acc-t" x="190" y="147">no segment is touched</text>',
    "The top row is five steps and a deferred merge. The bottom is one in-place addition to a numeric slot "
    "that lives outside the segments entirely, which is why the segments do not have to be rewritten.",
    "Updating a counter in OpenSearch takes five steps; in Wagon it is one in-place addition",
    620, 180) + """
<p>The cost of that trade: a counter is a number, not a document field. It cannot be matched on with
<code>term</code>, and it is not in <code>_source</code>. It can be read during scoring, which is what it
is for. <a href="../docs/architecture.html">The storage layers in detail &rarr;</a></p>

<h2>Memory, measured</h2>
<p class="meas">At 60,000,000 documents: <b>4.9&nbsp;GB</b> resident after the load, <b>1.8&nbsp;GB</b> after a restart,
with 9&nbsp;GB of opportunistic page cache on a 125&nbsp;GB machine. There is no JVM heap to size, because
segments are memory-mapped and the operating system decides what stays in RAM.
<a href="../docs/memory.html">How memory behaves &rarr;</a></p>
"""
    return page("storage", "Where the data lives", "The four stores behind one document, and why counters exist.", body,
        '<a class="nx" href="write.html">&larr; Write</a><a class="nx" href="ranking.html">Next: how ranking works &rarr;</a>')

# ---------------------------------------------------------------------------
# 5. Ranking
# ---------------------------------------------------------------------------

def p_ranking():
    svg = (
      box(16, 50, 128, 50, "1,000,000", "documents")
      + arrow(144, 75, 210, 75, "filter", above=True)
      + box(210, 50, 128, 50, "12,000", "candidates")
      + arrow(338, 75, 404, 75, "score", accent=True, above=True)
      + box(404, 50, 128, 50, "12,000", "with numbers", accent=True)
      + arrow(532, 75, 598, 75, "sort + cut")
      + box(598, 50, 128, 50, "10", "returned")
      + '<text class="n" x="16" y="128">cheap, index-driven</text>'
      + '<text class="n acc-t" x="404" y="128">expensive, value-driven</text>'
    )
    body = """<h1>How ranking works</h1>
<p class="lede">A score is just arithmetic over values the document already has.</p>
""" + fig(svg,
      "The funnel is the whole performance story. Filtering is cheap and runs on everything; scoring is "
      "expensive and must run on as little as possible. Moving one condition from the second stage to the "
      "first is usually worth more than any amount of tuning.",
      "A million documents are filtered to twelve thousand candidates, scored, then cut to ten results",
      750, 140) + """
<h2>What a score is made of</h2>
""" + fig(
      box(16, 30, 150, 46, "text relevance", "BM25, from Tantivy")
      + box(16, 86, 150, 46, "field values", "views, price, age")
      + box(16, 142, 150, 46, "counters", "live numbers", accent=True)
      + box(16, 198, 150, 46, "parameters", "sent with the query")
      + arrow(166, 53, 250, 120)
      + arrow(166, 109, 250, 123)
      + arrow(166, 165, 250, 130, accent=True)
      + arrow(166, 221, 250, 137)
      + box(250, 100, 160, 56, "one expression", "evaluated per document", accent=True)
      + arrow(410, 128, 480, 128, "a number")
      + box(480, 104, 110, 48, "score", ""),
    "Four kinds of input, one expression, one number out. Wagon compiles that expression once per request "
    "and runs it per surviving document &mdash; it does not interpret a script per document, which is where "
    "a scripted score usually becomes slow.",
    "Text relevance, field values, counters and query parameters combine into one scoring expression",
    610, 258) + """
<h2>Two ways to write one</h2>
<table class="t">
<thead><tr><th></th><th>Painless</th><th>Wagon expression</th></tr></thead>
<tbody>
<tr><td>Looks like</td><td><code>return params.w * doc['views'].value;</code></td><td><code>param("w") * field("views")</code></td></tr>
<tr><td>Why</td><td>your OpenSearch scripts already exist</td><td>no translation layer</td></tr>
<tr><td>Loops</td><td>refused</td><td>not a concept</td></tr>
</tbody></table>
<p>Painless is accepted so an existing OpenSearch query body runs unchanged. It is <em>compiled</em> to a Wagon
expression, not interpreted &mdash; which is why the subset is real: <code>if/else</code>, ternaries, arithmetic,
<code>Math.*</code>, <code>doc[...]</code>, <code>params</code>, and nothing that loops.</p>

<h2>Why loops are refused</h2>
<p>Wagon compiles a script to a single expression evaluated once per document. An expression has nowhere
to put a loop. That is a real limit, and the error says so by name rather than failing at run time.
<a href="../docs/ranking-phases.html">Ranking phases in detail &rarr;</a></p>
"""
    return page("ranking", "How ranking works", "The scoring funnel, what a score is made of, and why scripts cannot loop.", body,
        '<a class="nx" href="storage.html">&larr; Storage</a><a class="nx" href="distribution.html">Next: more than one machine &rarr;</a>')

# ---------------------------------------------------------------------------
# 6. More than one machine
# ---------------------------------------------------------------------------

def p_distribution():
    # shards
    s1 = (
      '<text class="h" x="16" y="20">One index, four shards</text>'
      + box(16, 36, 150, 42, "shard 0", "docs 0,4,8&hellip;")
      + box(176, 36, 150, 42, "shard 1", "docs 1,5,9&hellip;")
      + box(336, 36, 150, 42, "shard 2", "docs 2,6,10&hellip;")
      + box(496, 36, 150, 42, "shard 3", "docs 3,7,11&hellip;")
      + '<text class="n" x="16" y="100">Which shard a document lands in is <tspan class="mono">hash(id) % 4</tspan>. No lookup table, no coordinator state.</text>'
      + '<text class="h" x="16" y="140">A query goes to all four and the answers are merged</text>'
      + box(281, 152, 110, 38, "query", "", accent=True)
      + arrow(300, 190, 166, 218, accent=True)
      + arrow(322, 190, 321, 218, accent=True)
      + arrow(350, 190, 476, 218, accent=True)
      + arrow(372, 190, 606, 218, accent=True)
      + box(96, 218, 140, 36, "top 10 here")
      + box(251, 218, 140, 36, "top 10 here")
      + box(406, 218, 140, 36, "top 10 here")
      + box(561, 218, 90, 36, "&hellip;")
      + arrow(336, 254, 336, 290)
      + box(251, 290, 170, 40, "the real top 10", "", accent=True)
    )

    # replicas
    s2 = (
      box(16, 36, 160, 56, "writer", "takes every write", accent=True)
      + arrow(176, 50, 266, 38, "stream")
      + arrow(176, 78, 266, 102, "stream", above=False)
      + box(266, 14, 160, 48, "replica", "serves reads")
      + box(266, 78, 160, 48, "replica", "serves reads")
      + '<text class="n" x="16" y="160">One writer per shard. Any number of readers.</text>'
      + '<text class="n" x="16" y="180">A replica that falls behind serves slightly old results;</text>'
      + '<text class="n" x="16" y="200">it never serves wrong ones.</text>'
    )

    body = """<h1>More than one machine</h1>
<p class="lede">Two separate ideas that get confused constantly: shards split the data, replicas copy it.</p>

<h2>Shards: cut the work up</h2>
""" + fig(s1,
      "A shard is a whole little index. Four shards means a query does a quarter of the work in four places at "
      "once &mdash; and it means the merge at the end has to be right. Wagon merges exactly: an aggregation over "
      "four shards returns the same number a single shard would have.",
      "An index split into four shards, each queried in parallel, their top-ten lists merged into one",
      700, 346) + """
<h2>Replicas: survive a machine</h2>
""" + fig(s2,
      "Writes go to one place; reads go anywhere. That is the whole model, and it is why there is no "
      "split-brain to resolve &mdash; two machines cannot both accept a write for the same shard.",
      "One writer streams to two replicas, both of which serve reads",
      620, 212) + """
<h2>Choosing a number</h2>
<table class="t">
<thead><tr><th>You want</th><th>Change</th><th>Cost</th></tr></thead>
<tbody>
<tr><td>faster single query</td><td>more shards</td><td>more merge work, more open files</td></tr>
<tr><td>more queries per second</td><td>more replicas</td><td>more machines, more disk</td></tr>
<tr><td>survive a machine dying</td><td>at least one replica</td><td>double the disk</td></tr>
<tr><td>more data than one disk</td><td>more shards</td><td>&mdash;</td></tr>
</tbody></table>
<p class="warn-note"><strong>Measured, not assumed:</strong> on one laptop, sharded writes currently run at
<strong>0.68&times;</strong> unsharded &mdash; splitting the work costs more than it saves until the shards are on
different machines. Shard because the data does not fit or the fan-out is real, not because four sounds better than one.</p>
<p><a href="../docs/sharding.html">Sharding &rarr;</a> &middot; <a href="../docs/replication.html">Replication &rarr;</a></p>
"""
    return page("distribution", "More than one machine", "Shards split the data; replicas copy it. What each one buys and what it costs.", body,
        '<a class="nx" href="ranking.html">&larr; Ranking</a><a class="nx" href="algorithms.html">Next: the algorithms &rarr;</a>')

# ---------------------------------------------------------------------------
# 7. The algorithms, one picture each
# ---------------------------------------------------------------------------

def p_algorithms():
    bm25 = (
      '<text class="h" x="16" y="20">Why &ldquo;the&rdquo; is worth nothing and &ldquo;tantivy&rdquo; is worth a lot</text>'
      + box(16, 40, 120, 40, "the", "in 1,000,000 docs")
      + arrow(136, 60, 206, 60)
      + box(206, 40, 120, 40, "score 0.01", "")
      + box(16, 94, 120, 40, "tantivy", "in 12 docs")
      + arrow(136, 114, 206, 114, accent=True)
      + box(206, 94, 120, 40, "score 9.4", "", accent=True)
      + '<text class="n" x="360" y="56">Rare word &rarr; high score.</text>'
      + '<text class="n" x="360" y="76">Many times in one document &rarr; higher,</text>'
      + '<text class="n" x="360" y="96">but with diminishing returns.</text>'
      + '<text class="n" x="360" y="116">Long document &rarr; discounted.</text>'
      + '<text class="n" x="360" y="136">That is all BM25 is.</text>'
    )

    hnsw = (
      '<text class="h" x="16" y="18">Layer 2 &mdash; a few nodes, long jumps</text>'
      + '<circle class="nd acc" cx="60" cy="42" r="7"/><circle class="nd" cx="300" cy="42" r="7"/><circle class="nd" cx="520" cy="42" r="7"/>'
      + '<line class="ar" x1="67" y1="42" x2="293" y2="42"/><line class="ar" x1="307" y1="42" x2="513" y2="42"/>'
      + '<text class="h" x="16" y="92">Layer 1 &mdash; more nodes, shorter jumps</text>'
      + ''.join(f'<circle class="nd" cx="{60+i*66}" cy="116" r="6"/>' for i in range(8))
      + ''.join(f'<line class="ar" x1="{66+i*66}" y1="116" x2="{120+i*66}" y2="116"/>' for i in range(7))
      + '<text class="h" x="16" y="166">Layer 0 &mdash; every vector</text>'
      + ''.join(f'<circle class="nd" cx="{40+i*26}" cy="190" r="4.5"/>' for i in range(21))
      + '<line class="ar" x1="60" y1="49" x2="60" y2="109" stroke-dasharray="4 4" marker-end="url(#a)"/>'
      + '<line class="ar" x1="60" y1="123" x2="60" y2="183" stroke-dasharray="4 4" marker-end="url(#a)"/>'
      + '<text class="n" x="92" y="216">Start at the top, greedily walk toward the query, drop a layer, repeat.</text>'
    )

    counters = (
      '<text class="h" x="16" y="20">A view count goes up. What has to happen?</text>'
      + '<text class="n" x="16" y="48">OpenSearch</text>'
      + box(16, 60, 104, 34, "read doc")
      + arrow(120, 77, 150, 77)
      + box(150, 60, 104, 34, "change it")
      + arrow(254, 77, 284, 77)
      + box(284, 60, 104, 34, "write doc")
      + arrow(388, 77, 418, 77)
      + box(418, 60, 118, 34, "old one dies")
      + arrow(536, 77, 566, 77)
      + box(566, 60, 104, 34, "merge later")
      + '<text class="n acc-t" x="16" y="126">Wagon</text>'
      + box(16, 138, 170, 34, "add 1 to a counter", "", accent=True)
      + '<text class="n" x="208" y="160">Done. The document is never rewritten.</text>'
    )

    body = """<h1>The algorithms</h1>
<p class="lede">Four ideas carry nearly all of the behaviour. One picture each.</p>

<h2>1. The inverted index &mdash; finding without looking</h2>
<p>Covered in <a href="basics.html">the basics</a>: a word-to-document map, so matching never
scans documents. Everything below assumes it.</p>

<h2>2. BM25 &mdash; how &ldquo;relevant&rdquo; becomes a number</h2>
""" + fig(bm25,
    "BM25 is the default when you do not write a score of your own. Wagon uses Tantivy's implementation, "
    "which is the same formula Lucene &mdash; and therefore OpenSearch &mdash; uses, so a plain text query "
    "ranks the same way on both.",
    "A common word scores low and a rare word scores high under BM25",
    680, 160) + """
<h2>3. HNSW &mdash; finding close vectors without comparing all of them</h2>
""" + fig(hnsw,
    "A multi-layer skip list through vector space. The top layer has few nodes and huge hops, so you cross "
    "the whole space in a handful of comparisons; each layer down refines. It is approximate &mdash; it can "
    "miss a neighbour &mdash; which is the trade for not comparing the query to every vector.",
    "A three-layer HNSW graph: sparse long hops at the top, every vector at the bottom",
    680, 232) + """
<p class="warn-note"><strong>Where this actually stands.</strong> The graph builds, saves and loads, and a
loaded graph answers identically to the one that built it. It is <em>not yet in the query path</em>: a
<code>knn</code> query today compares against every vector. Honest status, not a roadmap claim.
Measured: graph edges cost about <strong>160 bytes per vector regardless of dimension</strong> &mdash;
<strong>5.2%</strong> on top of 768-dimension vectors, <strong>63%</strong> on top of 64-dimension ones.
At real embedding sizes the vectors are what is worth compressing, not the graph.</p>

<h2>4. Counters &mdash; a number that changes without rewriting a document</h2>
""" + fig(counters,
    "This is the single largest behavioural difference from OpenSearch, and it exists because counting is "
    "what search-backed products actually do all day. In OpenSearch a document is immutable, so changing one "
    "field rewrites the whole document and leaves a tombstone for the merger. In Wagon a counter is a separate "
    "live number the scorer can read.",
    "Updating a count takes five steps in OpenSearch and one in Wagon",
    690, 182) + """
<h2>5. Exact aggregations across shards</h2>
<p>Most engines merge <em>finished</em> per-shard results. A <code>terms</code> result has already been cut to
<code>size</code> by then, so a bucket that missed one shard's cut can be wrong in the total &mdash; which is why
OpenSearch returns a field called <code>doc_count_error_upper_bound</code>.</p>
""" + fig(
      '<text class="h" x="16" y="20">Merging cut lists (approximate)</text>'
      + box(16, 36, 150, 40, "shard A", "top 10 of 4,000")
      + box(180, 36, 150, 40, "shard B", "top 10 of 3,800")
      + arrow(330, 56, 400, 56, "merge")
      + box(400, 36, 180, 40, "maybe wrong", "a missed bucket")
      + '<text class="n" x="600" y="60">reported as an error bound</text>'
      + '<text class="h acc-t" x="16" y="122">Merging uncut counts (exact)</text>'
      + box(16, 138, 150, 40, "shard A", "all 4,000 counts", accent=True)
      + box(180, 138, 150, 40, "shard B", "all 3,800 counts", accent=True)
      + arrow(330, 158, 400, 158, "merge", accent=True)
      + box(400, 138, 180, 40, "right", "cut once, at the end", accent=True)
      + '<text class="n acc-t" x="600" y="162">no error bound to report</text>',
    "Wagon merges the uncut counts, so a four-shard aggregation returns the number a one-shard index would "
    "have. The cost is memory: a shard holds its whole term map until the merge, so it scales with distinct "
    "values, not with <code>size</code>. <code>cardinality</code> is exact too &mdash; a real hash set, not "
    "HyperLogLog &mdash; for the same reason and at the same kind of cost.",
    "Merging per-shard top-N lists can be wrong; merging uncut counts is exact",
    790, 196) + """
<p><a href="../docs/vector-search.html">Vector search &rarr;</a> &middot;
<a href="../docs/benchmarks.html">Benchmarks &rarr;</a></p>
"""
    return page("algorithms", "The algorithms", "BM25, HNSW, live counters and exact cross-shard aggregation, one picture each.", body,
        '<a class="nx" href="distribution.html">&larr; More than one machine</a><a class="nx" href="compatibility.html">Next: what it accepts &rarr;</a>')


# ---------------------------------------------------------------------------
# 8. What it accepts
# ---------------------------------------------------------------------------

def p_compat():
    gate = (
      box(16, 70, 140, 52, "your existing", "OpenSearch client")
      + arrow(156, 96, 236, 96, "same JSON")
      + box(236, 56, 120, 80, "wagond", "port 9200", accent=True)
      + '<text class="n" x="396" y="52">Accepted as written</text>'
      + '<text class="g" x="396" y="74">match, bool, range, terms, aggs,</text>'
      + '<text class="g" x="396" y="92">script_score, sort, scroll, _bulk</text>'
      + '<text class="n warn-t" x="396" y="124">Refused, by name, with a reason</text>'
      + '<text class="g" x="396" y="146">for-loops in a script, nested docs,</text>'
      + '<text class="g" x="396" y="164">pipeline aggs, percentile ranks</text>'
      + '<line class="ar" x1="356" y1="86" x2="386" y2="70" marker-end="url(#a)"/>'
      + '<line class="ar" x1="356" y1="106" x2="386" y2="132" marker-end="url(#a)"/>'
    )

    body = """<h1>What it accepts</h1>
<p class="lede">Wagon answers on port 9200 and reports itself as Elasticsearch 7.10.2. An existing client
does not know the difference &mdash; until it asks for something that is not there, which it is told by name.</p>
""" + fig(gate,
      "The design rule throughout: <strong>never approximate silently</strong>. Something unsupported comes "
      "back as a 400 naming the field or the construct, not as an empty result that looks like an answer.",
      "An OpenSearch client sends the same JSON; supported shapes are answered and unsupported ones refused by name",
      700, 190) + """
<h2>Field types</h2>
<table class="t">
<thead><tr><th>Type</th><th>Is</th><th>Watch out for</th></tr></thead>
<tbody>
<tr><td><code>text</code></td><td>analysed full text</td><td>six built-in analyzers only; no stop-word removal, so scores differ from Elasticsearch</td></tr>
<tr><td><code>keyword</code></td><td>one verbatim term</td><td>ranges compare byte by byte, so <code>"9" &lt; "10"</code> is false</td></tr>
<tr><td><code>i64 u64 f64</code></td><td>numbers</td><td>must be <code>fast</code> to aggregate or sort on</td></tr>
<tr><td><code>bool</code></td><td>true/false</td><td>&mdash;</td></tr>
<tr><td><code>date</code></td><td>epoch milliseconds</td><td>ISO 8601 in <em>is</em> accepted and converted; what comes back out is epoch ms. Indexed terms are truncated to whole seconds, while the fast field keeps milliseconds</td></tr>
<tr><td><code>json</code></td><td>stored, not indexed</td><td>cannot be queried</td></tr>
<tr><td><code>dense_vector</code></td><td>fixed-length f32</td><td>exhaustive scan today; the HNSW graph exists but is not wired into the query path</td></tr>
</tbody></table>

<h2>Queries</h2>
<table class="t">
<thead><tr><th>Family</th><th>Supported</th></tr></thead>
<tbody>
<tr><td>Text</td><td><code>match</code>, <code>multi_match</code>, <code>phrase</code>, <code>phrase_prefix</code>, <code>prefix</code>, <code>wildcard</code>, <code>regexp</code>, <code>fuzzy</code></td></tr>
<tr><td>Structured</td><td><code>term</code>, <code>terms</code>, <code>range</code>, <code>exists</code>, <code>ids</code>, <code>match_all</code>, <code>match_none</code></td></tr>
<tr><td>Composition</td><td><code>bool</code> (<code>must</code>/<code>should</code>/<code>filter</code>/<code>must_not</code>/<code>minimum_should_match</code>), <code>const_score</code>, <code>boost</code></td></tr>
<tr><td>Scoring</td><td><code>script_score</code>, <code>script_filter</code>, <code>rank_feature</code> with a named curve</td></tr>
<tr><td>Vector</td><td><code>knn</code> (exhaustive)</td></tr>
</tbody></table>
<p class="n-after"><strong>Three traps worth knowing before you migrate.</strong>
<code>term</code> does not analyse &mdash; on a text field use <code>match</code>.
<code>fuzzy</code> does not analyse either, and a 4-character word gets zero edits.
<code>filter</code> clauses score exactly zero by construction, which is what you want and is not what <code>must</code> does.</p>

<h2>Aggregations</h2>
<table class="t">
<thead><tr><th>There</th><th>Not there</th></tr></thead>
<tbody>
<tr><td><code>terms</code>, <code>range</code>, <code>cardinality</code>, <code>value_count</code>, <code>stats</code>, <code>filter</code>, <code>filters</code></td>
<td><code>date_histogram</code> with <code>calendar_interval</code>, percentile ranks, nested/reverse-nested, pipeline aggregations, <code>other_bucket</code></td></tr>
</tbody></table>
<p class="n-after"><code>cardinality</code> is <strong>exact</strong>, not HyperLogLog, and every aggregated
field must be declared <code>fast</code> &mdash; you get a 400 naming the field, never an empty bucket list.</p>

<h2>Painless scripts</h2>
<table class="t">
<thead><tr><th>Compiles</th><th>Refused</th></tr></thead>
<tbody>
<tr><td><code>params.x</code>, <code>params['x']</code>, <code>params._source.x</code>, <code>doc['f'].value</code>, <code>doc['f'].size()</code>, <code>_score</code>, <code>Math.*</code>, <code>new Date().getTime()</code>, <code>System.currentTimeMillis()</code>, <code>def</code>/<code>double</code>/<code>int</code> with reassignment, <code>if</code>/<code>else</code>, ternaries, <code>&amp;&amp;</code> <code>||</code>, string concat</td>
<td><code>for</code>, <code>while</code>, <code>try</code>/<code>catch</code>, array indexing <code>x[0]</code>, <code>new ArrayList()</code>, <code>.stream()</code> and lambdas</td></tr>
</tbody></table>
<p class="n-after">Everything on the left compiles to <em>one expression</em> evaluated per document. That is
why nothing on the right can work: an expression has nowhere to put a loop. If your script loops over a
list, the fix is almost always to precompute the loop's result into two scalar fields at index time and read
those &mdash; often exactly, not approximately. <a href="../docs/migration.html">Migration guide &rarr;</a></p>
"""
    return page("compatibility", "What it accepts", "Field types, queries, aggregations and Painless constructs: what works and what is refused by name.", body,
        '<a class="nx" href="algorithms.html">&larr; The algorithms</a><a class="nx" href="versus.html">Next: versus OpenSearch &rarr;</a>')


# ---------------------------------------------------------------------------
# 9. Versus OpenSearch
# ---------------------------------------------------------------------------

def bar(x, y, w, h, label, value, frac, accent=False):
    cls = "br acc-f" if accent else "br"
    return (f'<text class="bs" x="{x}" y="{y-6}">{label}</text>'
            + f'<rect class="brbg" x="{x}" y="{y}" width="{w}" height="{h}" rx="4"/>'
            + f'<rect class="{cls}" x="{x}" y="{y}" width="{max(3, w*frac):.0f}" height="{h}" rx="4"/>'
            + f'<text class="bv" x="{x+w+12}" y="{y+h-3}">{value}</text>')

def p_versus():
    size = (
      '<text class="h" x="16" y="20">What you install</text>'
      + bar(16, 60, 420, 22, "OpenSearch 2.7.0", "916 MB", 1.0)
      + bar(16, 116, 420, 22, "wagond", "21.6 MB", 21.6/916, accent=True)
      + '<text class="h" x="16" y="186">What you pull</text>'
      + bar(16, 226, 420, 22, "opensearch image", "1.21 GB", 1.0)
      + bar(16, 282, 420, 22, "wagon image", "139 MB", 0.139/1.21, accent=True)
      + '<text class="n" x="16" y="340">A JVM, 494 MB of plugins and 85 MB of modules against one static binary.</text>'
    )

    body = """<h1>Versus OpenSearch</h1>
<p class="lede">The honest version: what is genuinely different, what is merely smaller, and what OpenSearch
still does that Wagon does not.</p>

<h2>Size</h2>
""" + fig(size,
      "Measured on disk, not estimated. OpenSearch 2.7.0 is 916&nbsp;MB installed &mdash; 268&nbsp;MB of that is "
      "a bundled JDK and 494&nbsp;MB is plugins. wagond is a single 21.6&nbsp;MB binary, and the release profile "
      "does not even strip symbols yet.",
      "OpenSearch installs at 916 MB against wagond at 21.6 MB; images 1.21 GB against 139 MB",
      760, 356) + """
<h2>The four differences that are about design, not size</h2>
<table class="t">
<thead><tr><th></th><th>OpenSearch</th><th>Wagon</th></tr></thead>
<tbody>
<tr><td><strong>Changing a number</strong></td><td>rewrite the document, tombstone the old one, merge later</td><td>increment a counter; the document is untouched</td></tr>
<tr><td><strong>Aggregating across shards</strong></td><td>merge finished top-N lists; reports <code>doc_count_error_upper_bound</code></td><td>merge uncut counts; exact</td></tr>
<tr><td><strong>Distinct counts</strong></td><td>HyperLogLog, approximate</td><td>a hash set, exact &mdash; at a memory cost</td></tr>
<tr><td><strong>Unsupported things</strong></td><td>often a silent empty result</td><td>a 400 naming the construct</td></tr>
</tbody></table>

<h2>What OpenSearch does that Wagon does not</h2>
<table class="t">
<tbody>
<tr><td>Nested and parent/child documents</td><td>not implemented</td></tr>
<tr><td>Pipeline aggregations, percentile ranks, calendar-interval histograms</td><td>not implemented</td></tr>
<tr><td>Custom analyzers defined over HTTP</td><td>six built-ins; a schema can only name one</td></tr>
<tr><td>Stop-word removal, synonyms, ASCII folding</td><td>not implemented &mdash; matching is unaffected, scores differ</td></tr>
<tr><td>Automatic shard rebalancing</td><td>nothing decides to move a shard; placement is yours</td></tr>
<tr><td>Approximate vector search</td><td>the HNSW graph builds and persists but is not in the query path yet</td></tr>
<tr><td>Schema evolution beyond adding fields</td><td>additions only, and only on one shard</td></tr>
<tr><td>A large plugin ecosystem</td><td>there is none</td></tr>
</tbody></table>

<h2>About the speed numbers</h2>
<p class="warn-note">You will see <strong>9,027 against 4,581 queries per second</strong> quoted on this site.
That is one laptop &mdash; an Apple M5, ten cores &mdash; over a <strong>50,000-document</strong> corpus, with
concurrency never varied. It is a real measurement of a small thing, and it is not a capacity plan.
The 60-million-document figures elsewhere come from a <em>write</em> test, not a query test. Treat every number
here as a reason to run your own, which is why
<a href="../docs/benchmarks.html">the benchmark harness is in the repository</a>.</p>

<h2>When not to use Wagon</h2>
<p>If you need nested documents, pipeline aggregations, a plugin, or approximate vector search today, use
OpenSearch. Those are not gaps that a configuration flag closes.</p>
<p><a href="../docs/comparison.html">Full comparison &rarr;</a> &middot;
<a href="../docs/migration.html">Migration guide &rarr;</a> &middot;
<a href="../docs/faq.html">FAQ &rarr;</a></p>
"""
    return page("versus", "Versus OpenSearch", "What is genuinely different, what is merely smaller, and what OpenSearch still does that Wagon does not.", body,
        '<a class="nx" href="compatibility.html">&larr; What it accepts</a><a class="nx" href="./">Back to the map</a>')


# ---------------------------------------------------------------------------
# 10. The map
# ---------------------------------------------------------------------------

CARDS = [
    ("basics.html", "01", "Start here",
     "What a search engine is, and why a database cannot do this job.",
     "index &middot; document &middot; score"),
    ("search.html", "02", "A query, end to end",
     "Seven stages from HTTP request to JSON response, and which crate owns each.",
     "match &middot; score &middot; collect"),
    ("write.html", "03", "A document, end to end",
     "Where a document goes when you write it, and when it becomes searchable.",
     "WAL &middot; segment &middot; refresh"),
    ("storage.html", "04", "How a document is stored",
     "The same document kept four ways, because four questions need four shapes.",
     "inverted &middot; fast &middot; store"),
    ("ranking.html", "05", "How ranking works",
     "The funnel, what a score is made of, and why a script cannot loop.",
     "BM25 &middot; expression &middot; params"),
    ("distribution.html", "06", "More than one machine",
     "Shards split the data; replicas copy it. What each buys and costs.",
     "shard &middot; replica &middot; merge"),
    ("algorithms.html", "07", "The algorithms",
     "BM25, HNSW, live counters and exact cross-shard aggregation.",
     "one picture each"),
    ("compatibility.html", "08", "What it accepts",
     "Every field type, query, aggregation and Painless construct, and what is refused.",
     "the full surface"),
    ("versus.html", "09", "Versus OpenSearch",
     "What is genuinely different, and what OpenSearch still does that Wagon does not.",
     "including the gaps"),
]

def p_index():
    road = (
      '<text class="h" x="16" y="20">The shape of the whole thing</text>'
      + box(16, 44, 118, 46, "HTTP", "wagon-server")
      + arrow(134, 67, 176, 67)
      + box(176, 44, 118, 46, "translate", "wagon-es")
      + arrow(294, 67, 336, 67)
      + box(336, 44, 118, 46, "compile", "wagon-query")
      + arrow(454, 67, 496, 67)
      + box(496, 44, 118, 46, "collect", "wagon-collect")
      + arrow(555, 90, 555, 134, accent=True)
      + box(496, 134, 118, 46, "storage", "wagon-index", accent=True)
      + box(336, 134, 118, 46, "counters", "wagon-counters", accent=True)
      + box(176, 134, 118, 46, "doc store", "wagon-docstore", accent=True)
      + '<line class="ar" x1="496" y1="157" x2="458" y2="157" marker-end="url(#ah)" stroke="#35baf3"/>'
      + '<line class="ar" x1="336" y1="157" x2="298" y2="157" marker-end="url(#ah)" stroke="#35baf3"/>'
      + '<text class="n" x="16" y="210">Eighteen crates. These six are where nearly everything happens.</text>'
    )

    cards = "\n".join(
      f'''<a class="card" href="{href}">
  <span class="card-n">{num}</span>
  <h3>{title}</h3>
  <p>{blurb}</p>
  <span class="card-tags">{tags}</span>
</a>''' for href, num, title, blurb, tags in CARDS)

    body = """<h1>How Wagon works</h1>
<p class="lede">Nine pages, built around diagrams rather than prose. No prior search-engine knowledge
assumed &mdash; page one starts at what a document is.</p>
""" + fig(road,
      "Read left to right: a request walks across the top and reaches the stores at the bottom only when it "
      "needs a value. Each page below zooms into one part of this picture.",
      "A request flows through server, translation, compilation and collection, reaching storage, counters and the document store",
      660, 222) + f"""
<div class="cards">
{cards}
</div>

<h2>If you already know OpenSearch</h2>
<p>Skip to <a href="versus.html">versus OpenSearch</a> for the differences that matter, then
<a href="compatibility.html">what it accepts</a> for the exact surface. The reference documentation
&mdash; dense, complete, no pictures &mdash; is <a href="../docs/">over here</a>.</p>
"""
    return page("index", "How Wagon works", "A picture-first explanation of Wagon: nine pages from what a document is to how it differs from OpenSearch.", body,
        '<a class="nx" href="basics.html">Start at page one &rarr;</a>')


def main():
    os.chdir(pathlib.Path(__file__).resolve().parent.parent)
    for f in (p_basics, p_search, p_write, p_storage, p_ranking,
              p_distribution, p_algorithms, p_compat, p_versus, p_index):
        slug = f()
        print(f"  site/architecture/{slug}.html")
    print(f"built {len(CARDS)+1} pages")


if __name__ == "__main__":
    main()
