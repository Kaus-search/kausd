//! Collectors: top-k, collapse with inner hits, aggregations, cursors.
//!
//! This crate turns a matching document set into a [`SearchResponse`]. It is handed
//! an already-compiled Tantivy query (from `wagon-query`) and a point-in-time
//! [`IndexReader`](wagon_index::IndexReader), and it decides what comes back: which
//! documents, in what order, grouped how, with what aggregated over them.
//!
//! ```text
//!   wagon-query  ──►  dyn tantivy::Query ──┐
//!   wagon-index  ──►  IndexReader ─────────┤
//!   wagon-expr   ──►  Expr (sort keys) ────┼──►  search()  ──►  SearchResponse
//!   wagon-counters ►  CounterView ─────────┤
//!   SearchRequest ────────────────────────┘
//! ```
//!
//! # What this crate guarantees
//!
//! * **A total order.** Sort keys are followed by the document id, so two documents
//!   are never tied and results do not change when segments merge underneath a
//!   stable corpus. Everything else here — paging, cursors, collapse — rests on that.
//! * **Segment parallelism done properly.** Every collector opens its columns once
//!   per segment, collects into per-segment state, and merges at the end. Nothing is
//!   decided per segment that depends on what another segment holds — which is the
//!   whole content of [`collapse`].
//! * **Exact aggregations.** Including `cardinality`, which is a real distinct count
//!   rather than a sketch; see [`aggs`] for why that is the right call here and not
//!   in a sharded engine.
//! * **Deadlines return partial results.** A search past `timeout_ms` stops and sets
//!   `timed_out`, it does not error. See [`deadline`].
//!
//! # What it does not do
//!
//! * It does not fetch `_source`. Hits come back with `source: None`; the document
//!   store is immediately consistent and the index is not, so the API layer fills
//!   `_source` from `wagon-docstore` rather than from stored fields here.
//! * It does not compile queries. A `filter` aggregation over a text query needs a
//!   [`filter::TantivyQueryPredicate`] built by `wagon-query`.
//!
//! # Totals
//!
//! `total` is always exact (unless a deadline cut the search short): sorted
//! collection visits every matching document, so there is nothing to save by not
//! counting them. `SearchRequest::track_total_hits` therefore changes nothing.

pub mod aggs;
pub mod candidate;
pub mod collapse;
pub mod collector;
pub mod cursor;
pub mod deadline;
pub mod drive;
pub mod eval;
pub mod fields;
pub mod filter;
pub mod sign;
pub mod sketch;
pub mod sort;
pub mod top_hits;

#[cfg(test)]
mod testfix;
#[cfg(test)]
mod tests;

pub use aggs::{AggFruits, AggsCollector, AggsPlan, FilterCompiler};
pub use candidate::Candidate;
pub use collapse::{CollapseCollector, CollapsedHits, Group};
pub use collector::{Collected, SearchCollector};
pub use cursor::{AfterPoint, CursorKey, DEFAULT_TTL_MS};
pub use deadline::Deadline;
pub use eval::{DocScorer, EvalEnv};
pub use filter::{FastFieldPredicate, PredicateFactory, TantivyQueryPredicate};
pub use sort::{CompiledSort, SortKeySpec, SortValue};
pub use top_hits::{TopHits, TopHitsCollector};

use crate::eval::SegmentEval;
use crate::fields::SegmentFastFields;
use std::collections::HashMap;

use std::sync::Arc;
use std::time::Instant;
use wagon_core::store::CounterView;
use wagon_core::{Hit, Result, SearchRequest, SearchResponse, WagonError};
use wagon_index::IndexReader;

/// Everything a search needs besides the request and the compiled query.
pub struct SearchCtx<'a> {
    /// The point-in-time reader the whole request runs against.
    pub reader: &'a IndexReader,
    /// One counter snapshot per request. Taking a snapshot shallow-copies the
    /// counter store's shards, so it is taken once here and shared by every
    /// collector and scorer; a per-segment snapshot would cost more and could let
    /// two segments of one response disagree about a document's counters.
    pub counters: Option<Arc<dyn CounterView>>,
    /// Secret the cursors in this response are signed with.
    pub cursor_key: &'a CursorKey,
    /// How long a cursor this response issues stays valid.
    pub cursor_ttl_ms: u64,
    /// Epoch milliseconds, fixed for the request.
    pub now_ms: i64,
    /// Collection statistics to score against, when they are not this
    /// reader's own.
    ///
    /// BM25 weights a term by how rare it is in a collection. One index is its
    /// own collection and this stays `None`. A query fanned out over shards is
    /// not: each shard would weigh terms against its own slice, and the
    /// resulting scores could not be compared, so merging them would order the
    /// results wrongly. Passing the summed statistics of every shard makes
    /// each shard score as though it held the whole corpus, which is what
    /// makes a merged ranking mean anything.
    pub stats: Option<Arc<dyn tantivy::query::Bm25StatisticsProvider + Send + Sync>>,
    /// Documents between two readings of the clock. The default amortises
    /// `Instant::now` away; lower it to make a deadline bite sooner at the cost of
    /// a clock read per few documents.
    pub deadline_check_every: u32,
    /// Collect aggregations but hand back the unrendered fruits.
    ///
    /// Set by a caller fanning one query over several shards of one index:
    /// it merges every shard's fruits and renders once, which is exact where
    /// merging each shard's finished aggregations would not be. See
    /// [`SearchOutcome::agg_parts`].
    pub defer_aggs: bool,
}

impl<'a> SearchCtx<'a> {
    pub fn new(reader: &'a IndexReader, cursor_key: &'a CursorKey) -> Self {
        SearchCtx {
            reader,
            counters: None,
            cursor_key,
            cursor_ttl_ms: DEFAULT_TTL_MS,
            now_ms: now_ms(),
            deadline_check_every: deadline::DEFAULT_CHECK_EVERY,
            stats: None,
            defer_aggs: false,
        }
    }

    /// Collect aggregations without rendering them; see the field.
    #[must_use]
    pub fn with_deferred_aggs(mut self) -> Self {
        self.defer_aggs = true;
        self
    }

    pub fn with_counters(mut self, counters: Arc<dyn CounterView>) -> Self {
        self.counters = Some(counters);
        self
    }

    /// Score against these collection statistics instead of the reader's own.
    /// See the field's documentation for when that is necessary.
    #[must_use]
    pub fn with_statistics(
        mut self,
        stats: Arc<dyn tantivy::query::Bm25StatisticsProvider + Send + Sync>,
    ) -> Self {
        self.stats = Some(stats);
        self
    }
}

/// Wall clock in epoch milliseconds.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Run one search.
///
/// `query` is the request's query already compiled by `wagon-query` against this
/// reader. Hits come back without `_source`; the caller fills it from the document
/// store.
///
/// # Cursors
///
/// `SearchRequest::cursor` drives deep iteration:
///
/// * absent — classic `from`/`size` paging, no cursor in the response;
/// * `Some("")` — open an iteration: the first `size` hits, plus a cursor;
/// * `Some(token)` — continue: the `size` hits after that point, plus a cursor.
///
/// A cursor is returned for as long as the page is full. An empty page ends the
/// iteration and returns no cursor, so a caller can loop until it stops getting one.
/// The second ranking phase: re-score the first phase's window, reorder it,
/// and cut the requested page from the result.
///
/// This runs after the segments have been merged, so the window it sees is
/// this shard's genuine top `window` rather than a per-segment one -- a
/// document that lost its own segment but would have won the shard is still
/// here. What it cannot see is a document the first phase dropped, which is
/// the trade [`Rerank`](wagon_core::search::Rerank) documents.
///
/// Survivors are grouped by segment so each segment's columns are opened
/// once rather than once per document. The expression is compiled once for
/// the whole phase.
fn rescore(
    hits: &mut Vec<Candidate>,
    rerank: &wagon_core::search::Rerank,
    env: &Arc<EvalEnv>,
    reader: &IndexReader,
    from: usize,
    size: usize,
) -> Result<()> {
    if hits.is_empty() {
        return Ok(());
    }
    let expr = wagon_expr::Expr::compile(&rerank.expr)?;

    // Group by segment, keeping each hit's place so the scores can be put
    // back where they came from.
    let mut by_segment: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, hit) in hits.iter().enumerate() {
        by_segment.entry(hit.segment).or_default().push(i);
    }

    let searcher = reader.searcher();
    for (segment, positions) in by_segment {
        let Some(seg_reader) = searcher.segment_readers().get(segment as usize) else {
            // The segment went away between collection and now: a merge
            // committed under us. Leaving the first phase's score is the
            // honest answer -- better than dropping the document.
            continue;
        };
        let ff = Arc::new(SegmentFastFields::open(&env.fields, seg_reader)?);
        let eval = SegmentEval::new(env.clone(), ff);
        for i in positions {
            eval.position(hits[i].doc, hits[i].score);
            // A document the expression cannot score keeps the first
            // phase's score rather than becoming zero, which would bury it
            // for a reason the caller never asked for.
            if let Some(score) = expr.score(&eval) {
                hits[i].score = score as f32;
            }
        }
    }

    // Reorder by the new score, tie-broken on the document id so two runs
    // over the same data agree.
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.id_ord.cmp(&b.id_ord))
            .then_with(|| a.doc.cmp(&b.doc))
    });

    // And cut the page the caller actually asked for.
    if from >= hits.len() {
        hits.clear();
    } else {
        hits.drain(..from);
        hits.truncate(size);
    }
    Ok(())
}

pub fn search(
    ctx: &SearchCtx<'_>,
    req: &SearchRequest,
    query: &dyn tantivy::query::Query,
) -> Result<SearchResponse> {
    search_with(ctx, req, query, None)
}

/// [`search`], with a compiler for the queries inside `filter` aggregations.
///
/// This crate deliberately does not depend on `wagon-query`, so it cannot
/// compile a text query itself; its own `filter` aggregations go through the
/// fast-field predicate, which refuses one. A caller that *does* have a query
/// compiler passes it here and gets `filter` aggregations over `match`,
/// `phrase`, `fuzzy` and `prefix`.
///
/// This exists because the alternative was a second copy of this function in
/// `wagon-api`, and there was one: it was written when `search` was shorter,
/// and it did not grow the branch that scores against supplied collection
/// statistics when `search` did. The result was that every sharded search
/// scored each shard against its own numbers while the code that computed the
/// summed ones looked correct and ran on every query. A parameter is cheaper
/// than a copy.
pub fn search_with(
    ctx: &SearchCtx<'_>,
    req: &SearchRequest,
    query: &dyn tantivy::query::Query,
    make_filter: Option<&FilterCompiler>,
) -> Result<SearchResponse> {
    Ok(search_outcome(ctx, req, query, make_filter)?.response)
}

/// What one search collected: the response, and -- when
/// [`SearchCtx::defer_aggs`] was set -- the aggregation fruits before
/// rendering.
pub struct SearchOutcome {
    pub response: SearchResponse,
    /// The plan and the unrendered fruits, when they were asked for.
    ///
    /// Every shard of one index compiles the same plan from the same request
    /// against the same schema, so any shard's plan renders any shard's
    /// fruits. Concatenate the fruits and call
    /// [`AggsPlan::merge`] once.
    pub agg_parts: Option<(Arc<AggsPlan>, Vec<AggFruits>)>,
}

/// [`search_with`], keeping the unrendered aggregation fruits.
pub fn search_outcome(
    ctx: &SearchCtx<'_>,
    req: &SearchRequest,
    query: &dyn tantivy::query::Query,
    make_filter: Option<&FilterCompiler>,
) -> Result<SearchOutcome> {
    let started = Instant::now();
    let reader = ctx.reader;
    let schema = Arc::new(reader.schema().clone());

    let env = Arc::new(EvalEnv {
        params: req.params.clone(),
        counters: ctx.counters.clone(),
        now_ms: ctx.now_ms,
        fields: reader.fields().clone(),
        schema: schema.clone(),
    });

    let sort = Arc::new(CompiledSort::compile(&req.sort, &schema)?);
    let deadline = Arc::new(Deadline::with_check_every(
        req.timeout_ms,
        ctx.deadline_check_every,
    ));
    let pit = reader.generation();

    req.check_search_after(&schema)?;

    // An empty token opens an iteration; a non-empty one continues it.
    let after = match req.cursor.as_deref() {
        None if !req.search_after.is_empty() => {
            Some(Arc::new(AfterPoint::from_values(&req.search_after)))
        }
        None | Some("") => None,
        Some(token) => Some(Arc::new(cursor::decode(
            ctx.cursor_key,
            token,
            pit,
            ctx.now_ms,
            sort.len(),
        )?)),
    };

    let mut collector = SearchCollector::new(reader.fields().clone(), deadline.clone())
        .scoring_for_query(req.query.matches_by_score());

    match &req.collapse {
        Some(collapse) => {
            let mut c = CollapseCollector::new(
                collapse,
                sort.clone(),
                env.clone(),
                req.from,
                req.size,
                deadline.clone(),
            )?;
            if let Some(after) = &after {
                c = c.after(after.clone());
            }
            collector = collector.with_collapse(c);
        }
        None => {
            // With a second phase, the first collects the window rather
            // than the page: the page is cut after `expr` has reordered it.
            let (from, size) = match &req.rerank {
                Some(r) => (0, r.window.max(req.from + req.size)),
                None => (req.from, req.size),
            };
            let mut c =
                TopHitsCollector::new(sort.clone(), env.clone(), from, size, deadline.clone())?;
            if let Some(after) = &after {
                c = c.after(after.clone());
            }
            collector = collector.with_top_hits(c);
        }
    }

    if !req.aggs.is_empty() {
        let plan = Arc::new(match make_filter {
            Some(make) => AggsPlan::compile_with(&req.aggs, &env, make)?,
            None => AggsPlan::compile(&req.aggs, &env)?,
        });
        collector = collector.with_aggs(AggsCollector::new(plan, env.clone(), deadline.clone()));
        if ctx.defer_aggs {
            collector = collector.with_deferred_aggs();
        }
    }

    let collected = match &ctx.stats {
        Some(stats) => {
            reader
                .searcher()
                .search_with_statistics_provider(query, &collector, stats.as_ref())
        }
        None => reader.searcher().search(query, &collector),
    }
    .map_err(|e| {
        // An aggregation that refused the request raised a `WagonError` with
        // its own status; the collector trait could only carry it out as a
        // `TantivyError`, so take the original back rather than calling a
        // bad request an internal failure.
        if let Some(inner) = collector.take_agg_failure() {
            return inner;
        }
        WagonError::Internal(format!("collection failed: {e}"))
    })?;

    let total = collected.total();
    #[allow(unused_mut)]
    let mut collected = collected;
    if let Some(rerank) = &req.rerank {
        if let Some(top) = collected.top.as_mut() {
            rescore(&mut top.hits, rerank, &env, reader, req.from, req.size)?;
        }
    }
    let collected = collected;
    let mut last: Option<Candidate> = None;
    let hits: Vec<Hit> = match (collected.top, collected.collapsed) {
        (Some(top), _) => {
            last = top.hits.last().cloned();
            top.hits.into_iter().map(Candidate::into_hit).collect()
        }
        (None, Some(collapsed)) => collapsed
            .groups
            .into_iter()
            .map(|group| {
                let mut docs = group.docs.into_iter();
                let best = docs.next().expect("a group always holds its best document");
                last = Some(best.clone());
                let mut hit = best.into_hit();
                hit.inner_hits = docs.map(Candidate::into_hit).collect();
                hit
            })
            .collect(),
        (None, None) => Vec::new(),
    };

    let next_cursor = match (&req.cursor, &last) {
        (Some(_), Some(last)) if hits.len() == req.size => Some(cursor::encode(
            ctx.cursor_key,
            pit,
            ctx.now_ms,
            ctx.cursor_ttl_ms,
            last,
        )),
        _ => None,
    };

    Ok(SearchOutcome {
        response: SearchResponse {
            took_ms: started.elapsed().as_millis() as u64,
            total,
            timed_out: collected.timed_out,
            hits,
            aggs: collected.aggs,
            cursor: next_cursor,
        },
        agg_parts: collected.agg_parts,
    })
}
