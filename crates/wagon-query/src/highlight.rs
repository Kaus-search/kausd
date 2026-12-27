//! Return the fragment of a field that matched, with the matching terms marked.
//!
//! The rule this module exists to keep: **highlighting analyses the document
//! with the same analyzer that indexed it, and the query with the same
//! analyzer that matched it.** Anything else marks the wrong words. A
//! stemming analyzer indexes `running` as `run`; a highlighter that compared
//! raw strings would find nothing to mark on a document that certainly
//! matched, and the result list would show a hit with no visible reason.
//!
//! What this does not do, and says so rather than approximating:
//!
//! - **One fragment per field.** Elasticsearch returns up to
//!   `number_of_fragments` of them; the translator refuses that option rather
//!   than silently returning one.
//! - **No phrase awareness.** A phrase query highlights each of its terms
//!   wherever they appear, not only where they appear adjacent. The terms are
//!   right, the strictness is not.
//! - **No pattern expansion.** `Wildcard` and `Regexp` contribute nothing,
//!   because expanding the automaton here would mean running it a second
//!   time, per hit.

use crate::ctx::QueryCtx;
use std::collections::BTreeSet;
use std::ops::Range;
use wagon_core::error::{Result, WagonError};
use wagon_core::query::Query;
use wagon_core::schema::FieldType;

/// Characters of context to return when the caller does not say.
/// Elasticsearch's default `fragment_size` is 100; 150 is Tantivy's, and the
/// difference is invisible next to the cost of getting the terms wrong.
pub const DEFAULT_FRAGMENT_SIZE: usize = 150;

/// The analysed terms `query` looks for in `field`.
///
/// Separated from [`highlight`] because it depends only on the query: a search
/// analyses once and highlights every hit with the result.
pub fn terms_for(ctx: &QueryCtx, field: &str, query: &Query) -> Result<BTreeSet<String>> {
    let (_, def) = ctx.resolve(field)?;
    let mut out = BTreeSet::new();
    for raw in query.highlight_text(field) {
        match &def.ftype {
            FieldType::Keyword { .. } => {
                if !raw.is_empty() {
                    out.insert(raw);
                }
            }
            FieldType::Text { analyzer, .. } => {
                let mut pipeline = ctx.tokenizers.get(analyzer).ok_or_else(|| {
                    WagonError::Query(format!(
                        "analyzer {analyzer:?} is not registered for field {field}"
                    ))
                })?;
                let mut stream = pipeline.token_stream(&raw);
                while stream.advance() {
                    out.insert(stream.token().text.clone());
                }
            }
            // A highlight on a number or a date is not an error: the caller
            // asked for every field in one block and some of them are not
            // text. Nothing matches, nothing is returned.
            _ => {}
        }
    }
    Ok(out)
}

/// The fragment of `text` that matched, with `pre`/`post` around each term.
///
/// `None` when nothing matched, which is the signal for "leave this field out
/// of the response" rather than "return the whole field".
pub fn highlight(
    ctx: &QueryCtx,
    field: &str,
    terms: &BTreeSet<String>,
    text: &str,
    fragment_size: usize,
    pre: &str,
    post: &str,
) -> Result<Option<String>> {
    if terms.is_empty() || text.is_empty() {
        return Ok(None);
    }
    let (_, def) = ctx.resolve(field)?;

    let mut hits: Vec<Range<usize>> = Vec::new();
    match &def.ftype {
        FieldType::Keyword { .. } => {
            if terms.contains(text) {
                hits.push(0..text.len());
            }
        }
        FieldType::Text { analyzer, .. } => {
            let mut pipeline = ctx.tokenizers.get(analyzer).ok_or_else(|| {
                WagonError::Query(format!(
                    "analyzer {analyzer:?} is not registered for field {field}"
                ))
            })?;
            let mut stream = pipeline.token_stream(text);
            while stream.advance() {
                let t = stream.token();
                if terms.contains(&t.text) {
                    hits.push(t.offset_from..t.offset_to);
                }
            }
        }
        _ => return Ok(None),
    }
    if hits.is_empty() {
        return Ok(None);
    }

    let window = fragment_window(text, &hits, fragment_size);
    Ok(Some(render(text, &hits, window, pre, post)))
}

/// The slice of `text` to return: the densest run of matches that fits.
///
/// Elasticsearch scores candidate fragments and returns the best; this takes
/// the window starting at the first match that covers the most matches, which
/// is the same answer whenever the matches are clustered and a cheaper one
/// when they are not.
fn fragment_window(text: &str, hits: &[Range<usize>], size: usize) -> Range<usize> {
    if text.len() <= size {
        return 0..text.len();
    }
    let mut best = (0usize, 0usize); // (covered, start)
    for h in hits {
        // Centre the window on this match, then clamp into the text.
        let half = size / 2;
        let start = h
            .start
            .saturating_sub(half)
            .min(text.len().saturating_sub(size));
        let end = (start + size).min(text.len());
        let covered = hits
            .iter()
            .filter(|o| o.start >= start && o.end <= end)
            .count();
        if covered > best.0 {
            best = (covered, start);
        }
    }
    let start = floor_char_boundary(text, best.1);
    let end = ceil_char_boundary(text, (start + size).min(text.len()));
    start..end
}

/// Slicing a `str` at an arbitrary byte panics inside a multi-byte character,
/// and a fragment boundary is an arbitrary byte. These walk to a safe one --
/// `round_char_boundary` is still unstable, so they are written out.
fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn render(
    text: &str,
    hits: &[Range<usize>],
    window: Range<usize>,
    pre: &str,
    post: &str,
) -> String {
    let mut inside: Vec<Range<usize>> = hits
        .iter()
        .filter(|h| h.start >= window.start && h.end <= window.end)
        .cloned()
        .collect();
    inside.sort_by_key(|r| r.start);

    // Overlapping matches would emit nested tags. Merge them first.
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(inside.len());
    for r in inside {
        match merged.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => merged.push(r),
        }
    }

    let mut out = String::with_capacity(window.len() + merged.len() * (pre.len() + post.len()) + 8);
    if window.start > 0 {
        out.push('\u{2026}'); // the ellipsis every search UI expects
    }
    let mut at = window.start;
    for r in &merged {
        out.push_str(&text[at..r.start]);
        out.push_str(pre);
        out.push_str(&text[r.start..r.end]);
        out.push_str(post);
        at = r.end;
    }
    out.push_str(&text[at..window.end]);
    if window.end < text.len() {
        out.push('\u{2026}');
    }
    out
}
