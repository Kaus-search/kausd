//! Literals, every operator, and precedence.

mod common;

use common::{b, close, eval, eval_in, f, try_eval, MockCtx};
use wagon_core::Value;

// ---------------------------------------------------------------- literals

#[test]
fn integer_literals() {
    assert_eq!(eval("0"), Value::I64(0));
    assert_eq!(eval("42"), Value::I64(42));
    assert_eq!(eval("-42"), Value::I64(-42));
    assert_eq!(eval("9223372036854775807"), Value::I64(i64::MAX));
}

#[test]
fn float_literals() {
    assert_eq!(eval("1.5"), Value::F64(1.5));
    assert_eq!(eval("1e3"), Value::F64(1000.0));
    assert_eq!(eval("2.5e-2"), Value::F64(0.025));
    assert_eq!(eval("-0.5"), Value::F64(-0.5));
}

#[test]
fn string_literals_with_escapes() {
    assert_eq!(eval(r#""hello""#), Value::Str("hello".into()));
    assert_eq!(eval(r#""a\"b""#), Value::Str("a\"b".into()));
    assert_eq!(eval(r#""a\\b""#), Value::Str("a\\b".into()));
    assert_eq!(eval(r#""tab\there""#), Value::Str("tab\there".into()));
    assert_eq!(eval(r#""nl\nhere""#), Value::Str("nl\nhere".into()));
    assert_eq!(eval(r#""é""#), Value::Str("é".into()));
    assert_eq!(eval(r#""😀""#), Value::Str("😀".into()));
    assert_eq!(eval("\"日本語\""), Value::Str("日本語".into()));
}

#[test]
fn boolean_and_null_literals() {
    assert_eq!(eval("true"), Value::Bool(true));
    assert_eq!(eval("false"), Value::Bool(false));
    assert_eq!(eval("null"), Value::Null);
}

#[test]
fn array_literals() {
    assert_eq!(eval("[]"), Value::Arr(vec![]));
    assert_eq!(
        eval("[1, 2, 3]"),
        Value::Arr(vec![Value::I64(1), Value::I64(2), Value::I64(3)])
    );
    assert_eq!(
        eval(r#"[1, "a", true, null]"#),
        Value::Arr(vec![
            Value::I64(1),
            Value::Str("a".into()),
            Value::Bool(true),
            Value::Null
        ])
    );
    // Nested, and with a non-constant element so the dynamic path is covered.
    let ctx = MockCtx::new().field("x", Value::I64(7));
    assert_eq!(
        eval_in(r#"[field("x"), [1, 2]]"#, &ctx),
        Value::Arr(vec![
            Value::I64(7),
            Value::Arr(vec![Value::I64(1), Value::I64(2)])
        ])
    );
}

// -------------------------------------------------------------- arithmetic

#[test]
fn addition_and_subtraction() {
    assert_eq!(eval("1 + 2"), Value::I64(3));
    assert_eq!(eval("5 - 8"), Value::I64(-3));
    assert_eq!(eval("1.5 + 2"), Value::F64(3.5));
    assert_eq!(eval("1 - 0.25"), Value::F64(0.75));
}

#[test]
fn multiplication_division_remainder() {
    assert_eq!(eval("6 * 7"), Value::I64(42));
    // Division is always floating point.
    assert_eq!(eval("7 / 2"), Value::F64(3.5));
    assert_eq!(eval("6 / 3"), Value::F64(2.0));
    assert_eq!(eval("7 % 3"), Value::I64(1));
    assert_eq!(eval("-7 % 3"), Value::I64(-1));
    close(f("7.5 % 2"), 1.5);
}

#[test]
fn division_and_remainder_by_zero_are_null_not_nan() {
    assert_eq!(eval("1 / 0"), Value::Null);
    assert_eq!(eval("1.0 / 0.0"), Value::Null);
    assert_eq!(eval("0 / 0"), Value::Null);
    assert_eq!(eval("1 % 0"), Value::Null);
}

#[test]
fn integer_overflow_degrades_to_float_instead_of_panicking() {
    let v = eval("9223372036854775807 + 1");
    assert_eq!(v, Value::F64(9223372036854775807f64 + 1.0));
    let v = eval("9223372036854775807 * 2");
    assert!(matches!(v, Value::F64(_)));
}

#[test]
fn unary_minus_and_not() {
    assert_eq!(eval("-(1 + 2)"), Value::I64(-3));
    assert_eq!(eval("--3"), Value::I64(3));
    assert_eq!(eval("!true"), Value::Bool(false));
    assert_eq!(eval("!false"), Value::Bool(true));
    assert_eq!(eval("!0"), Value::Bool(true));
    assert_eq!(eval("!1"), Value::Bool(false));
    assert_eq!(eval("!!1"), Value::Bool(true));
    assert_eq!(eval(r#"!"""#), Value::Bool(true));
    assert_eq!(eval("![]"), Value::Bool(true));
}

#[test]
fn arithmetic_on_a_non_number_is_an_error_not_a_coercion() {
    assert!(try_eval(r#"1 + "a""#).is_err());
    assert!(try_eval("1 + true").is_err());
    assert!(try_eval("-[1]").is_err());
    let ctx = MockCtx::new().field("s", Value::Str("x".into()));
    let e = wagon_expr::Expr::compile(r#"field("s") * 2"#).unwrap();
    assert!(e.eval(&ctx).is_err());
    // ...but the fallible helpers stay total.
    assert_eq!(e.eval_score(&ctx), 0.0);
    assert!(!e.eval_bool(&ctx));
}

// -------------------------------------------------------------- comparison

#[test]
fn equality() {
    assert!(b("1 == 1"));
    assert!(b("1 == 1.0"));
    assert!(!b("1 == 2"));
    assert!(b("1 != 2"));
    assert!(b(r#""a" == "a""#));
    assert!(!b(r#""a" == "b""#));
    assert!(b("true == true"));
    assert!(!b("true == 1"), "bool and number are different types");
    assert!(!b(r#"1 == "1""#), "number and string are different types");
    assert!(b("[1, 2] == [1, 2]"));
    assert!(!b("[1, 2] == [2, 1]"));
    assert!(!b("[1] == [1, 2]"));
}

#[test]
fn ordered_comparison() {
    assert!(b("1 < 2"));
    assert!(!b("2 < 2"));
    assert!(b("2 <= 2"));
    assert!(b("3 > 2"));
    assert!(b("3 >= 3"));
    assert!(b("1.5 < 2"));
    assert!(b(r#""a" < "b""#));
    assert!(b(r#""abc" <= "abd""#));
    // Incomparable types are false, both ways round, for every operator.
    assert!(!b(r#"1 < "a""#));
    assert!(!b(r#""a" < 1"#));
    assert!(!b(r#"1 >= "a""#));
    assert!(!b("[1] < [2]"));
}

// ------------------------------------------------------------------- logic

#[test]
fn and_or_short_circuit_and_yield_bools() {
    assert_eq!(eval("true && true"), Value::Bool(true));
    assert_eq!(eval("true && false"), Value::Bool(false));
    assert_eq!(eval("false || true"), Value::Bool(true));
    assert_eq!(eval("false || false"), Value::Bool(false));
    // Truthiness, not just bools.
    assert_eq!(eval("1 && 2"), Value::Bool(true));
    assert_eq!(eval("0 || 0"), Value::Bool(false));
    // Short circuit: the right side would error if it were evaluated.
    let ctx = MockCtx::new().field("s", Value::Str("x".into()));
    let e = wagon_expr::Expr::compile(r#"false && (field("s") * 2 > 0)"#).unwrap();
    assert_eq!(e.eval(&ctx).unwrap(), Value::Bool(false));
    let e = wagon_expr::Expr::compile(r#"true || (field("s") * 2 > 0)"#).unwrap();
    assert_eq!(e.eval(&ctx).unwrap(), Value::Bool(true));
}

#[test]
fn ternary() {
    assert_eq!(eval("true ? 1 : 2"), Value::I64(1));
    assert_eq!(eval("false ? 1 : 2"), Value::I64(2));
    assert_eq!(eval("0 ? 1 : 2"), Value::I64(2));
    // Right-associative chaining.
    assert_eq!(eval("false ? 1 : false ? 2 : 3"), Value::I64(3));
    assert_eq!(eval("false ? 1 : true ? 2 : 3"), Value::I64(2));
    assert_eq!(eval("true ? false ? 1 : 2 : 3"), Value::I64(2));
    // The untaken branch is not evaluated.
    let ctx = MockCtx::new().field("s", Value::Str("x".into()));
    let e = wagon_expr::Expr::compile(r#"1 > 2 ? field("s") * 2 : 9"#).unwrap();
    assert_eq!(e.eval(&ctx).unwrap(), Value::I64(9));
}

// -------------------------------------------------------------- precedence

#[test]
fn arithmetic_precedence() {
    assert_eq!(eval("2 + 3 * 4"), Value::I64(14));
    assert_eq!(eval("(2 + 3) * 4"), Value::I64(20));
    assert_eq!(eval("2 * 3 + 4 * 5"), Value::I64(26));
    assert_eq!(eval("10 - 2 - 3"), Value::I64(5), "left associative");
    assert_eq!(eval("100 / 10 / 2"), Value::F64(5.0), "left associative");
    assert_eq!(eval("-2 * 3"), Value::I64(-6), "unary binds tighter than *");
    assert_eq!(eval("2 + 10 % 4"), Value::I64(4), "% binds like *");
}

#[test]
fn comparison_binds_looser_than_arithmetic() {
    assert!(b("1 + 1 == 2"));
    assert!(b("2 * 3 > 5"));
    assert!(b("1 < 2 == true"), "== is looser than <");
}

#[test]
fn logic_binds_looser_than_comparison() {
    assert!(b("1 < 2 && 3 < 4"));
    assert!(b("1 > 2 || 3 < 4"));
    // && binds tighter than ||: false && false || true  ==  (false&&false) || true
    assert!(b("false && false || true"));
    assert!(!b("true && false || false"));
    assert!(!b("!1 && true"), "! binds tighter than &&");
}

#[test]
fn ternary_is_the_loosest() {
    assert_eq!(eval("1 + 1 == 2 ? 10 + 1 : 20"), Value::I64(11));
    assert_eq!(eval("1 > 2 && true ? 10 : 20 + 1"), Value::I64(21));
}

#[test]
fn parentheses_override_everything() {
    assert_eq!(eval("((((1 + 2)))) * 3"), Value::I64(9));
    assert!(b("(1 < 2) == (3 < 4)"));
}

#[test]
fn whitespace_is_insignificant() {
    assert_eq!(eval("  1\t+\n2  "), Value::I64(3));
}

#[test]
fn source_is_preserved_verbatim() {
    let src = "  1 +\t2 ";
    let e = wagon_expr::Expr::compile(src).unwrap();
    assert_eq!(e.source(), src);
    assert_eq!(e.to_string(), src);
}

#[test]
fn expr_is_cheap_to_clone_and_shareable() {
    let e = wagon_expr::Expr::compile(r#"field("a") + 1"#).unwrap();
    let c = e.clone();
    let handle = std::thread::spawn(move || {
        let ctx = MockCtx::new().field("a", Value::I64(41));
        c.eval(&ctx).unwrap()
    });
    assert_eq!(handle.join().unwrap(), Value::I64(42));
    assert_eq!(e.source(), r#"field("a") + 1"#);
}
