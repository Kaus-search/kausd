//! `kaus-queries` — the query cookbook, generated from the parity suite.
//!
//! Every pair in `docs/queries.md` is a case `kaus-parity` really runs against
//! both engines, so a Kaus query and its OpenSearch equivalent cannot drift
//! apart in the documentation while CI quietly proves something else. Written
//! by hand they would: sixty pairs maintained twice is sixty chances to
//! document a query nobody has executed.
//!
//! Regenerate with:
//!
//! ```text
//! cargo run -p kaus-parity --bin kaus-queries -- --out docs/queries.md
//! ```

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use kaus_parity::corpus;
use kaus_parity::suite::{self, Compare, Probes};

#[derive(Debug, Parser)]
#[command(
    name = "kaus-queries",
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
fn shape_blurb(shape: &str) -> &'static str {
    match shape {
        "match_all" => "Everything, newest first. The shape behind a default listing page.",
        "term" => "Exact value on a keyword field. Filters, not questions: no analysis, no scoring to speak of.",
        "terms" => "Any of several exact values. One request instead of a loop.",
        "match" => "Analysed text search over one field.",
        "multi_match" => "The same text across several fields, with per-field weights.",
        "phrase" => "Words adjacent and in order.",
        "prefix" => "Type-ahead, and anything else that completes a partial token.",
        "fuzzy" => "Tolerates a typo. Expensive; reach for it last.",
        "range" => "Numeric or date windows.",
        "bool" => "Several conditions combined. The workhorse.",
        "exists" => "The field has a value at all.",
        "sort" => "Explicit ordering, including on a missing field.",
        "pagination" => "Pages. Deep pages cost more on both engines; a cursor does not.",
        "collapse" => "One row per group, with the best of each.",
        "agg_terms" => "Counts per distinct value. The faceting shape.",
        "agg_range" => "Counts per bucket you define.",
        "agg_cardinality" => "How many distinct values, approximately.",
        "agg_value_count" => "How many values, exactly.",
        "agg_stats" => "min, max, sum, count, average over a numeric field.",
        "agg_filter" => "Aggregations restricted to a subset, in one pass.",
        "script_score" => "Ranking as an expression over fields and counters, evaluated per document.",
        _ => "",
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // The probes come from a real corpus so every documented query names a
    // term that actually occurs. A cookbook full of queries that match nothing
    // teaches the syntax and hides the behaviour.
    let docs = corpus::generate(cli.docs, cli.seed);
    let schema = corpus::kaus_schema("posts");
    let probes = Probes::from_corpus(&docs);
    let (cases, skipped) = suite::build(&schema, &probes);

    let mut by_shape: BTreeMap<&str, Vec<&suite::Case>> = BTreeMap::new();
    for case in &cases {
        by_shape.entry(case.shape).or_default().push(case);
    }

    let mut out = String::new();
    out.push_str(
        "# Query cookbook: Kaus and OpenSearch side by side\n\n\
         Every pair on this page is a case the parity suite runs against both engines on \
         every change, so what is written here is what is actually executed. It is \
         generated — edit `crates/kaus-parity/src/suite.rs`, not this file.\n\n\
         The Kaus body goes to `POST /v1/indices/{index}/_search`. The OpenSearch body goes \
         to `POST /{index}/_search`. Kaus also speaks the OpenSearch body on its \
         compatibility routes; see [elasticsearch-compatibility.md](elasticsearch-compatibility.md).\n\n",
    );

    out.push_str(&format!(
        "{} cases across {} shapes.\n\n## Contents\n\n",
        cases.len(),
        by_shape.len()
    ));
    for shape in by_shape.keys() {
        out.push_str(&format!("- [{shape}](#{shape})\n"));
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
                     and are not compared -- Kaus computes IDF over its one copy of the \
                     corpus, OpenSearch per shard.\n\n"
                }
                Compare::CollapseGroups { .. } => {
                    "Compared on the sequence of group keys, not on which document each \
                     engine picked to represent a group.\n\n"
                }
                Compare::Agg(_) => "The aggregation result must match exactly.\n\n",
            });
            out.push_str("**Kaus**\n\n```json\n");
            out.push_str(&serde_json::to_string_pretty(&case.kaus)?);
            out.push_str("\n```\n\n**OpenSearch**\n\n```json\n");
            out.push_str(&serde_json::to_string_pretty(&case.os)?);
            out.push_str("\n```\n\n");
        }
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
