//! `wagon-queries` — the query cookbook, generated from the parity suite.
//!
//! Every pair in `docs/queries.md` is a case `wagon-parity` really runs against
//! both engines, so a Wagon query and its OpenSearch equivalent cannot drift
//! apart in the documentation while CI quietly proves something else. Written
//! by hand they would: sixty pairs maintained twice is sixty chances to
//! document a query nobody has executed.
//!
//! Regenerate with:
//!
//! ```text
//! cargo run -p wagon-parity --bin wagon-queries -- --out docs/queries.md
//! ```
//!
//! **Not everything on the page is generated.** Prose that explains a trap
//! rather than a query pair is written by hand and lives between
//! `<!-- handwritten -->` and `<!-- /handwritten -->` markers. This program
//! reads those blocks out of the file it is about to overwrite and puts them
//! back, under the same generated heading they were filed under before.
//! Without that they were deleted in silence by anyone who ran the command in
//! the line above, which had already been true for three sections and two
//! releases.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use wagon_parity::corpus;
use wagon_parity::suite::{self, Compare, Probes};

#[derive(Debug, Parser)]
#[command(
    name = "wagon-queries",
    about = "Generate the query cookbook from the parity suite"
)]
struct Cli {
    /// Where to write the cookbook. `-` writes to stdout.
    #[arg(long, default_value = "docs/queries.md")]
    out: String,

    /// Corpus size used only to pick realistic probe terms.
    #[arg(long, default_value_t = 50_000)]
    docs: usize,

    #[arg(long, default_value_t = 20_251_211)]
    seed: u64,
}

/// What each shape is for, in the words of someone deciding whether they need
/// it. The suite groups by shape; this gives the group a reason to exist.
/// Prose that belongs to a whole shape, emitted under its heading.
///
/// Most are one line. Two are not: `sort` and `term` each document a trap
/// that costs a reader real time, and both lived in `docs/queries.md`
/// itself until regenerating the page deleted them -- which is the same
/// failure the `<!-- handwritten -->` markers exist to stop, met from the
/// other side. Prose about one shape belongs here; prose about no
/// particular shape belongs in a marked block on the page.
fn shape_blurb(shape: &str) -> &'static str {
    match shape {
        "match_all" => "Everything, newest first. The shape behind a default listing page.",
        "term" => {
            r#"Exact value on a keyword field. Filters, not questions: no analysis, no scoring to speak of.

`"case_insensitive": true` matches the field's folded form, the same one
`prefix`, `regexp` and `wildcard` use. It needs the keyword declared
`"lowercase": true`, which is what writes that folded copy; without one the
query is refused by name rather than answered case-sensitively. On a `text`
field the analyzer has already folded the terms, so the main field is the
case-insensitive view and nothing extra is needed. A non-string value has no
case, so the flag is ignored there rather than refused.

```json
{"type": "term", "field": "tag", "value": "alpha", "case_insensitive": true}
```

One exception: inside a `filter` aggregation this is refused. That path
compiles to a lookup in the fast column, which holds the value as written and
has no folded twin, and answering case-sensitively there would be exactly the
silent wrong answer the flag exists to avoid."#
        }
        "terms" => "Any of several exact values. One request instead of a loop.",
        "match" => "Analysed text search over one field.",
        "multi_match" => "The same text across several fields, with per-field weights.",
        "phrase" => "Words adjacent and in order.",
        "prefix" => "Type-ahead, and anything else that completes a partial token.",
        "fuzzy" => "Tolerates a typo. Expensive; reach for it last.",
        "range" => "Numeric or date windows.",
        "bool" => "Several conditions combined. The workhorse.",
        "exists" => "The field has a value at all.",
        "sort" => {
            r#"Explicit ordering, including on a missing field.

A sort key is `{"field": "...", "desc": true}`. **It is `desc`, not
`order`.** Elasticsearch spells it `order`, and until 1.7.0 sending the
Elasticsearch spelling was accepted and ignored: the key was dropped, the
sort fell back to ascending, and nothing in the response said so. From
1.7.0 the server names the key it does not recognise and lists the ones
it does, here and everywhere else in a request body. The same went for
`const_score`'s `score` (it reads `boost`) and for every other key the
server does not read.

The checking stops at the door. The stored mapping and the write log are
read back from disk, so they still accept a key they do not know: an
index written by a newer version has to stay openable. The create-index
body is checked at the HTTP boundary instead, which catches `"analyser"`
for `"analyzer"` without making an old index unreadable."#
        }
        "pagination" => "Pages. Deep pages cost more on both engines; a cursor does not.",
        "collapse" => "One row per group, with the best of each.",
        "agg_terms" => "Counts per distinct value. The faceting shape.",
        "agg_range" => "Counts per bucket you define.",
        "agg_cardinality" => "How many distinct values, approximately.",
        "agg_value_count" => "How many values, exactly.",
        "agg_stats" => "min, max, sum, count, average over a numeric field.",
        "agg_filter" => "Aggregations restricted to a subset, in one pass.",
        "script_score" => {
            "Ranking as an expression over fields and counters, evaluated per document."
        }
        _ => "",
    }
}

/// A block of hand-written prose lifted out of the previous version of the
/// page, with the generated heading it was filed under.
///
/// The anchor is how a block survives regeneration without being pinned to a
/// line number: shapes are emitted in alphabetical order, so "after `regexp`"
/// stays meaningful when a new shape appears and every line below it moves.
/// GitHub's heading-to-anchor rule, which the contents list has to match or
/// its links go nowhere: lowercase, drop everything that is not a letter,
/// digit, hyphen, underscore or space, then spaces become hyphens. Backticks
/// and colons in a hand-written heading are the cases that matter here.
fn github_anchor(heading: &str) -> String {
    heading
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == ' ')
        .collect::<String>()
        .to_lowercase()
        .replace(' ', "-")
}

#[derive(Debug)]
struct Preserved {
    anchor: String,
    text: String,
}

const BEGIN: &str = "<!-- handwritten -->";
const END: &str = "<!-- /handwritten -->";

/// Pull the hand-written blocks out of an existing page.
///
/// An unterminated block is an error rather than a block running to the end of
/// the file: the failure it would otherwise cause is the deletion of everything
/// after a typo'd marker, discovered a release later.
fn extract_preserved(existing: &str) -> Result<Vec<Preserved>> {
    let mut out = Vec::new();
    let mut anchor = String::new();
    let mut open: Option<(String, Vec<&str>)> = None;

    for line in existing.lines() {
        match (&mut open, line.trim()) {
            (None, BEGIN) => open = Some((anchor.clone(), Vec::new())),
            (None, _) => {
                // Only a generated heading can anchor a block, and a generated
                // heading is one outside every block -- a hand-written section
                // heading must not become the anchor for the block it is in.
                if let Some(h) = line.strip_prefix("## ") {
                    anchor = h.trim().to_string();
                }
            }
            (Some(_), END) => {
                let (a, body) = open.take().expect("just matched Some");
                out.push(Preserved {
                    anchor: a,
                    text: body.join("\n").trim_matches('\n').to_string(),
                });
            }
            (Some((_, body)), _) => body.push(line),
        }
    }

    if let Some((a, _)) = open {
        anyhow::bail!(
            "`{BEGIN}` under `## {a}` is never closed with `{END}`. \
             Refusing to write, because finishing would delete every line after it."
        );
    }
    Ok(out)
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // The probes come from a real corpus so every documented query names a
    // term that actually occurs. A cookbook full of queries that match nothing
    // teaches the syntax and hides the behaviour.
    let docs = corpus::generate(cli.docs, cli.seed);
    let schema = corpus::wagon_schema("posts");
    let probes = Probes::from_corpus(&docs);
    let (cases, skipped) = suite::build(&schema, &probes);

    let mut by_shape: BTreeMap<&str, Vec<&suite::Case>> = BTreeMap::new();
    for case in &cases {
        by_shape.entry(case.shape).or_default().push(case);
    }

    // Read what is there now before overwriting it, so the hand-written
    // blocks can go back in. Missing file on a first run is not an error.
    let existing = if cli.out == "-" {
        String::new()
    } else {
        std::fs::read_to_string(&cli.out).unwrap_or_default()
    };
    let preserved = extract_preserved(&existing)?;
    let mut by_anchor: BTreeMap<&str, Vec<&Preserved>> = BTreeMap::new();
    for block in &preserved {
        by_anchor
            .entry(block.anchor.as_str())
            .or_default()
            .push(block);
    }

    let mut out = String::new();
    out.push_str(
        "# Query cookbook: Wagon and OpenSearch side by side\n\n\
         Every pair on this page is a case the parity suite runs against both engines on \
         every change, so what is written here is what is actually executed. It is \
         generated — edit `crates/wagon-parity/src/suite.rs`, not this file.\n\n\
         The Wagon body goes to `POST /v1/indices/{index}/_search`. The OpenSearch body goes \
         to `POST /{index}/_search`. Wagon also speaks the OpenSearch body on its \
         compatibility routes; see [opensearch.md](opensearch.md).\n\n",
    );

    out.push_str(&format!(
        "{} cases across {} shapes.\n\n## Contents\n\n",
        cases.len(),
        by_shape.len()
    ));
    for shape in by_shape.keys() {
        out.push_str(&format!("- [{shape}](#{shape})\n"));
        // A hand-written section is navigable or it may as well not be on the
        // page; the three that existed before this were in neither the
        // contents nor the generator's idea of the file.
        for block in by_anchor.get(shape).into_iter().flatten() {
            for line in block.text.lines() {
                if let Some(h) = line.strip_prefix("## ") {
                    let anchor = github_anchor(h.trim());
                    out.push_str(&format!("- [{}](#{anchor})\n", h.trim()));
                }
            }
        }
    }
    out.push('\n');

    for (shape, cases) in &by_shape {
        out.push_str(&format!("## {shape}\n\n"));
        let blurb = shape_blurb(shape);
        if !blurb.is_empty() {
            out.push_str(&format!("{blurb}\n\n"));
        }
        for case in cases {
            out.push_str(&format!("### `{}`\n\n", case.name));
            if let Some(note) = &case.note {
                out.push_str(&format!("> {note}\n\n"));
            }
            out.push_str(match &case.compare {
                Compare::ExactOrder => {
                    "Both engines must return the same documents in the same order.\n\n"
                }
                Compare::ExactSet => {
                    "Both engines must return the same documents and the same total; order \
                     is not compared.\n\n"
                }
                Compare::Rank => {
                    "Scored. Rank agreement is reported; absolute scores differ by design \
                     and are not compared -- Wagon computes IDF over its one copy of the \
                     corpus, OpenSearch per shard.\n\n"
                }
                Compare::CollapseGroups { .. } => {
                    "Compared on the sequence of group keys, not on which document each \
                     engine picked to represent a group.\n\n"
                }
                Compare::Agg(_) => "The aggregation result must match exactly.\n\n",
            });
            out.push_str("**Wagon**\n\n```json\n");
            out.push_str(&serde_json::to_string_pretty(&case.wagon)?);
            out.push_str("\n```\n\n**OpenSearch**\n\n```json\n");
            out.push_str(&serde_json::to_string_pretty(&case.os)?);
            out.push_str("\n```\n\n");
        }
        for block in by_anchor.get(*shape).into_iter().flatten() {
            out.push_str(BEGIN);
            out.push('\n');
            out.push_str(&block.text);
            out.push('\n');
            out.push_str(END);
            out.push_str("\n\n");
        }
    }

    // A block whose anchor is gone is not silently moved to the end: the
    // heading it explained has been renamed or deleted, and a human has to
    // say where the prose belongs now. Dropping it is what this whole
    // mechanism exists to stop.
    let orphans: Vec<&str> = by_anchor
        .keys()
        .filter(|a| !by_shape.contains_key(*a))
        .copied()
        .collect();
    if !orphans.is_empty() {
        anyhow::bail!(
            "hand-written blocks are filed under headings this page no longer generates: {}. \
             Refusing to write, because writing would delete them. Move each block under a \
             heading that still exists, or take it off the page deliberately.",
            orphans.join(", ")
        );
    }

    if !skipped.is_empty() {
        out.push_str("## Not generated\n\n");
        out.push_str(
            "These cases need a field the corpus schema does not have, so the suite skips \
             them and so does this page.\n\n",
        );
        for (name, why) in &skipped {
            out.push_str(&format!("- `{name}` — {why}\n"));
        }
        out.push('\n');
    }

    if cli.out == "-" {
        print!("{out}");
    } else {
        let path = PathBuf::from(&cli.out);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let mut f =
            std::fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        f.write_all(out.as_bytes())?;
        eprintln!("wrote {} ({} cases)", path.display(), cases.len());
    }
    Ok(())
}

#[cfg(test)]
mod preserve_tests {
    //! The page is generated, and three hand-written sections lived on it for
    //! two releases while the documented regeneration command would have
    //! deleted all three without saying so. These pin the mechanism that
    //! stops that.

    use super::*;

    #[test]
    fn a_block_is_filed_under_the_generated_heading_above_it() {
        let page = "## regexp\n\ncases\n\n<!-- handwritten -->\n## A trap\n\nprose\n<!-- /handwritten -->\n\n## sort\n";
        let got = extract_preserved(page).expect("extracts");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].anchor, "regexp", "filed under the heading above it");
        assert_eq!(got[0].text, "## A trap\n\nprose");
    }

    #[test]
    fn a_heading_inside_a_block_does_not_become_the_anchor() {
        // The failure this prevents: the block anchors to its own heading,
        // which the generator never emits, so every regeneration orphans it.
        let page = "## regexp\n\n<!-- handwritten -->\n## A trap\n<!-- /handwritten -->\n\n<!-- handwritten -->\n## Another\n<!-- /handwritten -->\n";
        let got = extract_preserved(page).expect("extracts");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].anchor, "regexp");
        assert_eq!(got[1].anchor, "regexp", "not `A trap`");
    }

    #[test]
    fn an_unclosed_marker_is_refused_rather_than_swallowing_the_file() {
        let page =
            "## regexp\n\n<!-- handwritten -->\n## Never closed\n\nand everything after it\n";
        let err = extract_preserved(page).expect_err("must refuse");
        assert!(
            err.to_string().contains("never closed"),
            "names the problem: {err}"
        );
    }

    #[test]
    fn a_page_with_no_blocks_yields_none() {
        assert!(extract_preserved("## regexp\n\ncases\n")
            .expect("ok")
            .is_empty());
    }

    #[test]
    fn the_anchor_matches_what_github_would_generate() {
        // Backticks, a colon and a comma all vanish; the underscore stays.
        assert_eq!(
            github_anchor("`multi_match.fields`: three spellings, one meaning"),
            "multi_matchfields-three-spellings-one-meaning"
        );
        assert_eq!(
            github_anchor("Fast fields, and the error you will hit first"),
            "fast-fields-and-the-error-you-will-hit-first"
        );
    }
}
