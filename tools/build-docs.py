#!/usr/bin/env python3
"""Render docs/*.md into site/docs/*.html.

The markdown in docs/ is the source of truth and stays readable on GitHub;
this only gives it the site's chrome. Run it from the repository root:

    python3 tools/build-docs.py

It is also run by .github/workflows/pages.yml before the site is uploaded,
so the published docs cannot drift from the markdown in the tree.
"""

from __future__ import annotations

import html
import pathlib
import re
import sys

try:
    from markdown_it import MarkdownIt
except ImportError:  # pragma: no cover - told to the operator, not handled
    sys.exit("markdown-it-py is required: pip install markdown-it-py")

ROOT = pathlib.Path(__file__).resolve().parent.parent
SRC = ROOT / "docs"
OUT = ROOT / "site" / "docs"

VERSION = "1.7.0"
REPO = "https://github.com/Kaus-search/kausd"

# The sidebar. Order is editorial, so it lives here rather than being
# guessed from the filenames; a doc missing from it is still built and is
# reported at the end, so a new file is never silently unreachable.
GROUPS: list[tuple[str, list[str]]] = [
    ("Start here", ["migration", "queries", "faq"]),
    ("Performance", [
        "comparison", "comparison-results", "benchmarks", "throughput",
        "scale-testing", "memory", "sizing",
    ]),
    ("Architecture", [
        "architecture", "design-decisions", "sharding", "replication",
        "streaming", "socket-protocol",
    ]),
    ("Ranking and vectors", ["ranking-phases", "vector-search"]),
    ("Operating it", ["deployment", "opensearch"]),
]

ORDER = [slug for _, slugs in GROUPS for slug in slugs]


def slug_of(text: str) -> str:
    """GitHub's heading slug, which keeps underscores.

    Collapsing `_` to `-` as well looks tidier and breaks every in-page link
    the markdown already carries: `docs/queries.md` links to `#agg_terms`,
    and that anchor has to exist on the rendered page too, or the table of
    contents works on GitHub and silently does nothing on the site."""
    s = re.sub(r"[^\w\s-]", "", text.lower()).strip()
    return re.sub(r"\s+", "-", s) or "section"


def md() -> MarkdownIt:
    return MarkdownIt("commonmark", {"html": False, "linkify": False}).enable("table")


def convert(text: str) -> tuple[str, str, list[tuple[int, str, str]]]:
    """Return (title, body html, toc entries)."""
    parser = md()
    tokens = parser.parse(text)

    title = ""
    toc: list[tuple[int, str, str]] = []
    seen: dict[str, int] = {}

    for i, tok in enumerate(tokens):
        if tok.type != "heading_open":
            continue
        level = int(tok.tag[1])
        inline = tokens[i + 1]
        heading = inline.content.strip()
        if level == 1 and not title:
            title = heading
            continue
        # A page may carry a second h1 -- replication.md splits its two modes
        # that way -- and the first one has already been taken as the title.
        # It still needs an id: another page links straight at it.
        if level in (1, 2, 3):
            base = slug_of(heading)
            n = seen.get(base, 0)
            seen[base] = n + 1
            anchor = base if n == 0 else f"{base}-{n}"
            tok.attrSet("id", anchor)
            toc.append((max(level, 2), anchor, heading))

    # Drop the first h1: the layout prints the title itself.
    if title:
        for i, tok in enumerate(tokens):
            if tok.type == "heading_open" and tok.tag == "h1":
                del tokens[i : i + 3]
                break

    body = parser.renderer.render(tokens, parser.options, {})

    # Order matters here. A link out of docs/ has to be caught while it is
    # still spelt as the author wrote it: once ".md" has become ".html" the
    # second rule below cannot tell a repository file from a built page.
    #
    # 1. Anything above docs/ is a file in the repository that this site does
    #    not publish -- source, FEATURES.md, a script. Send it to GitHub,
    #    extension and anchor intact.
    body = re.sub(
        r'href="\.\./([^"]+)"',
        r'href="' + REPO + r'/blob/main/\1"',
        body,
    )
    # 2. What is left is a sibling doc, which the site does publish.
    body = re.sub(r'href="(?:\./)?([^":]+?)\.md(#[^"]*)?"', r'href="\1.html\2"', body)
    body = body.replace("<table>", '<div class="tablewrap"><table>').replace(
        "</table>", "</table></div>"
    )
    return title, body, toc


def sidebar(current: str) -> str:
    out = []
    for name, slugs in GROUPS:
        items = []
        for s in slugs:
            if not (SRC / f"{s}.md").exists():
                continue
            cur = ' aria-current="page"' if s == current else ""
            items.append(f'<li><a href="{s}.html"{cur}>{TITLES[s]}</a></li>')
        if items:
            out.append(
                f'<div class="side-group"><p>{html.escape(name)}</p><ul>'
                + "".join(items)
                + "</ul></div>"
            )
    return "".join(out)


def toc_html(toc) -> str:
    if len(toc) < 2:
        return ""
    items = "".join(
        f'<li><a class="lv{lv}" href="#{a}">{html.escape(t)}</a></li>' for lv, a, t in toc
    )
    return f'<aside class="toc"><p>On this page</p><ul>{items}</ul></aside>'


def pager(slug: str) -> str:
    built = [s for s in ORDER if (SRC / f"{s}.md").exists()]
    if slug not in built:
        return ""
    i = built.index(slug)
    bits = []
    if i > 0:
        p = built[i - 1]
        bits.append(f'<a href="{p}.html"><span>Previous</span><b>{TITLES[p]}</b></a>')
    if i < len(built) - 1:
        n = built[i + 1]
        bits.append(f'<a class="next" href="{n}.html"><span>Next</span><b>{TITLES[n]}</b></a>')
    return f'<nav class="pager">{"".join(bits)}</nav>' if bits else ""


HEAD = """<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} &middot; Kaus docs</title>
<meta name="description" content="{desc}">
<link rel="icon" href="{up}img/favicon-32.png" sizes="32x32">
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Manrope:wght@400;500;600;700;800&family=Geist+Mono:wght@400;500;600&display=swap">
<link rel="stylesheet" href="{up}style.css">
</head>
<body>
<a class="skip" href="#main">Skip to content</a>
<header class="nav">
  <div class="wrap nav-inner">
    <a class="brand" href="{up}"><img src="{up}img/kaus-mark.png" alt="" width="26" height="26"><span>kausd</span></a>
    <nav class="nav-links" aria-label="Sections">
      <a href="{up}#why">Why</a>
      <a href="{up}#numbers">Numbers</a>
      <a href="{up}architecture/">Architecture</a>
      <a href="{docs}" aria-current="page">Docs</a>
    </nav>
    <div class="nav-right">
      <a class="ver" href="https://github.com/Kaus-search/kausd/releases">v{version}</a>
      <a class="btn btn-ghost" href="https://github.com/Kaus-search/kausd">GitHub</a>
    </div>
  </div>
</header>
"""

FOOT = """<footer class="foot">
  <div class="wrap foot-inner">
    <nav class="foot-links" aria-label="Project links">
      <a href="{up}architecture/">Architecture</a>
      <a href="{docs}">Docs</a>
      <a href="https://github.com/Kaus-search/kausd">Source</a>
      <a href="{edit}">Edit this page</a>
      <a href="https://github.com/Kaus-search/kausd/issues">Issues</a>
    </nav>
    <p class="foot-fine">Apache-2.0 &middot; v{version} &middot; Rust and Tantivy</p>
  </div>
</footer>
</body>
</html>
"""


def first_sentence(text: str) -> str:
    """The first sentence of the first real paragraph.

    The markdown here is hard-wrapped, so a single line is usually half a
    sentence; the lines have to be joined back into a paragraph first.
    """
    para: list[str] = []
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith(("#", ">", "-", "*", "|", "```", "!")):
            if para:
                break
            continue
        if not stripped:
            if para:
                break
            continue
        para.append(stripped)

    joined = " ".join(para)
    joined = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", joined)   # links -> their text
    joined = re.sub(r"[*_`]", "", joined)
    joined = re.sub(r"\s+", " ", joined).strip()
    if not joined:
        return "Documentation for the Kaus search engine."

    first = re.split(r"(?<=[.!?]) ", joined)[0]
    if len(first) <= 185:
        return first
    return first[:185].rsplit(" ", 1)[0].rstrip(",;:") + "\u2026"


TITLES: dict[str, str] = {}


def main() -> int:
    if not SRC.is_dir():
        sys.exit(f"no docs directory at {SRC}")
    OUT.mkdir(parents=True, exist_ok=True)

    files = sorted(p for p in SRC.glob("*.md"))
    adrs = sorted(p for p in (SRC / "adr").glob("*.md"))
    pages = {}
    for p in files:
        raw = p.read_text(encoding="utf-8")
        title, body, toc = convert(raw)
        slug = p.stem
        TITLES[slug] = title or slug.replace("-", " ").capitalize()
        pages[slug] = (TITLES[slug], body, toc, first_sentence(raw))

    for slug, (title, body, toc, desc) in pages.items():
        edit = f"https://github.com/Kaus-search/kausd/blob/main/docs/{slug}.md"
        page = (
            HEAD.format(title=html.escape(title), desc=html.escape(desc), version=VERSION, up="../", docs="./")
            + '<div class="docs" id="main">'
            + f'<nav class="side" aria-label="Documentation">{sidebar(slug)}</nav>'
            + '<article class="doc">'
            + '<p class="doc-crumb">Docs</p>'
            + f"<h1>{html.escape(title)}</h1>"
            + body
            + pager(slug)
            + "</article>"
            + toc_html(toc)
            + "</div>"
            + FOOT.format(edit=edit, version=VERSION, up="../", docs="./")
        )
        (OUT / f"{slug}.html").write_text(page, encoding="utf-8")

    # The index.
    cards = []
    for name, slugs in GROUPS:
        built = [s for s in slugs if s in pages]
        if not built:
            continue
        inner = "".join(
            f'<a class="doc-card" href="{s}.html"><h3>{html.escape(pages[s][0])}</h3>'
            f"<p>{html.escape(pages[s][3])}</p></a>"
            for s in built
        )
        cards.append(f'<h2>{html.escape(name)}</h2><div class="doc-index">{inner}</div>')

    index = (
        HEAD.format(
            title="Documentation",
            desc="Documentation for Kaus: migration, benchmarks, architecture, ranking and operations.",
            version=VERSION,
            up="../",
            docs="./",
        )
        + '<div class="docs" id="main">'
        + f'<nav class="side" aria-label="Documentation">{sidebar("")}</nav>'
        + '<article class="doc">'
        + '<p class="doc-crumb">Docs</p><h1>Documentation</h1>'
        + "<p>Every page here is generated from the markdown in "
        '<a href="https://github.com/Kaus-search/kausd/tree/main/docs">docs/</a>, '
        "which stays the source of truth and stays readable on GitHub.</p>"
        + "".join(cards)
        + "</article></div>"
        + FOOT.format(
            edit=f"{REPO}/tree/main/docs", version=VERSION, up="../", docs="./"
        )
    )
    (OUT / "index.html").write_text(index, encoding="utf-8")

    # Architecture decision records keep their own folder, are linked from
    # the docs that cite them, and are not in the sidebar: they are a record
    # of why, not a guide to anything.
    (OUT / "adr").mkdir(exist_ok=True)
    adr_titles: dict[str, str] = {}
    adr_descs: dict[str, str] = {}
    for p in adrs:
        raw = p.read_text(encoding="utf-8")
        title, body, toc = convert(raw)
        title = title or p.stem
        body = body.replace('href="' + REPO + '/blob/main/', 'href="' + REPO + '/blob/main/docs/')
        page = (
            HEAD.format(title=html.escape(title), desc=html.escape(first_sentence(raw)),
                        version=VERSION, up="../../", docs="../")
            + '<div class="docs" id="main" style="grid-template-columns:minmax(0,1fr) 13.5rem">'
            + '<article class="doc">'
            + '<p class="doc-crumb"><a href="../">Docs</a> / Decision record</p>'
            + f"<h1>{html.escape(title)}</h1>"
            + body
            + "</article>"
            + toc_html(toc)
            + "</div>"
            + FOOT.format(edit=f"{REPO}/blob/main/docs/adr/{p.name}", version=VERSION, up="../../", docs="../")
        )
        (OUT / "adr" / f"{p.stem}.html").write_text(page, encoding="utf-8")
        adr_titles[p.stem] = title
        adr_descs[p.stem] = first_sentence(raw)
    # docs/design-decisions.md links at the folder, so the folder needs a page.
    adr_cards = "".join(
        f'<a class="doc-card" href="{p.stem}.html"><h3>{html.escape(adr_titles[p.stem])}</h3>'
        f"<p>{html.escape(adr_descs[p.stem])}</p></a>"
        for p in adrs
    )
    (OUT / "adr" / "index.html").write_text(
        HEAD.format(title="Decision records", version=VERSION, up="../../", docs="../",
                    desc="Why Kaus is built the way it is, one decision at a time.")
        + '<div class="docs" id="main" style="grid-template-columns:minmax(0,1fr)">'
        + '<article class="doc"><p class="doc-crumb"><a href="../">Docs</a> / Decision records</p>'
        + "<h1>Decision records</h1>"
        + "<p>Why the thing is built the way it is, one decision at a time, "
        + "including the ones that were decided against.</p>"
        + f'<div class="doc-index">{adr_cards}</div></article></div>'
        + FOOT.format(edit=f"{REPO}/tree/main/docs/adr", version=VERSION, up="../../", docs="../"),
        encoding="utf-8",
    )
    print(f"built {len(adrs)} decision records -> {(OUT / 'adr').relative_to(ROOT)}")

    listed = set(ORDER)
    orphans = sorted(set(pages) - listed)
    print(f"built {len(pages)} pages + index -> {OUT.relative_to(ROOT)}")
    if orphans:
        print("  not in any sidebar group (reachable only by link):", ", ".join(orphans))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
