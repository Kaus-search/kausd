//! Property tests.
//!
//! Three properties matter here:
//!
//! 1. Compiling arbitrary bytes never panics (it returns `Ok` or `Err`).
//! 2. Evaluating an arbitrary well-formed expression against arbitrary values
//!    never panics.
//! 3. Arithmetic agrees with a straightforward reference implementation written
//!    independently of the evaluator.

mod common;

use common::MockCtx;
use proptest::prelude::*;
use wagon_core::Value;
use wagon_expr::Expr;

// ---------------------------------------------------------------------------
// A reference implementation of the arithmetic core, written directly from the
// documented rules rather than from the evaluator's code.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum RVal {
    Null,
    I(i64),
    F(f64),
}

impl RVal {
    fn matches(self, v: &Value) -> bool {
        match (self, v) {
            (RVal::Null, Value::Null) => true,
            (RVal::I(a), Value::I64(b)) => a == *b,
            (RVal::F(a), Value::F64(b)) => a == *b || (a - b).abs() < 1e-9,
            _ => false,
        }
    }

    fn as_f64(self) -> f64 {
        match self {
            RVal::Null => f64::NAN,
            RVal::I(i) => i as f64,
            RVal::F(f) => f,
        }
    }

    fn finite(f: f64) -> RVal {
        if f.is_finite() {
            RVal::F(f)
        } else {
            RVal::Null
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

impl Op {
    fn symbol(self) -> &'static str {
        match self {
            Op::Add => "+",
            Op::Sub => "-",
            Op::Mul => "*",
            Op::Div => "/",
            Op::Rem => "%",
        }
    }

    /// The documented semantics, written out longhand.
    fn apply(self, a: RVal, b: RVal) -> RVal {
        if a == RVal::Null || b == RVal::Null {
            return RVal::Null;
        }
        if let (RVal::I(x), RVal::I(y)) = (a, b) {
            match self {
                Op::Add => {
                    return x
                        .checked_add(y)
                        .map(RVal::I)
                        .unwrap_or_else(|| RVal::finite(x as f64 + y as f64))
                }
                Op::Sub => {
                    return x
                        .checked_sub(y)
                        .map(RVal::I)
                        .unwrap_or_else(|| RVal::finite(x as f64 - y as f64))
                }
                Op::Mul => {
                    return x
                        .checked_mul(y)
                        .map(RVal::I)
                        .unwrap_or_else(|| RVal::finite(x as f64 * y as f64))
                }
                Op::Rem => return x.checked_rem(y).map(RVal::I).unwrap_or(RVal::Null),
                Op::Div => {}
            }
        }
        let (x, y) = (a.as_f64(), b.as_f64());
        match self {
            Op::Add => RVal::finite(x + y),
            Op::Sub => RVal::finite(x - y),
            Op::Mul => RVal::finite(x * y),
            Op::Div | Op::Rem if y == 0.0 => RVal::Null,
            Op::Div => RVal::finite(x / y),
            Op::Rem => RVal::finite(x % y),
        }
    }
}

#[derive(Debug, Clone)]
enum Ref {
    Int(i64),
    Float(f64),
    Null,
    Neg(Box<Ref>),
    Bin(Op, Box<Ref>, Box<Ref>),
}

impl Ref {
    /// Fully parenthesised, so rendering cannot change the meaning.
    fn render(&self) -> String {
        match self {
            Ref::Int(i) => format!("({i})"),
            // `{:?}` on an f64 always round-trips and always keeps a `.`.
            Ref::Float(f) => format!("({f:?})"),
            Ref::Null => "(null)".into(),
            Ref::Neg(i) => format!("(-{})", i.render()),
            Ref::Bin(op, a, b) => format!("({} {} {})", a.render(), op.symbol(), b.render()),
        }
    }

    fn eval(&self) -> RVal {
        match self {
            Ref::Int(i) => RVal::I(*i),
            Ref::Float(f) => RVal::F(*f),
            Ref::Null => RVal::Null,
            Ref::Neg(i) => match i.eval() {
                RVal::Null => RVal::Null,
                RVal::I(v) => v
                    .checked_neg()
                    .map(RVal::I)
                    .unwrap_or_else(|| RVal::finite(-(v as f64))),
                RVal::F(v) => RVal::finite(-v),
            },
            Ref::Bin(op, a, b) => op.apply(a.eval(), b.eval()),
        }
    }
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        Just(Op::Add),
        Just(Op::Sub),
        Just(Op::Mul),
        Just(Op::Div),
        Just(Op::Rem),
    ]
}

fn ref_strategy() -> impl Strategy<Value = Ref> {
    let leaf = prop_oneof![
        (-10_000i64..10_000).prop_map(Ref::Int),
        (-1_000.0f64..1_000.0).prop_map(Ref::Float),
        Just(Ref::Null),
    ];
    leaf.prop_recursive(4, 32, 2, |inner| {
        prop_oneof![
            inner.clone().prop_map(|i| Ref::Neg(Box::new(i))),
            (op_strategy(), inner.clone(), inner).prop_map(|(op, a, b)| Ref::Bin(
                op,
                Box::new(a),
                Box::new(b)
            )),
        ]
    })
}

/// Arbitrary `Value`s, including the awkward ones.
fn value_strategy() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-1_000i64..1_000).prop_map(Value::I64),
        (-1_000.0f64..1_000.0).prop_map(Value::F64),
        (-1_000i64..1_000).prop_map(Value::Date),
        "[a-z ]{0,8}".prop_map(Value::Str),
        proptest::collection::vec(
            prop_oneof![
                Just(Value::Null),
                (-10i64..10).prop_map(Value::I64),
                "[a-z]{0,3}".prop_map(Value::Str)
            ],
            0..4
        )
        .prop_map(Value::Arr),
    ]
}

/// Well-formed expression sources over `a`, `b`, `c` and a few literals.
fn source_strategy() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        Just("a".to_string()),
        Just("b".to_string()),
        Just("c".to_string()),
        Just(r#"field("a")"#.to_string()),
        Just(r#"counter("b")"#.to_string()),
        Just(r#"param("c")"#.to_string()),
        Just("score()".to_string()),
        Just("now()".to_string()),
        Just("null".to_string()),
        Just("[1, 2, 3]".to_string()),
        Just(r#""x""#.to_string()),
        (-100i64..100).prop_map(|i| i.to_string()),
    ];
    leaf.prop_recursive(4, 48, 3, |inner| {
        prop_oneof![
            (
                inner.clone(),
                inner.clone(),
                "[+\\-*/%]|==|!=|<|<=|>|>=|&&|\\|\\|"
            )
                .prop_map(|(a, b, op)| format!("({a} {op} {b})")),
            inner.clone().prop_map(|a| format!("(-{a})")),
            inner.clone().prop_map(|a| format!("(!{a})")),
            (inner.clone(), inner.clone(), inner.clone())
                .prop_map(|(a, b, c)| format!("({a} ? {b} : {c})")),
            inner.clone().prop_map(|a| format!("size({a})")),
            inner.clone().prop_map(|a| format!("sum({a})")),
            inner.clone().prop_map(|a| format!("abs({a})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("contains({a}, {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("any({a}, {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("coalesce({a}, {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("saturation({a}, {b})")),
            (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("log_feature({a}, {b})")),
            (inner.clone(), inner.clone(), inner)
                .prop_map(|(a, b, c)| format!("sigmoid({a}, {b}, {c})")),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// Arithmetic agrees with the reference implementation, value for value.
    #[test]
    fn arithmetic_matches_the_reference(r in ref_strategy()) {
        let src = r.render();
        let expr = Expr::compile(&src).expect("generated source must compile");
        let got = expr.eval(&MockCtx::new()).expect("arithmetic over numbers and null cannot fail");
        let want = r.eval();
        prop_assert!(
            want.matches(&got),
            "`{src}`: engine gave {got:?}, reference gave {want:?}"
        );
    }

    /// Constant folding must not change the answer: the same tree evaluated
    /// through dynamic field accessors gives the same result.
    #[test]
    fn folding_does_not_change_the_answer(a in -1000i64..1000, b in -1000i64..1000, op in op_strategy()) {
        let folded = Expr::compile(&format!("{a} {} {b}", op.symbol())).unwrap();
        let dynamic = Expr::compile(&format!(r#"field("a") {} field("b")"#, op.symbol())).unwrap();
        let ctx = MockCtx::new().field("a", Value::I64(a)).field("b", Value::I64(b));
        prop_assert_eq!(
            folded.eval(&MockCtx::new()).unwrap(),
            dynamic.eval(&ctx).unwrap()
        );
    }

    /// Evaluating a well-formed expression over arbitrary values never panics,
    /// and the total helpers always produce a usable answer.
    #[test]
    fn evaluation_over_arbitrary_values_never_panics(
        src in source_strategy(),
        a in value_strategy(),
        b in value_strategy(),
        c in value_strategy(),
        score in -1e6..1e6f64,
        now in 0i64..2_000_000_000_000,
    ) {
        let ctx = MockCtx::new()
            .field("a", a)
            .counter("b", b)
            .param("c", c)
            .score(score)
            .now(now);
        // Some generated sources are type errors between literals, which the
        // compiler rejects up front: that is the point, so skip those.
        let expr = match Expr::compile(&src) {
            Ok(e) => e,
            Err(_) => return Ok(()),
        };
        let _ = expr.eval(&ctx);               // Ok or Err, never a panic
        let s = expr.eval_score(&ctx);
        prop_assert!(s.is_finite(), "`{}` produced a non-finite score {s}", src);
        let _ = expr.eval_bool(&ctx);
    }

    /// Arbitrary bytes compile or fail; they never panic.
    #[test]
    fn compiling_arbitrary_text_never_panics(src in ".{0,120}") {
        let _ = Expr::compile(&src);
    }

    /// Token salad: more likely than random text to reach deep parser states.
    #[test]
    fn compiling_token_salad_never_panics(
        parts in proptest::collection::vec(
            prop_oneof![
                Just("("), Just(")"), Just("["), Just("]"), Just(","), Just("?"), Just(":"),
                Just("+"), Just("-"), Just("*"), Just("/"), Just("%"), Just("=="), Just("!="),
                Just("<"), Just(">"), Just("&&"), Just("||"), Just("!"), Just("1"), Just("1.5"),
                Just("null"), Just("true"), Just("\""), Just("\"a\""), Just("min"), Just("field"),
                Just("score()"), Just("now"), Just("x"), Just("\\u"), Just(" "),
            ],
            0..40
        )
    ) {
        let src: String = parts.concat();
        let _ = Expr::compile(&src);
    }

    /// Deep nesting is rejected rather than overflowing the stack.
    #[test]
    fn deep_nesting_is_rejected(depth in 200usize..4_000) {
        let src = format!("{}1{}", "(".repeat(depth), ")".repeat(depth));
        let err = Expr::compile(&src).unwrap_err().to_string();
        prop_assert!(err.contains("nests too deeply"), "{err}");

        let src = format!("{}1{}", "abs(".repeat(depth), ")".repeat(depth));
        prop_assert!(Expr::compile(&src).is_err());

        let src = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        prop_assert!(Expr::compile(&src).is_err());

        let src = "-".repeat(depth) + "1";
        prop_assert!(Expr::compile(&src).is_err());
    }

    /// Whatever the data, a compiled filter answers true or false, and a
    /// compiled score is always a finite number.
    #[test]
    fn total_helpers_are_total(v in value_strategy()) {
        let ctx = MockCtx::new().field("x", v);
        for src in [
            r#"field("x")"#,
            r#"field("x") + 1"#,
            r#"field("x") < 10"#,
            r#"size(field("x")) > 0"#,
            r#"coalesce(field("x"), 0) * 2"#,
            r#"saturation(coalesce(field("x"), 0), 10)"#,
        ] {
            let e = Expr::compile(src).unwrap();
            let s = e.eval_score(&ctx);
            prop_assert!(s.is_finite(), "`{src}` gave {s}");
            let _ = e.eval_bool(&ctx);
        }
    }
}
