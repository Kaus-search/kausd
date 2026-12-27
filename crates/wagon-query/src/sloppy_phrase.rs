//! A sloppy phrase query that enforces the span itself.
//!
//! Tantivy's phrase scorer has two faults in its sloppy path, both found by
//! differential testing against OpenSearch and both reported upstream:
//!
//! 1. **A repeated term makes `slop` a no-op.** `"aa aa"` at slop 1 matched a gap
//!    of three. The scorer shifts each slot's positions by its offset and then
//!    asks whether two shifted positions are within `slop` of each other -- which,
//!    when both slots draw from the *same* posting list, one occurrence of the term
//!    can satisfy on its own. A single `aa` matched both halves of the phrase.
//!
//! 2. **A transposition is not charged.** Lucene spends two units of slop moving a
//!    term past its neighbour, and damps the score by `1/(1+distance)`, so
//!    `"beta alpha"` ranks below a gap of one. Tantivy scored it identically to the
//!    exact phrase, which put it top of the page.
//!
//! This module replaces only the sloppy path. An exact phrase -- `slop` of zero,
//! and much the commoner case -- still goes to Tantivy, whose implementation is
//! correct there and faster than anything written here.
//!
//! The matching rule is Lucene's. Give slot `i` the required offset `o_i` and a
//! chosen position `p_i`, and let `d_i = p_i - o_i`. The phrase matches when
//! `max(d) - min(d) <= slop`. That single formula produces every behaviour the
//! bugs above were missing: an exact phrase costs nothing, each intervening token
//! costs one, and a transposition costs two, because moving a term back past its
//! neighbour moves `d` by one in each direction.
//!
//! What it does not produce on its own is the distinctness the first bug needs, so
//! that is stated separately: two slots holding the same term must choose
//! different, increasing positions. Without it, `d_i = d_j + (o_j - o_i)` for a
//! single shared occurrence, which looks exactly like a legitimate near-match.

use std::collections::HashMap;

use tantivy::fieldnorm::FieldNormReader;
use tantivy::postings::SegmentPostings;
use tantivy::query::{EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::{IndexRecordOption, Term};
use tantivy::{DocId, DocSet, Score, SegmentReader, TantivyError, TERMINATED};

/// BM25 parameters. These are Tantivy's own, repeated here because this scorer
/// computes a score from a *fractional* frequency and `Bm25Weight` only accepts a
/// whole one. `matches_tantivy_bm25_for_whole_frequencies` pins them together, so
/// a sloppy phrase stays comparable with every other clause in the same query.
const K1: Score = 1.2;
const B: Score = 0.75;

/// The result of matching one document: how many phrase occurrences were found,
/// weighted by how far each had to stretch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SloppyFreq(pub f32);

/// Find the sloppy phrase frequency of one document.
///
/// `slots` holds, for each term of the phrase in order, its required offset and
/// the sorted positions at which that term occurs. `same_term` groups slots that
/// hold the same term, which is where the distinctness rule applies.
///
/// Returns `None` when the phrase does not match at all.
///
/// Each occurrence is anchored on a position of the first slot, which is how
/// Lucene counts them too: one match per starting point, scored `1/(1+spread)`
/// for the tightest arrangement that starting point admits. Anchoring keeps the
/// count finite -- without it a loose phrase in a repetitive document would be
/// counted once per combination, and frequency would explode with slop.
pub(crate) fn sloppy_freq(
    slots: &[(u32, &[u32])],
    same_term: &[Vec<usize>],
    slop: u32,
) -> Option<SloppyFreq> {
    if slots.iter().any(|(_, positions)| positions.is_empty()) {
        return None;
    }
    let slop = slop as i64;
    let mut freq = 0.0f32;
    let mut matched = false;

    // `chosen[i]` is the position slot `i` has taken, while the search is running.
    let mut chosen = vec![0u32; slots.len()];

    for &anchor in slots[0].1 {
        chosen[0] = anchor;
        let d0 = anchor as i64 - slots[0].0 as i64;
        if let Some(spread) = best_spread(slots, same_term, slop, 1, d0, d0, &mut chosen) {
            matched = true;
            freq += 1.0 / (1.0 + spread as f32);
        }
    }

    matched.then_some(SloppyFreq(freq))
}

/// Depth-first over the remaining slots, returning the smallest spread reachable.
///
/// The search is bounded by `slop` rather than by the size of the document: once
/// `min(d)` and `max(d)` are fixed, every later slot must land inside a window of
/// `slop + 1` positions, so the branching factor is a property of the query and
/// not of how often the terms happen to occur.
fn best_spread(
    slots: &[(u32, &[u32])],
    same_term: &[Vec<usize>],
    slop: i64,
    slot: usize,
    lo: i64,
    hi: i64,
    chosen: &mut [u32],
) -> Option<i64> {
    if slot == slots.len() {
        return Some(hi - lo);
    }
    let (offset, positions) = slots[slot];
    let offset = offset as i64;

    // Any d for this slot must keep the whole window within `slop`, which bounds
    // the position directly.
    let min_d = hi - slop;
    let max_d = lo + slop;
    let first = positions.partition_point(|&p| (p as i64 - offset) < min_d);

    let mut best: Option<i64> = None;
    for &p in &positions[first..] {
        let d = p as i64 - offset;
        if d > max_d {
            break;
        }
        if !distinct_ok(same_term, slot, p, chosen) {
            continue;
        }
        chosen[slot] = p;
        let (lo2, hi2) = (lo.min(d), hi.max(d));
        if let Some(spread) = best_spread(slots, same_term, slop, slot + 1, lo2, hi2, chosen) {
            // Nothing can beat an exact phrase, so stop as soon as one is found.
            if spread == 0 {
                return Some(0);
            }
            best = Some(best.map_or(spread, |b: i64| b.min(spread)));
        }
    }
    best
}

/// Whether slot `slot` may take position `p`.
///
/// Two slots holding the same term must take different, increasing positions:
/// one occurrence of a word cannot be two words of the phrase. Slots holding
/// different terms are free to coincide, which is what lets a synonym or a
/// decompounded token sit at the same position as its neighbour.
#[inline]
fn distinct_ok(same_term: &[Vec<usize>], slot: usize, p: u32, chosen: &[u32]) -> bool {
    for group in same_term {
        if !group.contains(&slot) {
            continue;
        }
        for &other in group {
            if other < slot && chosen[other] >= p {
                return false;
            }
        }
    }
    true
}

/// Group the slots that hold the same term.
///
/// Only groups of two or more are kept: a term used once has nothing to be
/// distinct from, and the matcher checks these groups per candidate position.
pub(crate) fn same_term_groups(terms: &[(usize, Term)]) -> Vec<Vec<usize>> {
    let mut by_term: HashMap<&Term, Vec<usize>> = HashMap::new();
    for (slot, (_, term)) in terms.iter().enumerate() {
        by_term.entry(term).or_default().push(slot);
    }
    let mut groups: Vec<Vec<usize>> = by_term
        .into_values()
        .filter(|slots| slots.len() > 1)
        .collect();
    groups.sort();
    groups
}

#[cfg(test)]
mod tests;

// ------------------------------------------------------------- the query ---

/// A phrase query with non-zero slop, scored by this module rather than Tantivy's.
#[derive(Debug, Clone)]
pub struct SloppyPhraseQuery {
    terms: Vec<(usize, Term)>,
    slop: u32,
}

impl SloppyPhraseQuery {
    /// `terms` is the phrase in order, each with the offset the analyzer gave it.
    pub fn new(terms: Vec<(usize, Term)>, slop: u32) -> Self {
        SloppyPhraseQuery { terms, slop }
    }
}

impl Query for SloppyPhraseQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let field = self.terms[0].1.field();
        let schema = enable_scoring.schema();
        let entry = schema.get_field_entry(field);
        let has_positions = entry
            .field_type()
            .get_index_record_option()
            .map(IndexRecordOption::has_positions)
            .unwrap_or(false);
        if !has_positions {
            return Err(TantivyError::SchemaError(format!(
                "phrase query on field {:?}, which does not have positions indexed",
                entry.name()
            )));
        }

        // BM25's two inputs that do not vary per document. Computed here, from the
        // same statistics Tantivy uses, so a sloppy phrase stays comparable with
        // every other clause in the query it sits in.
        let scoring = match enable_scoring {
            EnableScoring::Enabled {
                statistics_provider,
                ..
            } => {
                let total_docs = statistics_provider.total_num_docs()?;
                let total_tokens = statistics_provider.total_num_tokens(field)?;
                let mut idf_sum = 0.0f32;
                for (_, term) in &self.terms {
                    let df = statistics_provider.doc_freq(term)?;
                    idf_sum += idf(df, total_docs);
                }
                Some(Scoring {
                    weight: idf_sum * (1.0 + K1),
                    average_fieldnorm: total_tokens as Score / total_docs.max(1) as Score,
                })
            }
            EnableScoring::Disabled { .. } => None,
        };

        Ok(Box::new(SloppyPhraseWeight {
            terms: self.terms.clone(),
            same_term: same_term_groups(&self.terms),
            slop: self.slop,
            scoring,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for (_, term) in &self.terms {
            visitor(term, true);
        }
    }
}

/// Tantivy's own inverse document frequency, repeated for the same reason as
/// [`K1`]: this scorer needs it with a fractional frequency.
fn idf(doc_freq: u64, doc_count: u64) -> Score {
    let x = ((doc_count.saturating_sub(doc_freq)) as Score + 0.5) / (doc_freq as Score + 0.5);
    (1.0 + x).ln()
}

#[derive(Debug, Clone, Copy)]
struct Scoring {
    weight: Score,
    average_fieldnorm: Score,
}

impl Scoring {
    /// BM25 with a fractional frequency, which is the whole reason this is not
    /// `Bm25Weight::score`.
    #[inline]
    fn score(&self, fieldnorm: u32, freq: f32) -> Score {
        let norm = K1 * (1.0 - B + B * fieldnorm as Score / self.average_fieldnorm);
        self.weight * freq / (freq + norm)
    }
}

struct SloppyPhraseWeight {
    terms: Vec<(usize, Term)>,
    same_term: Vec<Vec<usize>>,
    slop: u32,
    scoring: Option<Scoring>,
}

impl Weight for SloppyPhraseWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let field = self.terms[0].1.field();
        let mut postings = Vec::with_capacity(self.terms.len());
        for (_, term) in &self.terms {
            match reader
                .inverted_index(field)?
                .read_postings(term, IndexRecordOption::WithFreqsAndPositions)?
            {
                Some(p) => postings.push(p),
                // A term absent from this segment means the phrase cannot match it.
                None => return Ok(Box::new(tantivy::query::EmptyScorer)),
            }
        }
        let fieldnorm_reader = match (&self.scoring, reader.fieldnorms_readers().get_field(field)?)
        {
            (Some(_), Some(r)) => r,
            _ => FieldNormReader::constant(reader.max_doc(), 1),
        };
        let offsets: Vec<u32> = self.terms.iter().map(|(o, _)| *o as u32).collect();
        let bufs = vec![Vec::new(); postings.len()];
        let mut scorer = SloppyPhraseScorer {
            postings,
            offsets,
            same_term: self.same_term.clone(),
            slop: self.slop,
            fieldnorm_reader,
            scoring: self.scoring.map(|s| Scoring {
                weight: s.weight * boost,
                ..s
            }),
            doc: 0,
            freq: 0.0,
            bufs,
        };
        scorer.align();
        Ok(Box::new(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!(
                "document {doc} does not match the phrase"
            )));
        }
        Ok(Explanation::new("SloppyPhrase", scorer.score()))
    }
}

struct SloppyPhraseScorer {
    postings: Vec<SegmentPostings>,
    offsets: Vec<u32>,
    same_term: Vec<Vec<usize>>,
    slop: u32,
    fieldnorm_reader: FieldNormReader,
    scoring: Option<Scoring>,
    doc: DocId,
    freq: f32,
    bufs: Vec<Vec<u32>>,
}

impl SloppyPhraseScorer {
    /// Move to the first document at or after the current one that holds every
    /// term *and* arranges them within the slop. Both halves matter: the document
    /// intersection is necessary and nowhere near sufficient, which is exactly
    /// what the repeated-term bug was.
    fn align(&mut self) -> DocId {
        loop {
            // Bring every posting list onto one document.
            let mut target = self.postings[0].doc();
            if target == TERMINATED {
                self.doc = TERMINATED;
                return TERMINATED;
            }
            let mut aligned = false;
            while !aligned {
                aligned = true;
                for p in self.postings.iter_mut() {
                    // Another posting list may have been ahead already, and one is
                    // not asked to go back.
                    let d = if p.doc() < target {
                        p.seek(target)
                    } else {
                        p.doc()
                    };
                    if d == TERMINATED {
                        self.doc = TERMINATED;
                        return TERMINATED;
                    }
                    if d > target {
                        target = d;
                        aligned = false;
                    }
                }
            }

            if self.check(target) {
                self.doc = target;
                return target;
            }
            // Not a phrase match: step past this document and try again.
            if self.postings[0].seek(target + 1) == TERMINATED {
                self.doc = TERMINATED;
                return TERMINATED;
            }
        }
    }

    /// Read the positions of every term in the current document and test the span.
    fn check(&mut self, _doc: DocId) -> bool {
        use tantivy::postings::Postings;
        for (i, p) in self.postings.iter_mut().enumerate() {
            p.positions(&mut self.bufs[i]);
        }
        let slots: Vec<(u32, &[u32])> = self
            .offsets
            .iter()
            .zip(self.bufs.iter())
            .map(|(o, b)| (*o, b.as_slice()))
            .collect();
        match sloppy_freq(&slots, &self.same_term, self.slop) {
            Some(SloppyFreq(f)) => {
                self.freq = f;
                true
            }
            None => false,
        }
    }
}

impl DocSet for SloppyPhraseScorer {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        if self.postings[0].advance() == TERMINATED {
            self.doc = TERMINATED;
            return TERMINATED;
        }
        self.align()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc == TERMINATED || self.doc >= target {
            return self.doc;
        }
        if self.postings[0].seek(target) == TERMINATED {
            self.doc = TERMINATED;
            return TERMINATED;
        }
        self.align()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.postings[0].size_hint()
    }
}

impl Scorer for SloppyPhraseScorer {
    fn score(&mut self) -> Score {
        match &self.scoring {
            Some(scoring) => {
                let fieldnorm = self.fieldnorm_reader.fieldnorm(self.doc);
                scoring.score(fieldnorm, self.freq)
            }
            None => 1.0,
        }
    }
}
