//! Malformed input must produce `WagonError::Expr` with a position — never a
//! panic, never a stack overflow, whatever the bytes are.

mod common;

use common::MockCtx;
use wagon_core::WagonError;
use wagon_expr::{Expr, MAX_DEPTH};

#[track_caller]
fn rejected(src: &str) -> String {
    match Expr::compile(src) {
        Ok(e) => panic!("`{src}` compiled to {:?}, expected an error", e.root()),
        Err(e) => {
            assert!(
                matches!(e, WagonError::Expr(_)),
                "`{src}` gave the wrong error variant: {e:?}"
            );
            assert_eq!(e.status_code(), 400);
            let msg = e.to_string();
            assert!(
                msg.contains("at byte") || msg.contains("takes") || msg.contains("unknown"),
                "`{src}` gave an unhelpful message: {msg}"
            );
            msg
        }
    }
}

#[test]
fn empty_and_blank_input() {
    rejected("");
    rejected("   ");
    rejected("\n\t");
}

#[test]
fn unbalanced_parentheses() {
    rejected("(");
    rejected(")");
    rejected("(1");
    rejected("1)");
    rejected("((1)");
    rejected("(1))");
    rejected("min(1, 2");
    rejected("[1, 2");
    rejected("[1, 2))");
    let msg = rejected("(1 + 2");
    assert!(msg.contains("to close the `(` at byte 0"), "{msg}");
}

#[test]
fn lone_and_dangling_operators() {
    for src in [
        "+", "-", "*", "/", "%", "<", ">", "==", "&&", "||", "!", "?", ":", ",", "1 +", "1 *",
        "* 1", "/ 1", "1 + * 2", "1 ? 2", "1 ? 2 :", "1 :", "&& 1", "1 &&",
    ] {
        rejected(src);
    }
}

#[test]
fn single_character_logical_and_assignment_operators() {
    let msg = rejected("1 & 2");
    assert!(msg.contains("`&&`"), "{msg}");
    let msg = rejected("1 | 2");
    assert!(msg.contains("`||`"), "{msg}");
    let msg = rejected("1 = 2");
    assert!(msg.contains("`==`"), "{msg}");
}

#[test]
fn unterminated_and_malformed_strings() {
    let msg = rejected("\"abc");
    assert!(msg.contains("unterminated"), "{msg}");
    rejected("\"abc\\");
    rejected(r#""\q""#);
    rejected(r#""\u00""#);
    rejected(r#""\uZZZZ""#);
    rejected(r#""\ud83d""#); // lone high surrogate
    rejected(r#""\udc00""#); // lone low surrogate
    rejected("'single quotes are not strings'");
}

#[test]
fn malformed_numbers_and_identifiers() {
    rejected("1abc");
    rejected("1.2.3");
    rejected("a.");
    rejected("a..b");
    rejected(".5");
}

#[test]
fn unicode_input_is_rejected_cleanly_not_panicked_on() {
    for src in [
        "é",
        "日本語",
        "1 + é",
        "🎉",
        "\u{200b}",
        "field(\"a\") ☃ 1",
        "¡1!",
    ] {
        let e = Expr::compile(src);
        assert!(e.is_err(), "`{src}` should not compile");
    }
    // A multi-byte character inside a string is perfectly legal, though.
    assert!(Expr::compile("\"日本語 🎉\"").is_ok());
    // And the error position must not split a character: the message is valid UTF-8
    // by construction, since it comes back as a Rust String.
    let msg = Expr::compile("\"日本語\" + ☃").unwrap_err().to_string();
    assert!(msg.contains("unexpected character"), "{msg}");
}

/// A `\u` escape whose four bytes end inside a multi-byte character.
///
/// The lexer checked that four bytes were there and then sliced the source
/// by byte offset, which panics when the fourth byte is in the middle of a
/// character. `"\uaaA\u{a1}"` is the shortest case: three hex digits and
/// then the first byte of a two-byte character. The escape is malformed
/// either way, so the only question was whether it came back as an error or
/// as a panic -- and an expression arrives in an HTTP request body, so a
/// panic is reachable by anyone who can search.
#[test]
fn a_unicode_escape_cut_short_by_a_multibyte_character_is_an_error_not_a_panic() {
    for src in [
        "\"\\uaaA\u{a1}\"",
        "\"\\u00\u{e9}\"",
        "\"\\u\u{1f389}\"",
        "\"\\uab\u{65e5}\"",
    ] {
        let e = Expr::compile(src);
        assert!(e.is_err(), "`{src}` should not compile");
        assert!(
            e.unwrap_err().to_string().contains("`\\u` escape"),
            "`{src}` should be refused as a bad escape"
        );
    }
    // The well-formed escapes next door still work.
    assert!(Expr::compile("\"\\u0041\"").is_ok());
    assert!(Expr::compile("\"\\ud83c\\udf89\"").is_ok());
}

#[test]
fn deep_nesting_returns_an_error_instead_of_overflowing_the_stack() {
    for depth in [MAX_DEPTH, 1_000, 10_000, 100_000] {
        let src = format!("{}1{}", "(".repeat(depth), ")".repeat(depth));
        let msg = rejected(&src);
        assert!(msg.contains("nests too deeply"), "{msg}");
    }
    // Unbalanced and deep at once.
    rejected(&"(".repeat(100_000));
    rejected(&"-".repeat(100_000));
    rejected(&"!".repeat(100_000));
    rejected(&"[".repeat(100_000));
    // Deeply nested calls too.
    let src = format!("{}1{}", "abs(".repeat(50_000), ")".repeat(50_000));
    rejected(&src);
}

#[test]
fn modest_nesting_still_compiles() {
    let src = format!("{}1 + 1{}", "(".repeat(40), ")".repeat(40));
    assert!(Expr::compile(&src).is_ok(), "40 levels should be fine");
    // A long flat chain is iterative, not recursive: it must compile.
    let src = (0..5_000)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(" + ");
    let e = Expr::compile(&src).expect("a long flat chain is not deep");
    assert_eq!(
        e.eval(&MockCtx::new()).unwrap(),
        wagon_core::Value::I64((0..5_000i64).sum())
    );
}

#[test]
fn garbage_bytes_never_panic() {
    // A spread of shapes that have historically broken hand-written parsers.
    let cases = [
        "((((",
        "))))",
        "[[[[",
        "]]]]",
        "?:?:?:",
        ",,,,",
        "1,2",
        "()",
        "[,]",
        "[1,]",
        "min(,)",
        "min(1,)",
        "field(",
        "field()",
        "field(\"a\"",
        "score(",
        "now(",
        "now()()",
        "1 1",
        "true false",
        "nullnull",
        "truex",
        "0x10",
        "1e",
        "1e+",
        "--",
        "!!",
        "1 ? ? 2 : 3",
        "\\",
        "\u{0}",
        "\u{1b}[31m",
    ];
    for src in cases {
        // The only requirement: a Result, not a panic.
        let _ = Expr::compile(src);
    }
    // And a few that must specifically be errors.
    for src in ["[,]", "min(,)", "1 1", "now()()", "0x10", "1e"] {
        rejected(src);
    }
}

#[test]
fn trailing_tokens_are_reported() {
    let msg = rejected("1 + 2 3");
    assert!(msg.contains("after the end of the expression"), "{msg}");
}

#[test]
fn runtime_type_errors_are_errors_not_panics() {
    use wagon_core::Value;
    let ctx = MockCtx::new()
        .field("s", Value::Str("x".into()))
        .field("arr", Value::Arr(vec![Value::I64(1)]));
    for src in [
        r#"field("s") + 1"#,
        r#"field("arr") * 2"#,
        r#"-field("s")"#,
        r#"abs(field("s"))"#,
        r#"sum(field("s"))"#,
        r#"min(field("s"), 1)"#,
        r#"saturation(field("s"), 1)"#,
    ] {
        let e = Expr::compile(src).unwrap();
        assert!(e.eval(&ctx).is_err(), "`{src}` should fail at run time");
        // The total helpers absorb it.
        assert_eq!(e.eval_score(&ctx), 0.0, "`{src}`");
        assert!(!e.eval_bool(&ctx), "`{src}`");
    }
}
