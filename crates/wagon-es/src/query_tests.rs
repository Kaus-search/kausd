use super::query::translate_query;
use serde_json::json;
use wagon_core::query::MinimumShouldMatch;
use wagon_core::query::{Fuzziness, Query};

fn t(v: serde_json::Value) -> Query {
    translate_query(&v).unwrap_or_else(|e| panic!("{v} should translate: {e}"))
}

fn refused(v: serde_json::Value) -> String {
    match translate_query(&v) {
        Ok(q) => panic!("{v} should have been refused, became {q:?}"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn match_all_and_none() {
    assert_eq!(t(json!({"match_all": {}})), Query::MatchAll);
    assert_eq!(t(json!({"match_none": {}})), Query::MatchNone);
}

#[test]
fn a_term_takes_either_spelling() {
    let bare = t(json!({"term": {"status": "live"}}));
    let wrapped = t(json!({"term": {"status": {"value": "live"}}}));
    assert_eq!(bare, wrapped);
    assert!(matches!(bare, Query::Term { .. }));
}

#[test]
fn a_boosted_term_is_wrapped() {
    let q = t(json!({"term": {"status": {"value": "live", "boost": 2.0}}}));
    match q {
        Query::Boost { boost, query } => {
            assert_eq!(boost, 2.0);
            assert!(matches!(*query, Query::Term { .. }));
        }
        other => panic!("expected a boost, got {other:?}"),
    }
}

/// A boost of exactly 1 changes nothing, so it should not add a node.
#[test]
fn a_boost_of_one_is_not_wrapped() {
    let q = t(json!({"term": {"status": {"value": "live", "boost": 1.0}}}));
    assert!(matches!(q, Query::Term { .. }), "{q:?}");
}

#[test]
fn terms_finds_the_field_past_its_boost() {
    let q = t(json!({"terms": {"tags": ["a", "b"], "boost": 3.0}}));
    match q {
        Query::Boost { query, boost } => {
            assert_eq!(boost, 3.0);
            match *query {
                Query::Terms { field, values } => {
                    assert_eq!(field, "tags");
                    assert_eq!(values.len(), 2);
                }
                other => panic!("{other:?}"),
            }
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn range_takes_both_spellings_of_its_bounds() {
    let a = t(json!({"range": {"n": {"gte": 1, "lte": 10}}}));
    let b = t(json!({"range": {"n": {"from": 1, "to": 10}}}));
    assert_eq!(a, b);
    match a {
        Query::Range {
            gte, lte, gt, lt, ..
        } => {
            assert!(gte.is_some() && lte.is_some());
            assert!(gt.is_none() && lt.is_none());
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn match_carries_its_options() {
    let q = t(json!({"match": {"title": {
        "query": "hello world", "operator": "AND", "fuzziness": "AUTO", "boost": 2.0
    }}}));
    match q {
        Query::Match {
            field,
            text,
            operator,
            fuzziness,
            boost,
            ..
        } => {
            assert_eq!(field, "title");
            assert_eq!(text, "hello world");
            // Elasticsearch writes the operator in either case.
            assert_eq!(operator.as_deref(), Some("and"));
            assert!(matches!(fuzziness, Some(Fuzziness::Auto { .. })));
            assert_eq!(boost, Some(2.0));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn fuzziness_reads_a_number_a_string_and_auto() {
    for (given, want) in [
        (json!(2), Fuzziness::Exact(2)),
        (json!("2"), Fuzziness::Exact(2)),
    ] {
        let q = t(json!({"match": {"t": {"query": "x", "fuzziness": given}}}));
        match q {
            Query::Match { fuzziness, .. } => assert_eq!(fuzziness, Some(want)),
            other => panic!("{other:?}"),
        }
    }
    // `AUTO:3,6` is Elasticsearch's tuned form; the thresholds are its own, and
    // Wagon's Auto is taken rather than a half-translated version of them.
    let q = t(json!({"match": {"t": {"query": "x", "fuzziness": "AUTO:3,6"}}}));
    assert!(matches!(
        q,
        Query::Match {
            fuzziness: Some(Fuzziness::Auto { .. }),
            ..
        }
    ));
}

#[test]
fn match_phrase_keeps_its_slop() {
    let q = t(json!({"match_phrase": {"title": {"query": "a b", "slop": 2}}}));
    match q {
        Query::Phrase { slop, text, .. } => {
            assert_eq!(slop, 2);
            assert_eq!(text, "a b");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn match_bool_prefix_becomes_its_own_query() {
    let q = t(json!({"match_bool_prefix": {"name": {
        "query": "jo smi", "operator": "and", "minimum_should_match": 2
    }}}));
    match q {
        Query::MatchBoolPrefix {
            field,
            text,
            operator,
            minimum_should_match,
            ..
        } => {
            assert_eq!(field, "name");
            assert_eq!(text, "jo smi");
            assert_eq!(operator.as_deref(), Some("and"));
            assert_eq!(minimum_should_match, Some(MinimumShouldMatch::Count(2)));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn multi_match_reads_per_field_boosts() {
    let q = t(json!({"multi_match": {
        "query": "x", "fields": ["title^3", "body", "tag^0.5"]
    }}));
    match q {
        Query::MultiMatch { fields, .. } => {
            assert_eq!(fields.len(), 3);
            assert_eq!(fields[0].field, "title");
            assert_eq!(fields[0].boost, 3.0);
            assert_eq!(fields[1].boost, 1.0);
            assert_eq!(fields[2].boost, 0.5);
        }
        other => panic!("{other:?}"),
    }

    // A caret suffix that is not a number was taken as boost 1.0 and the
    // request looked accepted: the one shape of this bug that cannot be
    // seen in the response. Elasticsearch refuses it too.
    let msg = refused(json!({"multi_match": {"query": "x", "fields": ["title^tow"]}}));
    assert!(msg.contains("title^tow"), "{msg}");
}

/// `best_fields` is dis-max; `most_fields` adds. Getting this backwards changes
/// the ranking of every multi-field search, silently.
#[test]
fn multi_match_type_decides_whether_fields_compete_or_add() {
    let best = t(json!({"multi_match": {"query": "x", "fields": ["a"], "type": "best_fields"}}));
    match best {
        Query::MultiMatch { tie_breaker, .. } => assert_eq!(tie_breaker, Some(0.0)),
        other => panic!("{other:?}"),
    }
    let most = t(json!({"multi_match": {"query": "x", "fields": ["a"], "type": "most_fields"}}));
    match most {
        Query::MultiMatch { tie_breaker, .. } => assert_eq!(tie_breaker, None),
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_unknown_multi_match_type_is_refused() {
    let msg = refused(json!({"multi_match": {"query": "x", "fields": ["a"], "type": "nonsense"}}));
    assert!(msg.contains("nonsense"), "{msg}");
}

#[test]
fn dis_max_carries_its_tie_breaker() {
    let q = t(json!({"dis_max": {
        "queries": [{"term": {"a": 1}}, {"term": {"b": 2}}],
        "tie_breaker": 0.3
    }}));
    match q {
        Query::DisMax {
            queries,
            tie_breaker,
            ..
        } => {
            assert_eq!(queries.len(), 2);
            assert_eq!(tie_breaker, Some(0.3));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn bool_takes_one_clause_or_many() {
    let one = t(json!({"bool": {"must": {"term": {"a": 1}}}}));
    let many = t(json!({"bool": {"must": [{"term": {"a": 1}}]}}));
    assert_eq!(one, many);
}

#[test]
fn bool_keeps_every_section() {
    let q = t(json!({"bool": {
        "must": [{"term": {"a": 1}}],
        "should": [{"term": {"b": 2}}, {"term": {"c": 3}}],
        "filter": [{"term": {"d": 4}}],
        "must_not": [{"term": {"e": 5}}],
        "minimum_should_match": 1
    }}));
    match q {
        Query::Bool {
            must,
            should,
            filter,
            must_not,
            minimum_should_match,
        } => {
            assert_eq!(must.len(), 1);
            assert_eq!(should.len(), 2);
            assert_eq!(filter.len(), 1);
            assert_eq!(must_not.len(), 1);
            assert_eq!(minimum_should_match, Some(1));
        }
        other => panic!("{other:?}"),
    }
}

/// A percentage is resolved against the clauses that are right there, using
/// Elasticsearch's own rounding -- down, not nearest.
#[test]
fn a_percentage_minimum_should_match_is_resolved_exactly() {
    let three = |msm: serde_json::Value| {
        let q = t(json!({"bool": {
            "should": [{"term": {"a": 1}}, {"term": {"b": 2}}, {"term": {"c": 3}}],
            "minimum_should_match": msm
        }}));
        match q {
            Query::Bool {
                minimum_should_match,
                ..
            } => minimum_should_match,
            Query::MatchNone => Some(-1),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(three(json!("100%")), Some(3));
    // Two, not three: Elasticsearch rounds down.
    assert_eq!(three(json!("75%")), Some(2));
    assert_eq!(three(json!("50%")), Some(1));
    // None of them, which leaves the default: one has to match all the same.
    assert_eq!(three(json!("33%")), None);
    // A negative percentage means "all but this share".
    assert_eq!(three(json!("-33%")), Some(3));
    assert_eq!(three(json!("-50%")), Some(2));
    // A negative count means "all but this many".
    assert_eq!(three(json!(-1)), Some(2));
    // A plain count is itself, and more than there are cannot be met.
    assert_eq!(three(json!(2)), Some(2));
    assert_eq!(three(json!(9)), Some(-1));
    // Conditions: all of up to two, three quarters of up to nine.
    assert_eq!(three(json!("2<75% 9<-3")), Some(2));
    assert_eq!(three(json!("3 < 1")), Some(3));
}

#[test]
fn a_minimum_should_match_that_is_not_a_number_is_refused() {
    let msg = refused(json!({"bool": {"should": [], "minimum_should_match": "most"}}));
    assert!(msg.contains("most"), "{msg}");
}

#[test]
fn constant_score_wraps_its_filter() {
    let q = t(json!({"constant_score": {"filter": {"term": {"a": 1}}, "boost": 2.0}}));
    match q {
        Query::ConstScore { boost, query } => {
            assert_eq!(boost, Some(2.0));
            assert!(matches!(*query, Query::Term { .. }));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn boosting_demotes_rather_than_excludes() {
    let q = t(json!({"boosting": {
        "positive": {"term": {"a": 1}},
        "negative": {"term": {"b": 2}},
        "negative_boost": 0.2
    }}));
    let Query::Bool { should, must, .. } = q else {
        panic!("{q:?}")
    };
    assert!(must.is_empty());
    // One without the negative, and one with it at a fraction of the score.
    match &should[..] {
        [Query::Bool { must_not, .. }, Query::Boost { query, boost }] => {
            assert_eq!((must_not.len(), *boost), (1, 0.2));
            assert!(matches!(&**query, Query::Bool { filter, .. } if filter.len() == 1));
        }
        other => panic!("{other:?}"),
    }
    let msg = refused(json!({"boosting": {
        "positive": {"match_all": {}}, "negative": {"match_all": {}}
    }}));
    assert!(msg.contains("negative_boost"), "{msg}");
}

#[test]
fn fuzzy_keeps_transpositions() {
    let q = t(json!({"fuzzy": {"name": {
        "value": "jon", "fuzziness": 1, "fuzzy_transpositions": false
    }}}));
    match q {
        Query::Fuzzy {
            value,
            transpositions,
            ..
        } => {
            assert_eq!(value, "jon");
            assert_eq!(transpositions, Some(false));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn script_score_compiles_its_painless() {
    let q = t(json!({"script_score": {
        "query": {"match_all": {}},
        "script": {"source": "return doc['n'].value * 2;"}
    }}));
    match q {
        Query::ScriptScore { expr, .. } => assert_eq!(expr, "field(\"n\") * 2"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn function_score_finds_a_script_in_its_functions() {
    let q = t(json!({"function_score": {
        "query": {"match_all": {}},
        "functions": [{"script_score": {"script": {"source": "_score * 2"}}}],
        "boost_mode": "replace"
    }}));
    match q {
        Query::ScriptScore { expr, .. } => assert_eq!(expr, "((score() * 2))"),
        other => panic!("{other:?}"),
    }
}

/// A `function_score` that says nothing at all about a score is refused: there
/// is no scoring rule to be found in it, and inventing one would rank
/// documents by something nobody asked for.
#[test]
fn a_function_score_with_nothing_in_it_is_refused() {
    let msg = refused(json!({"function_score": {"query": {"match_all": {}}}}));
    assert!(msg.contains("no `script_score`"), "{msg}");
    assert!(
        msg.contains("`weight`"),
        "it should list what it takes: {msg}"
    );
}

/// `weight` with a filter is "rank these higher", and it is ordinary arithmetic
/// over values the document holds, which is what Wagon scores with.
#[test]
fn a_function_score_with_a_filtered_weight_becomes_an_expression() {
    let q = at(json!({"function_score": {
        "query": {"match_all": {}},
        "functions": [{"filter": {"term": {"active": true}}, "weight": 2}]
    }}));
    match q {
        Query::ScriptScore { expr, mode, .. } => {
            assert!(expr.contains("field(\"active\")"), "{expr}");
            // Elasticsearch multiplies the query's score by the functions'
            // result unless told otherwise; replacing it would throw the text
            // relevance away.
            assert_eq!(mode, wagon_core::query::ScoreMode::Multiply);
        }
        other => panic!("{other:?}"),
    }
}

/// `script_score` replaces the score; `function_score` multiplies it. Taking
/// one default for both would silently change every ranking of the other.
#[test]
fn the_two_score_queries_have_different_defaults() {
    let script = at(json!({"script_score": {
        "query": {"match_all": {}},
        "script": {"source": "1", "lang": "wagon"}
    }}));
    match script {
        Query::ScriptScore { mode, .. } => {
            assert_eq!(mode, wagon_core::query::ScoreMode::Replace)
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn field_value_factor_ranks_by_a_number_in_the_document() {
    let q = at(json!({"function_score": {
        "query": {"match_all": {}},
        "field_value_factor": {"field": "votes", "modifier": "log1p", "missing": 0}
    }}));
    match q {
        Query::ScriptScore { expr, .. } => {
            assert!(expr.contains("log10"), "{expr}");
            assert!(expr.contains("field(\"votes\")"), "{expr}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn rank_feature_needs_a_named_function() {
    // Elasticsearch's default pivot comes from the indexed data and cannot be
    // reproduced; guessing it would change the ranking without saying so.
    let msg = refused(json!({"rank_feature": {"field": "pagerank"}}));
    assert!(msg.contains("saturation"), "{msg}");

    let q = t(json!({"rank_feature": {"field": "pagerank", "saturation": {"pivot": 8}}}));
    match q {
        Query::ScriptScore { expr, .. } => {
            assert!(expr.contains("saturation"), "{expr}");
            assert!(expr.contains("pagerank"), "{expr}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn nested_is_refused_with_its_reason() {
    let msg = refused(json!({"nested": {"path": "a", "query": {"match_all": {}}}}));
    assert!(msg.contains("flattening"), "{msg}");
}

#[test]
fn an_unknown_clause_is_refused_by_name() {
    let msg = refused(json!({"fancy_new_thing": {}}));
    assert!(msg.contains("fancy_new_thing"), "{msg}");
}

#[test]
fn two_keys_in_one_clause_are_refused() {
    let msg = refused(json!({"term": {"a": 1}, "match": {"b": "c"}}));
    assert!(msg.contains("exactly one key"), "{msg}");
}

#[test]
fn a_geo_clause_says_what_is_missing() {
    let msg = refused(json!({"geo_distance": {"distance": "1km"}}));
    assert!(msg.contains("geospatial"), "{msg}");
}

// ------------------------------------------------------- date math in ranges

/// 2026-06-16T12:34:56.789Z.
const NOW: i64 = 1_781_613_296_789;

fn at(v: serde_json::Value) -> Query {
    let ctx = super::query::Ctx {
        now_ms: NOW,
        ..Default::default()
    };
    super::query::translate_query_at(&v, &ctx)
        .unwrap_or_else(|e| panic!("{v} should translate: {e}"))
}

fn bounds(q: &Query) -> (Option<i64>, Option<i64>) {
    match q {
        Query::Range { gte, lte, .. } => {
            (gte.as_ref().and_then(as_i64), lte.as_ref().and_then(as_i64))
        }
        other => panic!("{other:?}"),
    }
}

fn as_i64(v: &wagon_core::Value) -> Option<i64> {
    match v {
        wagon_core::Value::I64(i) => Some(*i),
        _ => None,
    }
}

#[test]
fn date_math_is_resolved_to_milliseconds() {
    let q = at(json!({"range": {"at": {"gte": "now-3d"}}}));
    let (gte, _) = bounds(&q);
    assert_eq!(gte, Some(NOW - 3 * 86_400_000));
}

/// The two ends of a range round to opposite ends of the unit, which is what
/// makes `gte: now/d` through `lte: now/d` mean the whole of today.
#[test]
fn the_two_ends_of_a_range_round_opposite_ways() {
    let q = at(json!({"range": {"at": {"gte": "now/d", "lte": "now/d"}}}));
    let (gte, lte) = bounds(&q);
    let (gte, lte) = (gte.unwrap(), lte.unwrap());
    assert_eq!(lte - gte, 86_400_000 - 1, "a whole day, to the millisecond");
    assert!(gte <= NOW && NOW <= lte, "today should contain now");
}

/// A range that is not a date must not be touched.
#[test]
fn a_numeric_range_passes_through_untouched() {
    let q = at(json!({"range": {"n": {"gte": 5, "lte": 10}}}));
    match q {
        Query::Range { gte, lte, .. } => {
            assert!(gte.is_some() && lte.is_some());
            // Still the numbers that were sent, not milliseconds.
            assert_eq!(as_i64(gte.as_ref().unwrap()), Some(5));
            assert_eq!(as_i64(lte.as_ref().unwrap()), Some(10));
        }
        other => panic!("{other:?}"),
    }
}

/// A plain date string is left alone too: only `now` and `||` mean math.
#[test]
fn a_literal_value_is_not_mistaken_for_date_math() {
    let q = at(json!({"range": {"s": {"gte": "banana"}}}));
    match q {
        Query::Range { gte, .. } => {
            assert_eq!(gte, Some(wagon_core::Value::Str("banana".into())));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn bad_date_math_is_refused_by_name() {
    let err = super::query::translate_query_at(
        &json!({"range": {"at": {"gte": "now-3q"}}}),
        &super::query::Ctx {
            now_ms: NOW,
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains('q'), "{err}");
}

#[cfg(test)]
mod date_histogram_translation {
    use crate::search::translate_aggs;
    use serde_json::json;

    fn one(body: serde_json::Value) -> Result<wagon_core::search::Aggregation, String> {
        let aggs = json!({"over_time": body});
        translate_aggs(&aggs, &crate::query::Ctx::default())
            .map_err(|e| e.to_string())
            .map(|mut m| m.remove("over_time").expect("named"))
    }

    #[test]
    fn fixed_interval_units_are_milliseconds() {
        use wagon_core::search::Aggregation::DateHistogram;
        for (spec, want) in [
            ("1ms", 1i64),
            ("30s", 30_000),
            ("5m", 300_000),
            ("1h", 3_600_000),
            ("7d", 604_800_000),
        ] {
            let got = one(json!({"date_histogram": {"field": "at", "fixed_interval": spec}}))
                .unwrap_or_else(|e| panic!("{spec}: {e}"));
            match got {
                DateHistogram { interval_ms, .. } => assert_eq!(interval_ms, want, "{spec}"),
                other => panic!("{spec}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_calendar_interval_is_one_unit_by_either_name() {
        use wagon_core::date::CalendarUnit;
        use wagon_core::search::Aggregation::DateHistogram;
        for (spec, want) in [
            ("1M", CalendarUnit::Month),
            ("quarter", CalendarUnit::Quarter),
        ] {
            let body = json!({"date_histogram": {"field": "at", "calendar_interval": spec}});
            match one(body).unwrap() {
                DateHistogram { calendar, .. } => assert_eq!(calendar, Some(want)),
                other => panic!("{other:?}"),
            }
        }
        for wrong in [
            json!({"date_histogram": {"field": "at", "calendar_interval": "2M"}}),
            json!({"date_histogram": {"field": "at", "calendar_interval": 1}}),
            json!({"date_histogram":
                   {"field": "at", "calendar_interval": "1M", "fixed_interval": "1d"}}),
            json!({"histogram": {"field": "n", "calendar_interval": "1M"}}),
        ] {
            one(wrong.clone()).expect_err(&wrong.to_string());
        }
    }

    #[test]
    fn calendar_units_inside_fixed_interval_are_refused_too() {
        // Elasticsearch refuses these in `fixed_interval` as well. Silently
        // treating `1M` as 30 days would answer a different question.
        for spec in ["1M", "1y", "1q", "1w"] {
            let e = one(json!({"date_histogram": {"field": "at", "fixed_interval": spec}}))
                .unwrap_err();
            assert!(e.contains("calendar unit"), "{spec}: {e}");
        }
    }

    #[test]
    fn a_time_zone_is_a_fixed_offset_or_refused() {
        use wagon_core::search::Aggregation::DateHistogram;
        let zoned = |tz: &str| {
            one(json!({
                "date_histogram": {"field": "at", "fixed_interval": "1d", "time_zone": tz}
            }))
        };
        for (tz, want) in [
            ("UTC", 0),
            ("+05:30", 19_800_000),
            ("-0800", -28_800_000),
            ("+01", 3_600_000),
        ] {
            match zoned(tz).unwrap() {
                DateHistogram { offset_ms, .. } => assert_eq!(offset_ms, want, "{tz}"),
                other => panic!("{other:?}"),
            }
        }
        // Ignoring one would shift every bucket boundary silently, which is
        // the kind of wrong that looks right on a chart.
        for tz in ["Europe/Paris", "+5:30", "+25:00", "+05:99", "", "é"] {
            let e = zoned(tz).expect_err(tz);
            assert!(e.contains("fixed offset"), "{e}");
        }
    }

    #[test]
    fn a_missing_interval_says_what_to_write() {
        let e = one(json!({"date_histogram": {"field": "at"}})).unwrap_err();
        assert!(e.contains("fixed_interval"), "{e}");
    }

    #[test]
    fn an_unknown_unit_is_named() {
        let e =
            one(json!({"date_histogram": {"field": "at", "fixed_interval": "5x"}})).unwrap_err();
        assert!(e.contains("unknown unit"), "{e}");
    }

    #[test]
    fn a_zero_or_negative_interval_is_refused() {
        let e =
            one(json!({"date_histogram": {"field": "at", "fixed_interval": "0s"}})).unwrap_err();
        assert!(e.contains("positive"), "{e}");
    }

    #[test]
    fn min_doc_count_defaults_to_zero_so_gaps_are_filled() {
        use wagon_core::search::Aggregation::DateHistogram;
        match one(json!({"date_histogram": {"field": "at", "fixed_interval": "1d"}})).unwrap() {
            DateHistogram { min_doc_count, .. } => assert_eq!(min_doc_count, 0),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn histogram_takes_a_bare_number() {
        use wagon_core::search::Aggregation::DateHistogram;
        match one(json!({"histogram": {"field": "price", "interval": 50}})).unwrap() {
            DateHistogram { interval_ms, .. } => assert_eq!(interval_ms, 50),
            other => panic!("{other:?}"),
        }
    }
}

// --- script params ---------------------------------------------------------

/// `script.params` used to be dropped on the floor: `translate` built a
/// `SearchRequest` with an empty map, so every `params.x` in a Painless
/// script read null and scored 0. The script compiled, the search returned
/// hits, and the order was meaningless.
#[test]
fn script_params_reach_the_request() {
    let body = json!({
        "query": {"script_score": {
            "query": {"match_all": {}},
            "script": {
                "lang": "painless",
                "source": "return params.factor;",
                "params": {"factor": 2.5, "label": "x"}
            }
        }}
    });
    let req = crate::search::translate_search("i", &body).expect("translates");
    assert_eq!(
        req.params.get("factor"),
        Some(&wagon_core::Value::F64(2.5)),
        "a numeric param survives the translation"
    );
    assert_eq!(
        req.params.get("label"),
        Some(&wagon_core::Value::Str("x".into())),
        "so does a string one"
    );
}

/// Params nested inside `function_score`'s function list are found too --
/// that is where a real scoring query usually puts them.
#[test]
fn params_are_found_however_deeply_the_script_is_nested() {
    let body = json!({
        "query": {"function_score": {
            "query": {"bool": {"filter": [{"term": {"active": true}}]}},
            "functions": [{"script_score": {"script": {
                "source": "return params.w;",
                "params": {"w": 7}
            }}}]
        }}
    });
    let req = crate::search::translate_search("i", &body).expect("translates");
    assert_eq!(req.params.get("w"), Some(&wagon_core::Value::I64(7)));
}

/// Elasticsearch scopes params per script; Wagon has one flat map. Two scripts
/// that disagree about a name is therefore an ambiguity Wagon cannot represent,
/// and it says so rather than letting one silently win.
#[test]
fn two_scripts_disagreeing_about_a_param_is_refused() {
    let body = json!({
        "query": {"bool": {"should": [
            {"script_score": {"query": {"match_all": {}},
             "script": {"source": "return params.w;", "params": {"w": 1}}}},
            {"script_score": {"query": {"match_all": {}},
             "script": {"source": "return params.w;", "params": {"w": 2}}}}
        ]}}
    });
    let err = crate::search::translate_search("i", &body).expect_err("refuses");
    let msg = format!("{err}");
    assert!(
        msg.contains("different values for w"),
        "names the key: {msg}"
    );
}

/// The same value twice is not a disagreement.
#[test]
fn the_same_param_value_twice_is_fine() {
    let body = json!({
        "query": {"bool": {"should": [
            {"script_score": {"query": {"match_all": {}},
             "script": {"source": "return params.w;", "params": {"w": 3}}}},
            {"script_score": {"query": {"match_all": {}},
             "script": {"source": "return params.w * 2;", "params": {"w": 3}}}}
        ]}}
    });
    let req = crate::search::translate_search("i", &body).expect("translates");
    assert_eq!(req.params.get("w"), Some(&wagon_core::Value::I64(3)));
}

/// `num_candidates` used to be refused by name, because an exhaustive search
/// has nothing to tune. It is now the graph's `ef`, and a knob the server
/// reads off the request and drops is the bug this project has found most
/// often -- so it is asserted to arrive, not merely to be accepted.
#[test]
fn knn_carries_num_candidates_through() {
    let plain = t(json!({"knn": {"field": "emb", "query_vector": [1.0, 0.0], "k": 5}}));
    assert_eq!(
        plain,
        Query::Knn {
            field: "emb".into(),
            vector: vec![1.0, 0.0],
            k: 5,
            num_candidates: None,
        }
    );

    let tuned = t(json!({
        "knn": {"field": "emb", "query_vector": [1.0, 0.0], "k": 5, "num_candidates": 400}
    }));
    assert_eq!(
        tuned,
        Query::Knn {
            field: "emb".into(),
            vector: vec![1.0, 0.0],
            k: 5,
            num_candidates: Some(400),
        }
    );

    // Capped like `k` is: a candidate list is memory and work per query, and
    // a client that sends a million is describing a mistake.
    let huge = t(json!({
        "knn": {"field": "emb", "query_vector": [1.0, 0.0], "k": 5, "num_candidates": 10_000_000}
    }));
    assert!(matches!(
        huge,
        Query::Knn {
            num_candidates: Some(10_000),
            ..
        }
    ));

    assert!(refused(json!({
        "knn": {"field": "emb", "query_vector": [1.0, 0.0], "num_candidates": "wide"}
    }))
    .contains("num_candidates"));
}

/// Every setting a clause does not have is an error that names it. Each of
/// these used to be answered as if the setting had not been sent.
#[test]
fn a_setting_a_clause_does_not_have_is_refused() {
    for (body, named) in [
        (
            json!({"match": {"t": {"query": "a", "operater": "and"}}}),
            "operater",
        ),
        (
            json!({"match_phrase": {"t": {"query": "a b", "slpo": 2}}}),
            "slpo",
        ),
        (
            json!({"match_phrase_prefix": {"t": {"query": "a b", "slop": 2}}}),
            "slop",
        ),
        (
            json!({"match_bool_prefix": {"t": {"query": "a", "slop": 2}}}),
            "slop",
        ),
        (
            json!({"multi_match": {"query": "a", "fields": ["t"], "tpye": "phrase"}}),
            "tpye",
        ),
        (
            json!({"term": {"t": {"value": "a", "fuzziness": 1}}}),
            "fuzziness",
        ),
        (json!({"range": {"n": {"gte": 1, "lse": 2}}}), "lse"),
        (
            json!({"range": {"n": {"gte": 1, "relation": "within"}}}),
            "relation",
        ),
        (
            json!({"range": {"d": {"gte": "01/02/2024", "format": "dd/MM/yyyy"}}}),
            "dd/MM/yyyy",
        ),
        (
            json!({"range": {"d": {"gte": "2024-01-01", "time_zone": "Asia/Kolkata"}}}),
            "Asia/Kolkata",
        ),
        (json!({"exists": {"field": "t", "x": 1}}), "`x`"),
        (json!({"ids": {"values": ["1"], "x": 1}}), "`x`"),
        (json!({"prefix": {"t": {"value": "a", "x": 1}}}), "`x`"),
        (json!({"wildcard": {"t": {"value": "a*", "x": 1}}}), "`x`"),
        (json!({"regexp": {"t": {"value": "a.", "x": 1}}}), "`x`"),
        (json!({"fuzzy": {"t": {"value": "a", "x": 1}}}), "`x`"),
        (json!({"terms": {"t": ["a"], "u": ["b"]}}), "`u`"),
        (
            json!({"match": {"t": {"query": "a", "fuzziness": 3}}}),
            "fuzziness",
        ),
        (
            json!({"match": {"t": {"query": "a", "fuzziness": "AUTO:9,2"}}}),
            "fuzziness",
        ),
        (
            json!({"match": {"t": {"query": "a", "zero_terms_query": "some"}}}),
            "zero_terms_query",
        ),
        (
            json!({"rank_feature": {"field": "n", "saturation": {}}}),
            "pivot",
        ),
        (
            json!({"function_score": {"weight": 2, "max_bost": 1}}),
            "max_bost",
        ),
        (
            json!({"function_score": {"functions": [{"weight": 2, "gauss": {}}]}}),
            "gauss",
        ),
        (
            json!({"function_score": {"functions": [{"weight": 2}], "weight": 3}}),
            "beside",
        ),
    ] {
        let msg = refused(body);
        assert!(msg.contains(named), "{named}: {msg}");
    }
}

/// `_name` starts with an underscore and so sorts before any field, which made
/// it the field.
#[test]
fn a_named_terms_clause_keeps_its_field() {
    match t(json!({"terms": {"_name": "mine", "tag": ["a"]}})) {
        Query::Terms { field, .. } => assert_eq!(field, "tag"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn fuzziness_takes_the_tiers_it_is_given() {
    let of = |f: serde_json::Value| match t(json!({"fuzzy": {"t": {"value": "a", "fuzziness": f}}}))
    {
        Query::Fuzzy { fuzziness, .. } => fuzziness.unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(of(json!("AUTO:3,6")), Fuzziness::Auto { low: 3, high: 6 });
    assert_eq!(of(json!("auto")), Fuzziness::Auto { low: 3, high: 6 });
    assert_eq!(of(json!("2")), Fuzziness::Exact(2));
    assert_eq!(of(json!(1.0)), Fuzziness::Exact(1));
}

/// The bounds of a range on a date field, in milliseconds.
fn date_bounds(clause: serde_json::Value) -> [Option<i64>; 4] {
    let ctx = super::query::Ctx {
        now_ms: NOW,
        dates: vec!["at".into()],
        ..Default::default()
    };
    let ms = |v: Option<wagon_core::Value>| v.map(|v| v.as_i64().expect("milliseconds"));
    match super::query::translate_query_at(&clause, &ctx) {
        Ok(Query::Range {
            gte, gt, lte, lt, ..
        }) => [ms(gte), ms(gt), ms(lte), ms(lt)],
        other => panic!("{clause}: {other:?}"),
    }
}

/// `"lte": "2024-01-31"` stopped at the first millisecond of the 31st, and so
/// left the day out.
#[test]
fn a_date_without_a_time_is_that_whole_day() {
    let at = |s| wagon_core::date::parse_iso_millis(s).unwrap();
    let range = |bounds: serde_json::Value| date_bounds(json!({"range": {"at": bounds}}));
    let day = [at("2024-01-31"), at("2024-02-01")];
    assert_eq!(
        range(json!({"gte": "2024-01-31", "lte": "2024-01-31"})),
        [Some(day[0]), None, Some(day[1] - 1), None]
    );
    // Without a day too, it is the first one.
    let first = at("2024-01-01");
    assert_eq!(
        range(json!({"gt": "2024-01", "lt": "2024"})),
        [None, Some(first + 86_399_999), None, Some(first)]
    );
    // Written out in full, it is that millisecond.
    assert_eq!(
        range(json!({"lte": "2024-01-31T00:00:00.000Z"}))[2],
        Some(day[0])
    );
    assert_eq!(
        date_bounds(json!({"term": {"at": "2024-01-31"}})),
        [Some(day[0]), None, Some(day[1] - 1), None]
    );
    // On a field that is not a date, it is ten characters.
    match t(json!({"range": {"code": {"lte": "2024-01-31"}}})) {
        Query::Range { lte, .. } => assert_eq!(lte, Some(json!("2024-01-31").into())),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_time_zone_moves_dates_that_have_none_of_their_own() {
    let range = |bounds: serde_json::Value| date_bounds(json!({"range": {"at": bounds}}));
    let at = |s| wagon_core::date::parse_iso_millis(s).unwrap();
    assert_eq!(
        range(json!({
            "gte": "2024-01-31", "lte": "2024-01-31T10:00:00.000Z", "time_zone": "+05:30"
        })),
        [
            Some(at("2024-01-30T18:30")),
            None,
            Some(at("2024-01-31T10:00")),
            None
        ]
    );
    // `now` is the same instant everywhere; the day it falls in is not.
    assert_eq!(
        range(json!({"gte": "now", "time_zone": "+05:30"}))[0],
        Some(NOW)
    );
    let midnight = range(json!({"gte": "now/d", "time_zone": "+05:30"}))[0].unwrap();
    assert_eq!((midnight + 19_800_000) % 86_400_000, 0);
    assert!(midnight <= NOW && NOW - midnight < 86_400_000);
    assert_eq!(
        range(json!({"gte": 1_700_000_000, "format": "epoch_second"}))[0],
        Some(1_700_000_000_000)
    );
    assert_eq!(
        range(json!({"from": "2024-01-31", "to": "2024-02-01", "include_upper": false})),
        [Some(at("2024-01-31")), None, None, Some(at("2024-02-01"))]
    );
}
