//! Clauses as Tantivy can be trusted with them: never asked to go backwards, and
//! never left out of the score.
//!
//! **The score.** Tantivy drops a clause that every document of a segment
//! matches from among the others, which is quicker, and drops the 1 it is worth
//! with it. A document's score then depended on which others its segment held.
//!
//! **Going backwards.**
//! A document set only moves forwards: a `seek` to a document before the one it
//! is on is against its contract, and a debug build of Tantivy stops on it. Two
//! places in Tantivy do it all the same. `explain` seeks a clause to the
//! document in question without looking where the clause starts, which may be
//! past it, and a `must_not` asks a phrase about every candidate from the first
//! one on, also those before the phrase's first match.
//!
//! Without those checks both come out right: a term that is past the document it
//! is asked about says where it is and stays there. But no debug build could
//! answer such a request, and so none could be used to look for real faults.

use tantivy::query::{AllScorer, EnableScoring, Explanation, Query, Scorer, TermQuery, Weight};
use tantivy::{DocAddress, DocId, DocSet, Score, Searcher, SegmentReader, TantivyError, Term};

/// `query` as a clause among others, which may not match the document that is
/// being explained.
pub(crate) fn clause(query: Box<dyn Query>) -> Box<dyn Query> {
    // By far the commonest clause, and one that looks before it seeks.
    if query.is::<TermQuery>() {
        return query;
    }
    Box::new(Guarded {
        query,
        excluded: false,
    })
}

/// `query` as something a document must not match.
///
/// Only a debug build needs the guard, and only there is it used. It finds the
/// next match of the clause where Tantivy asks about one document at a time,
/// which for a rare phrase of common words is far more work.
pub(crate) fn excluded(query: Box<dyn Query>) -> Box<dyn Query> {
    if !cfg!(debug_assertions) {
        return clause(query);
    }
    Box::new(Guarded {
        query,
        excluded: true,
    })
}

/// How the score of one document came about, or an error where the document does
/// not match.
pub fn explain(
    query: &dyn Query,
    searcher: &Searcher,
    address: DocAddress,
) -> tantivy::Result<Explanation> {
    let weight = query.weight(EnableScoring::enabled_from_searcher(searcher))?;
    let reader = searcher.segment_reader(address.segment_ord);
    explain_weight(weight.as_ref(), reader, address.doc_id)
}

fn explain_weight(
    weight: &dyn Weight,
    reader: &SegmentReader,
    doc: DocId,
) -> tantivy::Result<Explanation> {
    let mut scorer = weight.scorer(reader, 1.0)?;
    if scorer.doc() > doc || scorer.seek(doc) != doc {
        return Err(TantivyError::InvalidArgument(format!(
            "Document #({doc}) does not match"
        )));
    }
    weight.explain(reader, doc)
}

#[derive(Debug)]
struct Guarded {
    query: Box<dyn Query>,
    excluded: bool,
}

impl Clone for Guarded {
    fn clone(&self) -> Self {
        Guarded {
            query: self.query.box_clone(),
            excluded: self.excluded,
        }
    }
}

impl Query for Guarded {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let scoring = matches!(enable_scoring, EnableScoring::Enabled { .. });
        Ok(Box::new(GuardedWeight {
            scoring,
            weight: self.query.weight(enable_scoring)?,
            excluded: self.excluded,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

struct GuardedWeight {
    weight: Box<dyn Weight>,
    scoring: bool,
    excluded: bool,
}

impl Weight for GuardedWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let scorer = self.weight.scorer(reader, boost)?;
        // Handed on as it is where it can be: Tantivy looks at what kind of
        // scorer it was given to find the fast way through several of them.
        let counts = self.scoring && scorer.is::<AllScorer>();
        Ok(if self.excluded || counts {
            Box::new(Forwards(scorer))
        } else {
            scorer
        })
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        explain_weight(self.weight.as_ref(), reader, doc)
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        self.weight.count(reader)
    }
}

/// A scorer that answers for the documents it has passed without going back.
struct Forwards(Box<dyn Scorer>);

impl DocSet for Forwards {
    fn advance(&mut self) -> DocId {
        self.0.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if target > self.0.doc() {
            self.0.seek(target)
        } else {
            self.0.doc()
        }
    }

    fn doc(&self) -> DocId {
        self.0.doc()
    }

    fn size_hint(&self) -> u32 {
        self.0.size_hint()
    }

    fn cost(&self) -> u64 {
        self.0.cost()
    }
}

impl Scorer for Forwards {
    fn score(&mut self) -> Score {
        self.0.score()
    }
}
