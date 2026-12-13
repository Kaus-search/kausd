//! Driving `kaus-collect` with a `kaus-query`-backed predicate factory.
//!
//! This mirrors [`kaus_collect::search`] exactly, with one difference:
//! aggregation plans are built with [`AggsPlan::compile_with`] and a factory
//! that compiles a `filter` aggregation's query through `kaus-query`, so a
//! `filter` aggregation over `match`, `phrase`, `fuzzy` or `prefix` works.
//!
//! `kaus-collect` cannot do that itself — it does not depend on `kaus-query`, by
//! design — and its own `search` entry point therefore uses the fast-field
//! predicate, which refuses a text query at compile time. The clean fix is a
//! `kaus_collect::search_with(ctx, req, query, factory)` taking the factory; that
//! is a change to a finished crate, so it is reported rather than made, and this
//! function stands in until it exists. Everything else here — collectors,
//! ordering, collapse, deadlines, cursors — is `kaus-collect`'s.

use kaus_collect::{
    cursor, AggsCollector, AggsPlan, Candidate, CompiledSort, Deadline, EvalEnv, PredicateFactory,
    SearchCollector, SearchCtx, TantivyQueryPredicate, TopHitsCollector,
};
use kaus_collect::{CollapseCollector, TopHits};
use kaus_core::{Hit, KausError, Result, SearchRequest, SearchResponse};
use kaus_query::QueryCtx;
use std::sync::Arc;
use std::time::Instant;

pub fn search(
    ctx: &SearchCtx<'_>,
    req: &SearchRequest,
    query: &dyn tantivy::query::Query,
    query_ctx: &QueryCtx,
) -> Result<SearchResponse> {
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

    let after = match req.cursor.as_deref() {
        Some("") | None => None,
        Some(token) => Some(Arc::new(cursor::decode(
            ctx.cursor_key,
            token,
            pit,
            ctx.now_ms,
            sort.len(),
        )?)),
    };

    // `match_all` is the one query shape we can say matches every document just
    // by looking at it. That lets an aggregation-only request count whole
    // columns instead of walking the index. Anything else -- including a bool
    // that happens to match everything -- takes the walk, because being wrong
    // here means wrong counts, not slow ones.
    let mut collector = SearchCollector::new(reader.fields().clone(), deadline.clone())
        .matching_every_doc(matches!(req.query, kaus_core::Query::MatchAll));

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
            let mut c = TopHitsCollector::new(
                sort.clone(),
                env.clone(),
                req.from,
                req.size,
                deadline.clone(),
            )?;
            if let Some(after) = &after {
                c = c.after(after.clone());
            }
            collector = collector.with_top_hits(c);
        }
    }

    if !req.aggs.is_empty() {
        let plan = Arc::new(AggsPlan::compile_with(
            &req.aggs,
            &env,
            &|q: &kaus_core::Query, _env: &EvalEnv| {
                let compiled = kaus_query::compile(q, query_ctx)?;
                Ok(Arc::new(TantivyQueryPredicate::new(Arc::from(compiled)))
                    as Arc<dyn PredicateFactory>)
            },
        )?);
        collector = collector.with_aggs(AggsCollector::new(plan, env.clone(), deadline.clone()));
    }

    let collected = reader
        .searcher()
        .search(query, &collector)
        .map_err(|e| KausError::Internal(format!("collection failed: {e}")))?;

    let total = collected.total();
    let mut last: Option<Candidate> = None;
    let hits: Vec<Hit> = match (collected.top, collected.collapsed) {
        (Some(top), _) => {
            let TopHits { hits, .. } = top;
            last = hits.last().cloned();
            hits.into_iter().map(Candidate::into_hit).collect()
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

    Ok(SearchResponse {
        took_ms: started.elapsed().as_millis() as u64,
        total,
        timed_out: collected.timed_out,
        hits,
        aggs: collected.aggs,
        cursor: next_cursor,
    })
}
