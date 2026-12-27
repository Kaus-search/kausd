//! Null semantics, one test per documented rule.
//!
//! These are migration-critical: a system moving off another engine compares its
//! old behaviour against exactly these. Changing any of them is a breaking change
//! and must come with a note in the crate docs.

mod common;

use common::{eval, eval_in, try_eval, MockCtx};
use wagon_core::Value;
use wagon_expr::Expr;

/// A context where `missing` is absent (null) everywhere.
fn ctx() -> MockCtx {
    MockCtx::new()
        .field("present", Value::I64(2))
        .field("explicit_null", Value::Null)
}

// ------------------------------------------------------- rule: equality

#[test]
fn null_equals_null_is_true() {
    assert_eq!(eval("null == null"), Value::Bool(true));
    let c = ctx();
    assert_eq!(
        eval_in(r#"field("missing") == null"#, &c),
        Value::Bool(true),
        "an absent field is null, and null == null"
    );
    assert_eq!(
        eval_in(r#"field("missing") == field("also_missing")"#, &c),
        Value::Bool(true)
    );
    assert_eq!(
        eval_in(r#"field("explicit_null") == field("missing")"#, &c),
        Value::Bool(true),
        "an explicit null and an absent field are the same value"
    );
}

#[test]
fn null_not_equals_null_is_false() {
    assert_eq!(eval("null != null"), Value::Bool(false));
    let c = ctx();
    assert_eq!(
        eval_in(r#"field("missing") != null"#, &c),
        Value::Bool(false)
    );
}

#[test]
fn null_is_not_equal_to_anything_else() {
    for src in [
        "null == 0",
        "null == 1",
        "null == false",
        "null == true",
        r#"null == """#,
        "null == []",
        "0 == null",
        r#""" == null"#,
    ] {
        assert_eq!(eval(src), Value::Bool(false), "`{src}`");
    }
    assert_eq!(eval("null != 0"), Value::Bool(true));
}

// ----------------------------------------------------- rule: arithmetic

#[test]
fn any_arithmetic_involving_null_yields_null() {
    for src in [
        "null + 1",
        "1 + null",
        "null - 1",
        "1 - null",
        "null * 2",
        "2 * null",
        "null / 2",
        "2 / null",
        "null % 2",
        "2 % null",
        "null + null",
        "-null",
        "null * 0",
    ] {
        assert_eq!(eval(src), Value::Null, "`{src}` must be null, not 0");
    }
    // ...and it propagates through a whole expression.
    let c = ctx();
    assert_eq!(eval_in(r#"(field("missing") + 1) * 10"#, &c), Value::Null);
    // The score coercion turns that null into 0.0 at the very end, once.
    assert_eq!(
        Expr::compile(r#"(field("missing") + 1) * 10"#)
            .unwrap()
            .eval_score(&c),
        0.0
    );
}

// --------------------------------------------- rule: ordered comparison

#[test]
fn ordered_comparison_with_null_is_false() {
    for src in [
        "null < 1",
        "null <= 1",
        "null > 1",
        "null >= 1",
        "1 < null",
        "1 <= null",
        "1 > null",
        "1 >= null",
        "null < null",
        "null <= null",
        "null > null",
        "null >= null",
        r#"null < """#,
        "null >= []",
    ] {
        assert_eq!(eval(src), Value::Bool(false), "`{src}` must be false");
    }
    // Note the consequence: `x <= 1` and `x > 1` are *both* false when x is null.
    let c = ctx();
    assert_eq!(
        eval_in(r#"field("missing") <= 1 || field("missing") > 1"#, &c),
        Value::Bool(false)
    );
}

// ------------------------------------------------ rule: boolean context

#[test]
fn null_is_false_in_a_boolean_context() {
    assert_eq!(eval("null && true"), Value::Bool(false));
    assert_eq!(eval("true && null"), Value::Bool(false));
    assert_eq!(eval("null || false"), Value::Bool(false));
    assert_eq!(eval("null || true"), Value::Bool(true));
    assert_eq!(eval("!null"), Value::Bool(true));
    assert_eq!(eval("null ? 1 : 2"), Value::I64(2));

    let c = ctx();
    let e = Expr::compile(r#"field("missing")"#).unwrap();
    assert!(
        !e.eval_bool(&c),
        "a filter on a null field excludes the doc"
    );
}

// ----------------------------------------------------- rule: size(null)

#[test]
fn size_of_null_is_zero() {
    assert_eq!(eval("size(null)"), Value::I64(0));
    let c = ctx();
    assert_eq!(eval_in(r#"size(field("missing"))"#, &c), Value::I64(0));
}

// ------------------------------------------------- rule: contains(null)

#[test]
fn contains_null_is_false() {
    assert_eq!(eval("contains(null, 1)"), Value::Bool(false));
    assert_eq!(eval("contains(null, null)"), Value::Bool(false));
    assert_eq!(eval("any(null, 1)"), Value::Bool(false));
    let c = ctx();
    assert_eq!(
        eval_in(r#"contains(field("missing"), "x")"#, &c),
        Value::Bool(false)
    );
}

// ---------------------------------------------------------- rule: coalesce

#[test]
fn coalesce_returns_the_first_non_null() {
    assert_eq!(eval("coalesce(null, 3)"), Value::I64(3));
    assert_eq!(eval("coalesce(null, null, 3, 4)"), Value::I64(3));
    assert_eq!(eval("coalesce(null, null)"), Value::Null);
    assert_eq!(eval("coalesce(0, 3)"), Value::I64(0), "0 is not null");
    assert_eq!(
        eval("coalesce(false, 3)"),
        Value::Bool(false),
        "false is not null"
    );
    let c = ctx();
    assert_eq!(
        eval_in(r#"coalesce(field("missing"), field("present"), 99)"#, &c),
        Value::I64(2)
    );
}

// ------------------------------------------- consequences worth pinning

#[test]
fn nulls_contribute_nothing_to_sum_but_poison_min_and_max() {
    assert_eq!(eval("sum([1, null, 2])"), Value::I64(3));
    assert_eq!(eval("min(1, null)"), Value::Null);
    assert_eq!(eval("max(null, 2)"), Value::Null);
}

#[test]
fn math_and_rank_features_propagate_null() {
    for src in [
        "abs(null)",
        "sqrt(null)",
        "ln(null)",
        "floor(null)",
        "pow(null, 2)",
        "pow(2, null)",
        "linear(null)",
        "saturation(null, 2)",
        "saturation(2, null)",
        "log_feature(null, 1)",
        "sigmoid(null, 1, 2)",
    ] {
        assert_eq!(eval(src), Value::Null, "`{src}`");
    }
}

#[test]
fn null_is_never_an_error() {
    // Null flows through everything without producing an error; only a
    // genuinely wrong *type* does.
    assert!(try_eval("null + 1").is_ok());
    assert!(try_eval("null < 1").is_ok());
    assert!(try_eval("abs(null)").is_ok());
    assert!(try_eval(r#"1 + "a""#).is_err());
}

#[test]
fn a_filter_over_a_missing_field_behaves_like_the_docs_say() {
    // The realistic migration case: a range filter over a field some documents
    // do not have. Those documents are excluded, not treated as zero.
    let have = MockCtx::new().field("price", Value::F64(5.0));
    let missing = MockCtx::new();
    let e = Expr::compile(r#"field("price") < 10"#).unwrap();
    assert!(e.eval_bool(&have));
    assert!(!e.eval_bool(&missing));
    // And the negation does not silently let them back in.
    let e = Expr::compile(r#"!(field("price") < 10)"#).unwrap();
    assert!(!e.eval_bool(&have));
    assert!(e.eval_bool(&missing), "!false is true: say so out loud");
}
