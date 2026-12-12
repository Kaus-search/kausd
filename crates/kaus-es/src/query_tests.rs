use super::query::translate_query;
use kaus_core::query::{Fuzziness, Query};
use serde_json::json;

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
    // Kaus's Auto is taken rather than a half-translated version of them.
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
            assert_eq!(minimum_should_match, Some(2));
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

/// A percentage cannot be turned into a clause count without knowing how
/// Elasticsearch rounds, so it is refused rather than approximated.
#[test]
fn a_percentage_minimum_should_match_is_refused() {
    let msg = refused(json!({"bool": {"should": [], "minimum_should_match": "75%"}}));
    assert!(msg.contains("75%"), "{msg}");
    assert!(msg.contains("whole number"), "{msg}");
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
    match q {
        Query::Bool {
            must,
            should,
            minimum_should_match,
            ..
        } => {
            assert_eq!(must.len(), 1);
            assert_eq!(should.len(), 1);
            // The negative must not be required, or it would exclude documents
            // instead of demoting them.
            assert_eq!(minimum_should_match, Some(0));
            match &should[0] {
                Query::Boost { boost, .. } => assert_eq!(*boost, 0.2),
                other => panic!("{other:?}"),
            }
        }
        other => panic!("{other:?}"),
    }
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
        Query::ScriptScore { expr, .. } => assert_eq!(expr, "score() * 2"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_function_score_without_a_script_is_refused() {
    let msg = refused(json!({"function_score": {"query": {"match_all": {}}}}));
    assert!(msg.contains("no script"), "{msg}");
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
