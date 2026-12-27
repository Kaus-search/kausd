//! Typed expression language for ranking and filtering.
//!
//! Source is compiled once into an AST walked by a tight evaluator, and evaluated
//! per document against an [`EvalContext`]. See SPEC.md for the required surface.
//!
//! ```
//! # use wagon_expr::Expr;
//! let e = Expr::compile("saturation(counter(\"likes\"), 50.0) * 2").unwrap();
//! assert_eq!(e.source(), "saturation(counter(\"likes\"), 50.0) * 2");
//! ```
//!
//! # Grammar
//!
//! ```text
//! expr        = ternary
//! ternary     = or [ "?" ternary ":" ternary ]        (right associative)
//! or          = and        { "||" and }
//! and         = equality   { "&&" equality }
//! equality    = relational { ("==" | "!=") relational }
//! relational  = additive   { ("<" | "<=" | ">" | ">=") additive }
//! additive    = multiplic  { ("+" | "-") multiplic }
//! multiplic   = unary      { ("*" | "/" | "%") unary }
//! unary       = ("-" | "!") unary | primary
//! primary     = int | float | string | "true" | "false" | "null"
//!             | "[" [ expr { "," expr } ] "]"
//!             | accessor | call | ident
//!             | "(" expr ")"
//! accessor    = ("field" | "counter" | "param") "(" string ")" | "score" "(" ")"
//! call        = ident "(" [ expr { "," expr } ] ")"
//! ident       = alpha_ { alnum_ } { "." alpha_ { alnum_ } }
//! ```
//!
//! All binary operators are left-associative; the ternary is right-associative.
//!
//! # Null semantics (migration-critical)
//!
//! `null` is a real value, and these rules are fixed. They are what a system
//! moving off another engine will compare against, so they are spelled out here
//! and each one has its own test in `tests/null_semantics.rs`.
//!
//! | Form | Result |
//! |---|---|
//! | `null == null` | **`true`** |
//! | `null != null` | `false` |
//! | `null == 0`, `null == ""`, `null == false` | `false` |
//! | `null + 1`, `null * x`, `-null`, any arithmetic touching null | `null` |
//! | `null < 1`, `1 <= null`, `null > null`, any ordered comparison | **`false`** |
//! | `null && true`, `null \|\| false`, `null ? a : b` | null is **false** |
//! | `!null` | `true` |
//! | `size(null)` | `0` |
//! | `contains(null, x)`, `any(null, x)` | `false` |
//! | `coalesce(null, null, 3)` | `3` (first non-null; `null` if all are null) |
//! | `sum([1, null, 2])` | `3` (nulls contribute nothing) |
//! | `min(1, null)`, `max(null, 2)`, `abs(null)`, `saturation(null, 2)` | `null` |
//!
//! Two more totality rules keep bad data out of a score:
//!
//! * Division or `%` by zero yields `null`, never a panic and never infinity.
//! * Any arithmetic or math-function result that is not finite (`NaN`, `±inf`)
//!   yields `null`. The four rank features instead yield `0.0` on any degenerate
//!   input, because they are defined to produce a score.
//!
//! Applying arithmetic to a value that is neither numeric nor null (a string, an
//! array, a bool) is an *error*, not a silent coercion: [`Expr::eval`] returns
//! `WagonError::Expr`. Between two literals that error is raised at compile time.
//!
//! # Performance notes
//!
//! * [`Expr`] is `Send + Sync` and clones with two atomic increments — it is
//!   compiled once per query and shared by every scoring thread.
//! * Evaluation of the common path (arithmetic and comparison over numeric
//!   fields, counters and params) allocates nothing: numbers are returned by
//!   value and literals — including folded string and array literals — are
//!   borrowed out of the AST through `Cow`.
//! * A bare identifier resolves field → counter → param. When the caller knows
//!   the names up front, [`Expr::compile_with`] resolves that order at compile
//!   time so the hot path does a single lookup; plain [`Expr::compile`] leaves
//!   the three-step fallback in place.

#![forbid(unsafe_code)]

mod eval;
mod funcs;
mod lexer;
mod ops;
mod parser;

pub use funcs::Func;
pub use ops::{cmp_values, eq_values, truthy, BinOp};
pub use parser::MAX_DEPTH;

use std::collections::HashSet;
use std::sync::Arc;
use wagon_core::store::EvalContext;
use wagon_core::{Result, Value};

/// A compiled expression, ready to evaluate. Cheap to clone and share across threads.
#[derive(Debug, Clone)]
pub struct Expr {
    pub(crate) source: Arc<str>,
    pub(crate) node: std::sync::Arc<Node>,
}

/// Internal AST node. Public only so the crate's own modules can build it.
#[derive(Debug)]
#[non_exhaustive]
pub enum Node {
    /// A constant. Produced by the lexer and by constant folding.
    Lit(Value),
    /// An array literal with at least one non-constant element.
    Array(Vec<Node>),
    /// Unary `-`.
    Neg(Box<Node>),
    /// Unary `!`.
    Not(Box<Node>),
    /// Arithmetic or comparison.
    Binary {
        /// The operator.
        op: BinOp,
        /// Left operand.
        lhs: Box<Node>,
        /// Right operand.
        rhs: Box<Node>,
    },
    /// `&&`, short-circuiting; always yields a bool.
    And(Box<Node>, Box<Node>),
    /// `||`, short-circuiting; always yields a bool.
    Or(Box<Node>, Box<Node>),
    /// `cond ? then : otherwise`.
    Ternary {
        /// The condition, read for truthiness.
        cond: Box<Node>,
        /// Taken when the condition is truthy.
        then: Box<Node>,
        /// Taken otherwise.
        otherwise: Box<Node>,
    },
    /// `field("name")`, or a bare identifier bound to a field at compile time.
    Field(Box<str>),
    /// `counter("name")`, or a bare identifier bound to a counter.
    Counter(Box<str>),
    /// `param("name")`, or a bare identifier bound to a parameter.
    Param(Box<str>),
    /// An unbound bare identifier: field, then counter, then param, at run time.
    Ident(Box<str>),
    /// `score()`.
    Score,
    /// A built-in call.
    Call {
        /// Which built-in.
        func: Func,
        /// Its arguments, already arity-checked.
        args: Vec<Node>,
    },
}

/// Names the caller knows about, used to resolve bare identifiers at compile time.
///
/// Without it, a bare identifier costs up to three context lookups per document.
/// With it, `likes` compiles straight to a counter read:
///
/// ```
/// # use wagon_expr::{Bindings, Expr};
/// let b = Bindings::new().counter("likes").field("price");
/// let e = Expr::compile_with("price * 2 + likes", &b).unwrap();
/// # let _ = e;
/// ```
#[derive(Debug, Clone, Default)]
pub struct Bindings {
    fields: HashSet<String>,
    counters: HashSet<String>,
    params: HashSet<String>,
}

impl Bindings {
    /// An empty set of bindings: every bare identifier stays dynamic.
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare a field name.
    pub fn field(mut self, name: impl Into<String>) -> Self {
        self.fields.insert(name.into());
        self
    }

    /// Declare a counter name.
    pub fn counter(mut self, name: impl Into<String>) -> Self {
        self.counters.insert(name.into());
        self
    }

    /// Declare a request-parameter name.
    pub fn param(mut self, name: impl Into<String>) -> Self {
        self.params.insert(name.into());
        self
    }

    /// Declare many field names at once.
    pub fn fields<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.fields.extend(names.into_iter().map(Into::into));
        self
    }

    /// Declare many counter names at once.
    pub fn counters<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.counters.extend(names.into_iter().map(Into::into));
        self
    }

    /// Declare many parameter names at once.
    pub fn params<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.params.extend(names.into_iter().map(Into::into));
        self
    }

    /// Resolve a bare identifier in the documented order: field, counter, param.
    fn resolve(&self, name: &str) -> Node {
        let key: Box<str> = name.into();
        if self.fields.contains(name) {
            Node::Field(key)
        } else if self.counters.contains(name) {
            Node::Counter(key)
        } else if self.params.contains(name) {
            Node::Param(key)
        } else {
            Node::Ident(key)
        }
    }
}

impl Expr {
    /// Parse and typecheck. Returns [`WagonError::Expr`] on bad input; never panics.
    pub fn compile(source: &str) -> Result<Expr> {
        Expr::compile_with(source, &Bindings::default())
    }

    /// Like [`Expr::compile`], but bare identifiers whose names appear in
    /// `bindings` are resolved to a single accessor at compile time.
    pub fn compile_with(source: &str, bindings: &Bindings) -> Result<Expr> {
        let node = parser::parse(source, bindings)?;
        Ok(Expr {
            source: Arc::from(source),
            node: Arc::new(node),
        })
    }

    /// The source this was compiled from, verbatim.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The compiled root node. Useful for tests and for `_explain`.
    pub fn root(&self) -> &Node {
        &self.node
    }

    /// Evaluate against one document.
    pub fn eval(&self, ctx: &dyn EvalContext) -> Result<Value> {
        eval::eval_node(&self.node, ctx).map(|v| v.into_owned())
    }

    /// Evaluate and coerce to a score. Null and non-numeric results become 0.0.
    pub fn eval_score(&self, ctx: &dyn EvalContext) -> f64 {
        self.eval(ctx).ok().and_then(|v| v.as_f64()).unwrap_or(0.0)
    }

    /// Evaluate for a filter. Null, false, 0 and empty are false; everything else true.
    pub fn eval_bool(&self, ctx: &dyn EvalContext) -> bool {
        match self.eval(ctx) {
            Ok(v) => ops::truthy(&v),
            Err(_) => false,
        }
    }
}

impl std::fmt::Display for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.source)
    }
}

/// `Expr` crosses threads and lives for the length of a query: hold the compiler
/// to that.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync + Clone + 'static>() {}
    assert_send_sync::<Expr>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use wagon_core::WagonError;

    /// The error path must be an error, not a panic, and must say where.
    #[test]
    fn compile_errors_carry_a_position() {
        let e = Expr::compile("1 +").unwrap_err();
        assert!(matches!(e, WagonError::Expr(_)));
        assert!(e.to_string().contains("byte 3"), "{e}");
    }

    #[test]
    fn constant_folding_happens_at_compile_time() {
        let e = Expr::compile("2 * 3 + 1").unwrap();
        assert!(matches!(e.root(), Node::Lit(Value::I64(7))));
        // A literal array folds too, so `contains` borrows it per document.
        let e = Expr::compile("[1, 2, 3]").unwrap();
        assert!(matches!(e.root(), Node::Lit(Value::Arr(_))));
    }

    #[test]
    fn bindings_resolve_identifiers_at_compile_time() {
        let b = Bindings::new()
            .counter("likes")
            .field("price")
            .param("boost");
        assert!(matches!(
            Expr::compile_with("likes", &b).unwrap().root(),
            Node::Counter(_)
        ));
        assert!(matches!(
            Expr::compile_with("price", &b).unwrap().root(),
            Node::Field(_)
        ));
        assert!(matches!(
            Expr::compile_with("boost", &b).unwrap().root(),
            Node::Param(_)
        ));
        assert!(matches!(
            Expr::compile_with("unknown", &b).unwrap().root(),
            Node::Ident(_)
        ));
    }

    /// `intersects` exists because a feed ranker asks "does this document's
    /// multi-valued field share anything with the list this request cares
    /// about". Before it, that question needed a loop, and a loop is the one
    /// thing a single expression cannot hold.
    mod intersects_tests {
        use super::*;
        use wagon_core::store::EvalContext;

        struct Doc(Value);
        impl EvalContext for Doc {
            fn field(&self, _: &str) -> Value {
                self.0.clone()
            }
            fn counter(&self, _: &str) -> Value {
                Value::Null
            }
            fn param(&self, _: &str) -> Value {
                Value::Arr(vec![Value::I64(3), Value::I64(900)])
            }
            fn score(&self) -> f64 {
                1.0
            }
            fn now_ms(&self) -> i64 {
                0
            }
        }

        fn run(doc: Value, src: &str) -> Value {
            let b = Bindings::new().field("circle_ids").param("wanted");
            Expr::compile_with(src, &b)
                .unwrap()
                .eval(&Doc(doc))
                .unwrap()
        }

        #[test]
        fn a_shared_value_is_found_whichever_side_it_is_on() {
            let doc = Value::Arr(vec![Value::I64(7), Value::I64(900)]);
            assert_eq!(
                run(doc, r#"intersects(field("circle_ids"), param("wanted"))"#),
                Value::Bool(true)
            );
        }

        #[test]
        fn disjoint_lists_do_not_intersect() {
            let doc = Value::Arr(vec![Value::I64(7), Value::I64(8)]);
            assert_eq!(
                run(doc, r#"intersects(field("circle_ids"), param("wanted"))"#),
                Value::Bool(false)
            );
        }

        /// A single value is a list of one, which is what a field holding one
        /// id looks like.
        #[test]
        fn a_single_value_counts_as_a_list_of_one() {
            assert_eq!(
                run(
                    Value::I64(900),
                    r#"intersects(field("circle_ids"), param("wanted"))"#
                ),
                Value::Bool(true)
            );
        }

        /// Matching `any`, not `contains`: a field holding I64 still matches a
        /// param that arrived as F64, because JSON numbers lose that
        /// distinction on the way in.
        #[test]
        fn numbers_match_across_widths() {
            let doc = Value::Arr(vec![Value::F64(900.0)]);
            assert_eq!(
                run(doc, r#"intersects(field("circle_ids"), param("wanted"))"#),
                Value::Bool(true)
            );
        }

        #[test]
        fn a_missing_field_intersects_nothing_rather_than_erroring() {
            assert_eq!(
                run(
                    Value::Null,
                    r#"intersects(field("circle_ids"), param("wanted"))"#
                ),
                Value::Bool(false)
            );
        }

        /// The shape this was added for: tiers selected by set membership,
        /// combined with `max`, which is what a loop accumulating a maximum
        /// was computing. A bool does not multiply -- the language refuses
        /// `4 * intersects(..)` rather than quietly reading true as 1 -- so a
        /// tier is written as the ternary it is.
        #[test]
        fn tiers_combine_with_max_the_way_an_accumulating_loop_did() {
            let doc = Value::Arr(vec![Value::I64(900)]);
            let got = run(
                doc,
                r#"max(0, intersects(field("circle_ids"), param("wanted")) ? 4 : 0)"#,
            );
            assert_eq!(got.as_f64().unwrap(), 4.0);
        }

        #[test]
        fn a_bool_is_not_a_number_and_says_so() {
            let b = Bindings::new().field("circle_ids").param("wanted");
            let err = Expr::compile_with(
                r#"4 * intersects(field("circle_ids"), param("wanted"))"#,
                &b,
            )
            .and_then(|e| e.eval(&Doc(Value::Arr(vec![Value::I64(900)]))))
            .unwrap_err();
            assert!(err.to_string().contains("bool"), "{err}");
        }
    }
}
