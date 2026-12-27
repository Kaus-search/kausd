use super::{filter_to_expr, functions_to_expr};
use serde_json::json;

fn expr(functions: serde_json::Value, mode: &str) -> String {
    let arr = functions.as_array().unwrap().clone();
    functions_to_expr(&arr, mode).unwrap_or_else(|e| panic!("{functions}: {e}"))
}

fn refused(functions: serde_json::Value, mode: &str) -> String {
    let arr = functions.as_array().unwrap().clone();
    match functions_to_expr(&arr, mode) {
        Ok(got) => panic!("{functions} should have been refused, gave {got}"),
        Err(e) => e.to_string(),
    }
}

/// An expression is only useful if it parses, so every one here is compiled.
fn compiles(src: &str) {
    wagon_expr::Expr::compile(src).unwrap_or_else(|e| panic!("{src:?} should compile: {e}"));
}

/// The shape a search library emits for "rank these higher".
#[test]
fn a_filtered_weight_becomes_a_conditional_multiplier() {
    let got = expr(
        json!([{"filter": {"term": {"active": true}}, "weight": 2}]),
        "multiply",
    );
    compiles(&got);
    assert!(got.contains("field(\"active\") == true"), "{got}");
    assert!(got.contains("2"), "{got}");
    // Everything else keeps its score, which is what multiplying by one means.
    assert!(got.contains(": 1.0)"), "{got}");
}

/// With `sum`, a function that does not apply must contribute nothing -- zero,
/// not one, or every document would gain a point for not matching.
#[test]
fn the_neutral_value_follows_the_score_mode() {
    let multiply = expr(
        json!([{"filter": {"term": {"a": 1}}, "weight": 3}]),
        "multiply",
    );
    let sum = expr(json!([{"filter": {"term": {"a": 1}}, "weight": 3}]), "sum");
    compiles(&multiply);
    compiles(&sum);
    assert!(multiply.contains(": 1.0)"), "{multiply}");
    assert!(sum.contains(": 0.0)"), "{sum}");
}

#[test]
fn an_unfiltered_weight_is_just_the_number() {
    let got = expr(json!([{"weight": 2.5}]), "multiply");
    compiles(&got);
    assert_eq!(got, "(2.5)");
}

#[test]
fn several_functions_are_combined_by_the_score_mode() {
    let got = expr(json!([{"weight": 2}, {"weight": 3}]), "multiply");
    compiles(&got);
    assert_eq!(got, "(2.0 * 3.0)");
    let got = expr(json!([{"weight": 2}, {"weight": 3}]), "sum");
    compiles(&got);
    assert_eq!(got, "(2.0 + 3.0)");
}

#[test]
fn field_value_factor_ranks_by_a_number_in_the_document() {
    let got = expr(
        json!([{"field_value_factor": {"field": "votes", "factor": 1.5}}]),
        "multiply",
    );
    compiles(&got);
    assert!(got.contains("field(\"votes\")"), "{got}");
    assert!(got.contains("1.5"), "{got}");
}

/// A document with no value for the field must not fail or be dropped.
#[test]
fn a_missing_value_falls_back_rather_than_failing() {
    let got = expr(
        json!([{"field_value_factor": {"field": "votes", "missing": 1}}]),
        "multiply",
    );
    compiles(&got);
    assert!(got.contains("coalesce"), "{got}");
    assert!(got.contains("1.0"), "{got}");
}

#[test]
fn every_field_value_factor_modifier_compiles() {
    for m in [
        "none",
        "log",
        "log1p",
        "log2p",
        "ln",
        "ln1p",
        "ln2p",
        "square",
        "sqrt",
        "reciprocal",
    ] {
        let got = expr(
            json!([{"field_value_factor": {"field": "n", "modifier": m}}]),
            "multiply",
        );
        compiles(&got);
    }
    let msg = refused(
        json!([{"field_value_factor": {"field": "n", "modifier": "cube"}}]),
        "multiply",
    );
    assert!(msg.contains("cube"), "{msg}");
}

#[test]
fn a_function_that_says_nothing_about_a_score_is_refused() {
    let msg = refused(json!([{"random_score": {}}]), "multiply");
    assert!(msg.contains("weight"), "{msg}");
    assert!(
        msg.contains("random_score"),
        "the key should be named: {msg}"
    );
}

#[test]
fn an_unimplemented_score_mode_is_refused_by_name() {
    let msg = refused(json!([{"weight": 1}]), "avg");
    assert!(msg.contains("avg"), "{msg}");
}

// ------------------------------------------------------------ filters

fn f(v: serde_json::Value) -> String {
    let got = filter_to_expr(&v).unwrap_or_else(|e| panic!("{v}: {e}"));
    compiles(&got);
    got
}

#[test]
fn the_filters_an_expression_can_answer() {
    assert_eq!(f(json!({"term": {"a": 1}})), "(field(\"a\") == 1)");
    assert_eq!(
        f(json!({"term": {"a": {"value": "x"}}})),
        "(field(\"a\") == \"x\")"
    );
    assert!(f(json!({"terms": {"a": [1, 2]}})).contains("contains([1, 2]"));
    assert!(f(json!({"range": {"n": {"gte": 1, "lt": 5}}})).contains(">= 1"));
    assert!(f(json!({"exists": {"field": "a"}})).contains("size("));
    assert_eq!(f(json!({"match_all": {}})), "true");
}

#[test]
fn bool_filters_nest() {
    let got = f(json!({"bool": {
        "must": [{"term": {"a": 1}}],
        "must_not": [{"term": {"b": 2}}],
        "should": [{"term": {"c": 3}}, {"term": {"d": 4}}]
    }}));
    assert!(got.contains("!("), "must_not should negate: {got}");
    assert!(got.contains("||"), "should should be an or: {got}");
    assert!(got.contains("&&"), "{got}");
}

/// A full-text clause asks which documents match, which an expression cannot
/// answer -- so it is named rather than quietly treated as true.
#[test]
fn a_full_text_filter_is_refused_with_somewhere_to_put_it() {
    let err = filter_to_expr(&json!({"match": {"title": "x"}}))
        .unwrap_err()
        .to_string();
    assert!(err.contains("match"), "{err}");
    assert!(
        err.contains("query"),
        "it should say where to move it: {err}"
    );
}

/// Clients write a filter both ways; a list means all of them.
#[test]
fn a_list_of_filters_means_all_of_them() {
    let got = f(json!([{"term": {"a": 1}}, {"term": {"b": 2}}]));
    assert!(got.contains("&&"), "{got}");
    assert!(
        got.contains("field(\"a\")") && got.contains("field(\"b\")"),
        "{got}"
    );

    // And it works where a function carries it, which is how a search library
    // writes "rank these higher".
    let got = expr(
        json!([{"filter": [{"term": {"active": true}}], "weight": 1000}]),
        "multiply",
    );
    compiles(&got);
    assert!(got.contains("field(\"active\")"), "{got}");
}

#[test]
fn an_empty_filter_list_is_refused() {
    assert!(filter_to_expr(&json!([])).is_err());
}
