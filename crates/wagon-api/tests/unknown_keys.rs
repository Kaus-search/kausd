//! A key the server does not read used to be dropped in silence.
//!
//! That is the shape behind this project's most dangerous trap -- `sort`
//! taking `desc` and ignoring `order` -- and behind two more found since:
//! `const_score` taking `boost` and ignoring `score`, which returned 200
//! and scored every hit 1.0, and `term` ignoring `case_insensitive`, which
//! returned the case-sensitive answer and no explanation.

use wagon_core::query::Query;
use wagon_core::schema::IndexSchema;
use wagon_core::search::{SearchRequest, SortKey};

#[test]
fn the_sort_typo_that_started_all_this() {
    // Elasticsearch spells it `order`. Wagon spells it `desc`. Sending the
    // Elasticsearch spelling used to sort ascending and say nothing.
    let e = serde_json::from_str::<SortKey>(r#"{"field":"id","order":"desc"}"#)
        .expect_err("`order` must not be accepted in silence");
    assert!(e.to_string().contains("order"), "{e}");

    serde_json::from_str::<SortKey>(r#"{"field":"id","desc":true}"#)
        .expect("the key the server actually reads still works");
}

#[test]
fn the_const_score_typo_that_returned_200_and_the_wrong_score() {
    let e = serde_json::from_str::<Query>(
        r#"{"type":"const_score","query":{"type":"match_all"},"score":7.0}"#,
    )
    .expect_err("`score` must not be accepted in silence");
    assert!(e.to_string().contains("score"), "{e}");

    serde_json::from_str::<Query>(
        r#"{"type":"const_score","query":{"type":"match_all"},"boost":7.0}"#,
    )
    .expect("`boost` still works");
}

#[test]
fn an_unknown_key_anywhere_in_a_search_body() {
    for body in [
        r#"{"index":"i","query":{"type":"match_all"},"sizee":10}"#,
        r#"{"index":"i","query":{"type":"match_all"},"collapse":{"field":"a","inner":2}}"#,
        r#"{"index":"i","query":{"type":"match_all"},"rerank":{"expr":"1","window":5,"top":2}}"#,
    ] {
        serde_json::from_str::<SearchRequest>(body)
            .expect_err(&format!("accepted in silence: {body}"));
    }
}

#[test]
fn a_query_variant_keeps_its_own_options() {
    // The check must not be so eager that it refuses the real options.
    for body in [
        r#"{"type":"term","field":"a","value":"b","case_insensitive":true}"#,
        r#"{"type":"match","field":"a","text":"b","operator":"and","fuzziness":2,"boost":2.0}"#,
        r#"{"type":"script_score","query":{"type":"match_all"},"expr":"1","mode":"sum","min_score":0.1}"#,
        // `multi_match.fields` takes three spellings and reads them through
        // a hand-written `Deserialize`. An internally tagged enum buffers
        // its content before handing it over, so a hand-written impl that
        // asked for a struct rather than for anything at all would refuse
        // the string forms only from inside a `Query` -- passing every test
        // that parsed a bare `FieldBoost`.
        r#"{"type":"multi_match","text":"x","fields":["title","body^2",{"field":"tags","boost":0.5}]}"#,
    ] {
        serde_json::from_str::<Query>(body).unwrap_or_else(|e| panic!("{body}: {e}"));
    }
}

#[test]
fn a_persisted_schema_still_tolerates_a_key_it_does_not_know() {
    // The other half of the rule. `IndexSchema` is the on-disk mapping as
    // well as the request body, so it must stay lenient: a key written by
    // a newer version has to leave the index openable rather than
    // unreadable. The strictness lives at the HTTP boundary instead.
    let stored = r#"{"name":"i","id_field":"id",
        "fields":[{"name":"id","type":"keyword"}],
        "some_setting_from_a_later_version":true}"#;
    serde_json::from_str::<IndexSchema>(stored).expect("an existing index must still open");
}
