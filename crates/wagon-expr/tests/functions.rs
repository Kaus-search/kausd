//! Every built-in function, every accessor, and the rank features checked
//! numerically against their formulas.

mod common;

use common::{b, close, eval, eval_in, f, try_eval, MockCtx};
use wagon_core::Value;
use wagon_expr::{Bindings, Expr};

// -------------------------------------------------------------------- math

#[test]
fn min_and_max() {
    assert_eq!(eval("min(1, 2)"), Value::I64(1));
    assert_eq!(eval("max(1, 2)"), Value::I64(2));
    assert_eq!(eval("min(3, 2, 1)"), Value::I64(1));
    assert_eq!(eval("max(1, 2, 3)"), Value::I64(3));
    assert_eq!(eval("min(1, 1.5)"), Value::I64(1));
    assert_eq!(eval("max(1, 1.5)"), Value::F64(1.5));
    assert_eq!(eval("min(-5, 5)"), Value::I64(-5));
}

#[test]
fn abs_keeps_integers_integral() {
    assert_eq!(eval("abs(-3)"), Value::I64(3));
    assert_eq!(eval("abs(3)"), Value::I64(3));
    assert_eq!(eval("abs(-2.5)"), Value::F64(2.5));
}

#[test]
fn exp_ln_log10_sqrt() {
    close(f("exp(0)"), 1.0);
    close(f("exp(1)"), std::f64::consts::E);
    close(f("ln(1)"), 0.0);
    close(f("ln(2.718281828459045)"), 1.0);
    close(f("log10(1000)"), 3.0);
    close(f("sqrt(9)"), 3.0);
    close(f("sqrt(2)"), std::f64::consts::SQRT_2);
}

#[test]
fn non_finite_math_results_become_null() {
    assert_eq!(eval("ln(0)"), Value::Null, "ln(0) is -inf");
    assert_eq!(eval("ln(-1)"), Value::Null, "ln of a negative is NaN");
    assert_eq!(eval("sqrt(-1)"), Value::Null);
    assert_eq!(eval("exp(100000)"), Value::Null, "overflows to +inf");
}

#[test]
fn pow() {
    close(f("pow(2, 10)"), 1024.0);
    close(f("pow(9, 0.5)"), 3.0);
    close(f("pow(2, -1)"), 0.5);
    assert_eq!(eval("pow(0, 0)"), Value::F64(1.0));
}

#[test]
fn floor_ceil_round() {
    close(f("floor(1.7)"), 1.0);
    close(f("floor(-1.2)"), -2.0);
    close(f("ceil(1.2)"), 2.0);
    close(f("ceil(-1.7)"), -1.0);
    close(f("round(1.5)"), 2.0);
    close(f("round(1.4)"), 1.0);
    close(f("round(-1.5)"), -2.0);
    // Integers pass through unchanged, and stay integers.
    assert_eq!(eval("floor(3)"), Value::I64(3));
    assert_eq!(eval("round(3)"), Value::I64(3));
}

// ------------------------------------------------------------- collections

#[test]
fn size() {
    assert_eq!(eval("size([1, 2, 3])"), Value::I64(3));
    assert_eq!(eval("size([])"), Value::I64(0));
    assert_eq!(eval("size(null)"), Value::I64(0));
    assert_eq!(
        eval("size(7)"),
        Value::I64(1),
        "a present scalar has size 1"
    );
    let ctx = MockCtx::new().field("tags", Value::Arr(vec![Value::Str("a".into())]));
    assert_eq!(eval_in(r#"size(field("tags"))"#, &ctx), Value::I64(1));
    assert_eq!(eval_in(r#"size(field("missing"))"#, &ctx), Value::I64(0));
}

#[test]
fn contains_is_strict() {
    assert!(b("contains([1, 2, 3], 2)"));
    assert!(!b("contains([1, 2, 3], 4)"));
    assert!(b(r#"contains(["a", "b"], "a")"#));
    assert!(b("contains(7, 7)"), "a scalar contains itself");
    assert!(!b("contains(null, 1)"));
    assert!(!b("contains(null, null)"));
    // Strict: an integer is not the same value as a float.
    assert!(!b("contains([1, 2], 1.0)"));
}

#[test]
fn any_uses_expression_equality() {
    assert!(b("any([1, 2, 3], 2)"));
    assert!(!b("any([1, 2, 3], 4)"));
    // Unlike contains(), any() compares numbers across types...
    assert!(b("any([1, 2], 1.0)"));
    // ...and can look for nulls inside an array.
    assert!(b("any([1, null], null)"));
    assert!(!b("any([1, 2], null)"));
    assert!(!b("any(null, 1)"));
    assert!(!b("any(null, null)"));
}

#[test]
fn sum() {
    assert_eq!(eval("sum([1, 2, 3])"), Value::I64(6));
    assert_eq!(eval("sum([])"), Value::I64(0));
    assert_eq!(eval("sum(null)"), Value::I64(0));
    assert_eq!(eval("sum(5)"), Value::I64(5), "a scalar sums to itself");
    assert_eq!(
        eval("sum([1, null, 2])"),
        Value::I64(3),
        "nulls are skipped"
    );
    close(f("sum([1, 2.5])"), 3.5);
    assert!(try_eval(r#"sum([1, "a"])"#).is_err());
}

#[test]
fn coalesce() {
    assert_eq!(eval("coalesce(null, 3)"), Value::I64(3));
    assert_eq!(eval("coalesce(1, 2)"), Value::I64(1));
    assert_eq!(eval("coalesce(null, null, null)"), Value::Null);
    assert_eq!(eval("coalesce(null, null, 7, 8)"), Value::I64(7));
    assert_eq!(eval("coalesce(0, 1)"), Value::I64(0), "0 is not null");
    assert_eq!(eval(r#"coalesce(null, "")"#), Value::Str(String::new()));
    // Later arguments are not evaluated once a non-null is found.
    let ctx = MockCtx::new().field("s", Value::Str("x".into()));
    let e = Expr::compile(r#"coalesce(1, field("s") * 2)"#).unwrap();
    assert_eq!(e.eval(&ctx).unwrap(), Value::I64(1));
}

// --------------------------------------------------------------- accessors

#[test]
fn now_is_fixed_per_request() {
    let ctx = MockCtx::new().now(1_700_000_000_000);
    assert_eq!(eval_in("now()", &ctx), Value::I64(1_700_000_000_000));
    // The same expression sees the same instant twice.
    assert_eq!(eval_in("now() - now()", &ctx), Value::I64(0));
}

#[test]
fn field_counter_param_and_score() {
    let ctx = MockCtx::new()
        .field("price", Value::F64(9.5))
        .counter("likes", Value::I64(12))
        .param("boost", Value::F64(2.0))
        .score(1.25);
    assert_eq!(eval_in(r#"field("price")"#, &ctx), Value::F64(9.5));
    assert_eq!(eval_in(r#"counter("likes")"#, &ctx), Value::I64(12));
    assert_eq!(eval_in(r#"param("boost")"#, &ctx), Value::F64(2.0));
    assert_eq!(eval_in("score()", &ctx), Value::F64(1.25));
    assert_eq!(eval_in(r#"field("nope")"#, &ctx), Value::Null);
    // Dotted paths are passed through to the context verbatim.
    let ctx = MockCtx::new().field("user.age", Value::I64(30));
    assert_eq!(eval_in("user.age", &ctx), Value::I64(30));
}

#[test]
fn bare_identifier_resolves_field_then_counter_then_param() {
    let ctx = MockCtx::new()
        .field("a", Value::I64(1))
        .counter("a", Value::I64(2))
        .param("a", Value::I64(3))
        .counter("b", Value::I64(2))
        .param("b", Value::I64(3))
        .param("c", Value::I64(3));
    assert_eq!(eval_in("a", &ctx), Value::I64(1), "field wins");
    assert_eq!(eval_in("b", &ctx), Value::I64(2), "then counter");
    assert_eq!(eval_in("c", &ctx), Value::I64(3), "then param");
    assert_eq!(eval_in("d", &ctx), Value::Null, "then null");
}

#[test]
fn bindings_pin_an_identifier_to_one_lookup() {
    let ctx = MockCtx::new()
        .field("a", Value::I64(1))
        .counter("a", Value::I64(2));
    // Bound to the counter, the field of the same name is not consulted.
    let b = Bindings::new().counter("a");
    let e = Expr::compile_with("a", &b).unwrap();
    assert_eq!(e.eval(&ctx).unwrap(), Value::I64(2));
    // Unbound, the documented order applies.
    assert_eq!(
        Expr::compile("a").unwrap().eval(&ctx).unwrap(),
        Value::I64(1)
    );
}

// ----------------------------------------------------------- rank features

#[test]
fn saturation_matches_its_formula() {
    // x / (x + pivot)
    close(f("saturation(10, 10)"), 0.5);
    close(f("saturation(30, 10)"), 30.0 / 40.0);
    close(f("saturation(0, 10)"), 0.0);
    close(f("saturation(1, 0.5)"), 1.0 / 1.5);
    // Monotone in x, which is the whole point of the feature.
    assert!(f("saturation(100, 10)") > f("saturation(10, 10)"));
}

#[test]
fn saturation_guards_division_by_zero() {
    assert_eq!(eval("saturation(0, 0)"), Value::F64(0.0));
    assert_eq!(eval("saturation(5, -5)"), Value::F64(0.0), "x + pivot == 0");
}

#[test]
fn log_feature_matches_its_formula() {
    // ln(scaling + x)
    close(f("log_feature(0, 1)"), 0.0);
    close(f("log_feature(9, 1)"), 10f64.ln());
    close(
        f("log_feature(1, 2.718281828459045)"),
        (1.0 + std::f64::consts::E).ln(),
    );
}

#[test]
fn log_feature_guards_a_non_positive_argument() {
    assert_eq!(
        eval("log_feature(0, 0)"),
        Value::F64(0.0),
        "ln(0) would be -inf"
    );
    assert_eq!(
        eval("log_feature(-5, 1)"),
        Value::F64(0.0),
        "ln of a negative"
    );
}

#[test]
fn sigmoid_matches_its_formula() {
    // x^exp / (x^exp + pivot^exp)
    close(f("sigmoid(10, 10, 1)"), 0.5);
    close(f("sigmoid(2, 1, 2)"), 4.0 / 5.0);
    close(f("sigmoid(3, 2, 3)"), 27.0 / 35.0);
    close(f("sigmoid(0, 1, 1)"), 0.0);
}

#[test]
fn sigmoid_guards_degenerate_inputs() {
    assert_eq!(
        eval("sigmoid(0, 0, 1)"),
        Value::F64(0.0),
        "denominator is 0"
    );
    // 0^0 is 1, so this one is well defined rather than degenerate.
    close(f("sigmoid(0, 0, 0)"), 0.5);
    // A negative base with a fractional exponent is NaN: guarded to 0.0.
    assert_eq!(eval("sigmoid(-2, 1, 0.5)"), Value::F64(0.0));
}

#[test]
fn linear_is_the_identity_as_a_float() {
    assert_eq!(eval("linear(3)"), Value::F64(3.0));
    assert_eq!(eval("linear(-2.5)"), Value::F64(-2.5));
}

#[test]
fn rank_features_compose_with_arithmetic() {
    let ctx = MockCtx::new().counter("likes", Value::I64(30)).score(2.0);
    let got = Expr::compile(r#"score() * (1 + saturation(counter("likes"), 10))"#)
        .unwrap()
        .eval_score(&ctx);
    close(got, 2.0 * (1.0 + 30.0 / 40.0));
}

// -------------------------------------------------- compile-time arity etc.

#[test]
fn arity_is_checked_at_compile_time() {
    for bad in [
        "min(1)",
        "max(1)",
        "abs()",
        "abs(1, 2)",
        "pow(1)",
        "pow(1, 2, 3)",
        "now(1)",
        "size()",
        "contains([1])",
        "sum(1, 2)",
        "any([1])",
        "coalesce(1)",
        "saturation(1)",
        "log_feature(1)",
        "sigmoid(1, 2)",
        "linear()",
    ] {
        let err = Expr::compile(bad).unwrap_err().to_string();
        assert!(err.contains("takes"), "`{bad}` gave: {err}");
    }
}

#[test]
fn unknown_function_is_rejected() {
    let err = Expr::compile("frobnicate(1)").unwrap_err().to_string();
    assert!(err.contains("unknown function"), "{err}");
    assert!(err.contains("frobnicate"), "{err}");
}

#[test]
fn accessors_require_a_string_literal() {
    for bad in [
        "field(1)",
        "field()",
        r#"field("a", "b")"#,
        "counter(x)",
        r#"param(field("a"))"#,
        "score(1)",
    ] {
        assert!(Expr::compile(bad).is_err(), "`{bad}` should not compile");
    }
    assert!(Expr::compile(r#"field("a")"#).is_ok());
    assert!(Expr::compile("score()").is_ok());
}

#[test]
fn type_errors_between_literals_are_caught_at_compile_time() {
    assert!(Expr::compile(r#"1 + "a""#).is_err());
    assert!(Expr::compile(r#"abs("a")"#).is_err());
    assert!(Expr::compile(r#"sqrt(true)"#).is_err());
}
