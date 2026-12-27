//! What a single search is allowed to cost.
//!
//! A query can be perfectly valid and still be a denial of service. A
//! `terms` filter with a million values, a `bool` with a hundred thousand
//! clauses, a `size` of two billion, a `cardinality` aggregation over a
//! near-unique field: each is legal, each allocates in proportion to what it
//! asks for, and none of them is stopped by a deadline until the memory has
//! already been taken. The deadline ends the request; it does not give back
//! the gigabyte.
//!
//! So the shape of the request is checked before any of it runs. The limits
//! below are the ones other engines settled on, for the same reasons -- 1024
//! boolean clauses and 65,536 aggregation buckets are Lucene's and
//! Elasticsearch's numbers -- because a caller porting a working query
//! should not discover a lower ceiling here.
//!
//! Every one of them can be raised, including to no limit at all. The
//! default is a limit because the failure mode of having none is an
//! out-of-memory kill, which takes down every other request on the node.

use crate::query::Query;
use crate::search::{Aggregation, SearchRequest};
use crate::{Result, WagonError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Hits returned in one response.
    pub max_size: usize,
    /// How far into the result set `from` may skip. Deep paging costs the
    /// whole prefix: `from: 1_000_000` collects a million hits to discard
    /// them. Cursors exist for this and cost nothing extra.
    pub max_from: usize,
    /// Leaf clauses in the whole query tree. Lucene's default is 1024.
    pub max_clauses: usize,
    /// How deeply queries may nest.
    pub max_depth: usize,
    /// Values in one `terms` query.
    pub max_terms: usize,
    /// Buckets an aggregation may produce. Elasticsearch's default.
    pub max_agg_buckets: usize,
    /// Documents returned per collapsed group.
    pub max_inner_hits: usize,
    /// Characters in a `regexp` or `wildcard` pattern. A short pattern can
    /// still be slow, but a long one is reliably worse.
    pub max_pattern_len: usize,
    /// Sort keys. Each one is another column read per candidate document.
    pub max_sort_keys: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_size: 10_000,
            max_from: 10_000,
            max_clauses: 1024,
            max_depth: 20,
            max_terms: 65_536,
            max_agg_buckets: 65_536,
            max_inner_hits: 100,
            max_pattern_len: 1_000,
            max_sort_keys: 16,
        }
    }
}

impl Limits {
    /// No limits at all. For a trusted single-tenant deployment that would
    /// rather have the query than the ceiling.
    pub fn unlimited() -> Self {
        Limits {
            max_size: usize::MAX,
            max_from: usize::MAX,
            max_clauses: usize::MAX,
            max_depth: usize::MAX,
            max_terms: usize::MAX,
            max_agg_buckets: usize::MAX,
            max_inner_hits: usize::MAX,
            max_pattern_len: usize::MAX,
            max_sort_keys: usize::MAX,
        }
    }

    pub fn check(&self, req: &SearchRequest) -> Result<()> {
        if req.size > self.max_size {
            return Err(too_costly(format!(
                "size is {} and the limit is {}. To read more than that, use a cursor: \
                 it pages without collecting the whole prefix each time",
                req.size, self.max_size
            )));
        }
        if req.from > self.max_from {
            return Err(too_costly(format!(
                "from is {} and the limit is {}. Paging this deep collects and throws \
                 away every hit before it; a cursor does not",
                req.from, self.max_from
            )));
        }
        if req.sort.len() > self.max_sort_keys {
            return Err(too_costly(format!(
                "{} sort keys, and the limit is {}",
                req.sort.len(),
                self.max_sort_keys
            )));
        }
        if let Some(c) = &req.collapse {
            if let Some(n) = c.inner_hits {
                if n > self.max_inner_hits {
                    return Err(too_costly(format!(
                        "collapse asks for {n} inner hits per group, and the limit is {}",
                        self.max_inner_hits
                    )));
                }
            }
        }
        self.check_query(&req.query)?;
        self.check_aggs(&req.aggs)?;
        Ok(())
    }

    /// Walk the query, counting as we go.
    ///
    /// Iterative rather than recursive on purpose. A recursive walk over a
    /// deeply nested query would overflow the stack while measuring how
    /// deeply nested it is, which is a poor way to enforce a depth limit.
    /// (serde_json's own recursion limit stops the worst of it at parse time,
    /// but relying on another crate's default to keep this one from crashing
    /// is not a thing to rely on.)
    pub fn check_query(&self, root: &Query) -> Result<()> {
        let mut clauses = 0usize;
        let mut stack: Vec<(&Query, usize)> = vec![(root, 1)];

        while let Some((q, depth)) = stack.pop() {
            if depth > self.max_depth {
                return Err(too_costly(format!(
                    "the query nests more than {} deep",
                    self.max_depth
                )));
            }
            let mut push = |q: &'static ()| {
                let _ = q;
            };
            let _ = &mut push;

            match q {
                Query::MatchAll | Query::MatchNone => {}
                Query::Terms { values, field } => {
                    if values.len() > self.max_terms {
                        return Err(too_costly(format!(
                            "the terms query on {field} has {} values, and the limit is {}",
                            values.len(),
                            self.max_terms
                        )));
                    }
                    // Each value is a term lookup, so a terms query costs
                    // what that many clauses cost.
                    clauses = clauses.saturating_add(values.len().max(1));
                }
                Query::Regexp { pattern, field, .. } | Query::Wildcard { pattern, field, .. } => {
                    if pattern.chars().count() > self.max_pattern_len {
                        return Err(too_costly(format!(
                            "the pattern on {field} is {} characters, and the limit is {}",
                            pattern.chars().count(),
                            self.max_pattern_len
                        )));
                    }
                    clauses = clauses.saturating_add(1);
                }
                Query::Bool {
                    must,
                    should,
                    filter,
                    must_not,
                    ..
                } => {
                    for group in [must, should, filter, must_not] {
                        for child in group {
                            stack.push((child, depth + 1));
                        }
                    }
                }
                Query::DisMax { queries, .. } => {
                    for child in queries {
                        stack.push((child, depth + 1));
                    }
                }
                Query::ConstScore { query, .. }
                | Query::Boost { query, .. }
                | Query::ScriptScore { query, .. }
                | Query::ScriptFilter { query, .. } => {
                    stack.push((query, depth + 1));
                }
                _ => {
                    clauses = clauses.saturating_add(1);
                }
            }

            if clauses > self.max_clauses {
                return Err(too_costly(format!(
                    "the query has more than {} clauses. Lucene and Elasticsearch stop \
                     at the same number, for the same reason: each clause is another \
                     postings list held open for the whole search",
                    self.max_clauses
                )));
            }
        }
        Ok(())
    }

    /// Each word of a suggestion walks part of the term dictionary, so what is
    /// limited is how much text there is and how many times it is asked about.
    pub fn check_suggest(
        &self,
        specs: &std::collections::BTreeMap<String, crate::suggest::TermSuggest>,
    ) -> Result<()> {
        if specs.len() > self.max_sort_keys {
            return Err(WagonError::BadRequest(format!(
                "{} suggesters in one request is over the limit of {}",
                specs.len(),
                self.max_sort_keys
            )));
        }
        for (name, spec) in specs {
            let bad = |why: String| WagonError::BadRequest(format!("suggester `{name}`: {why}"));
            let length = spec.text.chars().count();
            if length > self.max_pattern_len {
                return Err(bad(format!(
                    "a text of {length} characters is over the limit of {}",
                    self.max_pattern_len
                )));
            }
            if spec.size > self.max_size {
                return Err(bad(format!(
                    "size {} is over the limit of {}",
                    spec.size, self.max_size
                )));
            }
            if !(1..=2).contains(&spec.max_edits) {
                return Err(bad(format!(
                    "max_edits must be 1 or 2, got {}",
                    spec.max_edits
                )));
            }
        }
        Ok(())
    }

    fn check_aggs(&self, aggs: &std::collections::BTreeMap<String, Aggregation>) -> Result<()> {
        let total = self.count_buckets(aggs, 1)?;
        if total > self.max_agg_buckets {
            return Err(too_costly(format!(
                "these aggregations would produce {total} buckets, and the limit is {}. \
                 Every bucket is held in memory until the response is built",
                self.max_agg_buckets
            )));
        }
        Ok(())
    }

    fn count_buckets(
        &self,
        aggs: &std::collections::BTreeMap<String, Aggregation>,
        depth: usize,
    ) -> Result<usize> {
        if depth > self.max_depth {
            return Err(too_costly(format!(
                "the aggregations nest more than {} deep",
                self.max_depth
            )));
        }
        let mut total = 0usize;
        for agg in aggs.values() {
            let n = match agg {
                Aggregation::Terms { size, .. } => *size,
                // Every range carries its own copy of the sub-aggregations.
                Aggregation::Range { ranges, aggs, .. } => ranges
                    .len()
                    .saturating_mul(1usize.saturating_add(self.count_buckets(aggs, depth + 1)?)),
                // A metric aggregation is one number, but `cardinality` is
                // the expensive one on this list: it holds every distinct
                // value seen. It is bounded by the data and not by the
                // request, so there is nothing here to count -- see the note
                // in the module docs about what this check does not cover.
                Aggregation::Cardinality { .. }
                | Aggregation::ValueCount { .. }
                | Aggregation::Stats { .. }
                // Bounded by `sketch::MAX_BUCKETS` whatever the data does,
                // which is why it is not counted against the bucket limit.
                | Aggregation::Percentiles { .. }
                | Aggregation::PercentileRanks { .. } => 1,
                // A histogram's buckets come from the data, not the request,
                // so the request cannot be read to find how many there will
                // be. What it can be read for is the shape that makes the
                // count explode: a narrow interval over a wide field. The
                // collector caps the live bucket count against this same
                // limit and fails the search when it is passed, which is the
                // check that actually holds; counting one here keeps a
                // thousand histograms in one request from slipping under a
                // limit meant to stop ten.
                Aggregation::DateHistogram { aggs, .. } => {
                    1usize.saturating_add(self.count_buckets(aggs, depth + 1)?)
                }
                // Not one bucket: `size` whole documents, kept per bucket of
                // whatever encloses it. A `top_hits` of 100 under a `terms`
                // of 1000 is 100,000 documents held during collection, which
                // is the one aggregation here whose cost the request states
                // outright. Counting it as 1, the way the other metrics are
                // counted, would let exactly that through a limit meant to
                // stop it.
                Aggregation::TopHits { size } => *size,
                Aggregation::Filter { query, aggs } => {
                    self.check_query(query)?;
                    1usize.saturating_add(self.count_buckets(aggs, depth + 1)?)
                }
                // Each bucket is its own predicate, run over every matching
                // document, and carries its own copy of the sub-aggregations.
                // Counting the whole thing as one would let a request ask for
                // a thousand filters under a limit meant to stop ten.
                Aggregation::Filters { buckets, aggs, .. } => {
                    let mut n = 0usize;
                    let sub = self.count_buckets(aggs, depth + 1)?;
                    for b in buckets {
                        self.check_query(&b.query)?;
                        n = n.saturating_add(1usize.saturating_add(sub));
                        if n > self.max_agg_buckets {
                            return Ok(n);
                        }
                    }
                    n
                }
            };
            total = total.saturating_add(n);
            if total > self.max_agg_buckets {
                return Ok(total);
            }
        }
        Ok(total)
    }
}

fn too_costly(msg: String) -> WagonError {
    WagonError::TooCostly(format!("this request asks for too much: {msg}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{Collapse, SortKey};
    use crate::Value;
    use std::collections::BTreeMap;

    fn req() -> SearchRequest {
        SearchRequest {
            rerank: None,
            index: "i".into(),
            query: Query::MatchAll,
            from: 0,
            size: 10,
            sort: vec![],
            collapse: None,
            aggs: BTreeMap::new(),
            source: vec![],
            source_exclude: Vec::new(),
            params: BTreeMap::new(),
            timeout_ms: None,
            track_total_hits: false,
            routing: None,
            cursor: None,
            highlight: None,
            search_after: Vec::new(),
            post_filter: None,
        }
    }

    fn term(i: usize) -> Query {
        Query::Term {
            field: "f".into(),
            value: Value::Str(format!("{i}")),
            case_insensitive: false,
        }
    }

    #[test]
    fn an_ordinary_request_passes() {
        assert!(Limits::default().check(&req()).is_ok());
    }

    #[test]
    fn a_huge_size_is_refused_and_the_message_names_the_way_out() {
        let mut r = req();
        r.size = 1_000_000;
        let e = Limits::default().check(&r).unwrap_err();
        assert_eq!(e.status_code(), 400);
        assert!(e.to_string().contains("cursor"), "{e}");
    }

    #[test]
    fn deep_paging_is_refused() {
        let mut r = req();
        r.from = 5_000_000;
        assert!(Limits::default().check(&r).is_err());
    }

    #[test]
    fn a_terms_query_with_too_many_values_is_refused() {
        let mut r = req();
        r.query = Query::Terms {
            field: "f".into(),
            values: (0..100_000).map(Value::I64).collect(),
        };
        let e = Limits::default().check(&r).unwrap_err();
        assert!(e.to_string().contains("terms query"), "{e}");
    }

    #[test]
    fn every_range_counts_its_own_sub_aggregations() {
        let ranges = |n: usize, aggs| crate::search::Aggregation::Range {
            field: "f".into(),
            ranges: vec![
                crate::search::RangeBucket {
                    key: None,
                    from: None,
                    to: None,
                };
                n
            ],
            aggs,
        };
        let mut r = req();
        let inner = BTreeMap::from([("in".to_string(), ranges(300, BTreeMap::new()))]);
        r.aggs = BTreeMap::from([("out".to_string(), ranges(200, inner.clone()))]);
        assert!(Limits::default().check(&r).is_ok());
        r.aggs = BTreeMap::from([("out".to_string(), ranges(300, inner))]);
        assert!(Limits::default().check(&r).is_err());
    }

    #[test]
    fn a_bool_with_too_many_clauses_is_refused() {
        let mut r = req();
        r.query = Query::Bool {
            must: (0..5000).map(term).collect(),
            should: vec![],
            filter: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };
        let e = Limits::default().check(&r).unwrap_err();
        assert!(e.to_string().contains("clauses"), "{e}");
    }

    #[test]
    fn clauses_are_counted_across_the_whole_tree_not_per_bool() {
        // Three bools of 400 each is 1200 clauses, over the 1024 limit, even
        // though no single bool exceeds it.
        let leaf = |n: usize| Query::Bool {
            must: (0..n).map(term).collect(),
            should: vec![],
            filter: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };
        let mut r = req();
        r.query = Query::Bool {
            must: vec![leaf(400), leaf(400), leaf(400)],
            should: vec![],
            filter: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };
        assert!(Limits::default().check(&r).is_err());
    }

    #[test]
    fn a_query_just_under_the_limit_is_allowed() {
        let mut r = req();
        r.query = Query::Bool {
            must: (0..1000).map(term).collect(),
            should: vec![],
            filter: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };
        assert!(
            Limits::default().check(&r).is_ok(),
            "1000 < 1024 should pass"
        );
    }

    #[test]
    fn a_query_nested_past_the_limit_is_refused() {
        // 25 levels, which is a depth a client can actually send: well
        // inside serde_json's own parse-depth limit, and past ours.
        let mut q = Query::MatchAll;
        for _ in 0..25 {
            q = Query::ConstScore {
                query: Box::new(q),
                boost: None,
            };
        }
        let mut r = req();
        r.query = q;
        let e = Limits::default().check(&r).unwrap_err();
        assert!(e.to_string().contains("nests more than"), "{e}");
    }

    #[test]
    fn the_depth_check_itself_does_not_recurse() {
        // 100,000 levels. A recursive checker overflows the stack here
        // instead of returning an error, which would make the depth limit
        // crash on exactly the input it exists to refuse.
        //
        // The query is deliberately leaked rather than dropped: `Query`'s
        // derived `Drop` walks the same chain recursively and would overflow
        // during teardown, which has nothing to do with what is being tested
        // and cannot be reached over HTTP anyway -- see the test below.
        let mut q = Query::MatchAll;
        for _ in 0..100_000 {
            q = Query::ConstScore {
                query: Box::new(q),
                boost: None,
            };
        }
        let result = Limits::default().check_query(&q);
        std::mem::forget(q);
        let e = result.unwrap_err();
        assert!(e.to_string().contains("nests more than"), "{e}");
    }

    #[test]
    fn deeply_nested_json_never_becomes_a_query_at_all() {
        // The first line of defence is serde_json's own parse-depth limit,
        // which this asserts rather than assumes: if a future change turned
        // it off, the checker above would be the only thing standing between
        // a hostile body and a stack overflow in `Drop`.
        let mut json = String::new();
        for _ in 0..5_000 {
            json.push_str(r#"{"type":"const_score","query":"#);
        }
        json.push_str(r#"{"type":"match_all"}"#);
        for _ in 0..5_000 {
            json.push('}');
        }
        let parsed: std::result::Result<Query, _> = serde_json::from_str(&json);
        assert!(
            parsed.is_err(),
            "serde_json accepted 5,000 levels of nesting; the parse-depth limit is off"
        );
    }

    #[test]
    fn a_long_pattern_is_refused() {
        let mut r = req();
        r.query = Query::Regexp {
            field: "f".into(),
            pattern: "a".repeat(5000),
            case_insensitive: false,
        };
        let e = Limits::default().check(&r).unwrap_err();
        assert!(e.to_string().contains("pattern"), "{e}");
    }

    #[test]
    fn too_many_aggregation_buckets_is_refused() {
        let mut r = req();
        r.aggs.insert(
            "big".into(),
            Aggregation::Terms {
                aggs: Default::default(),
                field: "f".into(),
                size: 1_000_000,
            },
        );
        let e = Limits::default().check(&r).unwrap_err();
        assert!(e.to_string().contains("buckets"), "{e}");
    }

    /// A `filters` aggregation runs one predicate per bucket over every
    /// matching document, so a thousand buckets is a thousand filters. If it
    /// counted as one, the limit meant to stop ten would let through any
    /// number.
    #[test]
    fn a_filters_aggregation_costs_one_per_bucket() {
        let mut r = req();
        r.aggs.insert(
            "many".into(),
            Aggregation::Filters {
                buckets: (0..100_000)
                    .map(|i| crate::search::FilterBucket {
                        key: format!("b{i}"),
                        query: Query::MatchAll,
                    })
                    .collect(),
                aggs: BTreeMap::new(),
                anonymous: false,
            },
        );
        let e = Limits::default().check(&r).unwrap_err();
        assert!(e.to_string().contains("buckets"), "{e}");
    }

    /// And a modest one is not refused, so the check counts rather than
    /// simply disliking the shape.
    #[test]
    fn a_small_filters_aggregation_is_allowed() {
        let mut r = req();
        r.aggs.insert(
            "few".into(),
            Aggregation::Filters {
                buckets: (0..5)
                    .map(|i| crate::search::FilterBucket {
                        key: format!("b{i}"),
                        query: Query::MatchAll,
                    })
                    .collect(),
                aggs: BTreeMap::new(),
                anonymous: false,
            },
        );
        assert!(Limits::default().check(&r).is_ok());
    }

    #[test]
    fn buckets_are_summed_across_aggregations() {
        let mut r = req();
        for i in 0..10 {
            r.aggs.insert(
                format!("a{i}"),
                Aggregation::Terms {
                    aggs: Default::default(),
                    field: "f".into(),
                    size: 10_000,
                },
            );
        }
        // 100,000 buckets over ten aggregations, none of them over the limit
        // alone.
        assert!(Limits::default().check(&r).is_err());
    }

    #[test]
    fn a_query_inside_a_filter_aggregation_is_checked_too() {
        let mut r = req();
        r.aggs.insert(
            "f".into(),
            Aggregation::Filter {
                query: Box::new(Query::Terms {
                    field: "f".into(),
                    values: (0..100_000).map(Value::I64).collect(),
                }),
                aggs: BTreeMap::new(),
            },
        );
        let e = Limits::default().check(&r).unwrap_err();
        assert!(e.to_string().contains("terms query"), "{e}");
    }

    #[test]
    fn too_many_inner_hits_is_refused() {
        let mut r = req();
        r.collapse = Some(Collapse {
            field: "f".into(),
            inner_hits: Some(10_000),
        });
        assert!(Limits::default().check(&r).is_err());
    }

    #[test]
    fn too_many_sort_keys_is_refused() {
        let mut r = req();
        r.sort = (0..100)
            .map(|i| SortKey {
                field: format!("f{i}"),
                desc: false,
                expr: None,
                missing_last: false,
            })
            .collect();
        assert!(Limits::default().check(&r).is_err());
    }

    #[test]
    fn unlimited_permits_what_default_refuses() {
        let mut r = req();
        r.size = 100_000_000;
        r.from = 100_000_000;
        r.query = Query::Bool {
            must: (0..50_000).map(term).collect(),
            should: vec![],
            filter: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };
        assert!(Limits::default().check(&r).is_err());
        assert!(Limits::unlimited().check(&r).is_ok());
    }

    #[test]
    fn the_refusal_is_a_400_and_not_a_500() {
        // It is the caller's request that is wrong, and retrying it unchanged
        // will fail again. A 5xx would have them retry.
        let mut r = req();
        r.size = usize::MAX;
        assert_eq!(Limits::default().check(&r).unwrap_err().status_code(), 400);
    }
}
