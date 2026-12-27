//! [`ExprEngine`](crate::ExprEngine) over the real `wagon-expr`.
//!
//! This is the seam `UnavailableExprEngine` held open while `wagon-expr` was a
//! stub. It is now the default for every engine in the process, so
//! `script_score`, `script_filter` and `sort: _expr` work rather than returning
//! a 400.
//!
//! # Bindings
//!
//! A bare identifier in an expression resolves field → counter → param. Given an
//! index schema and the request's parameter names that order can be settled at
//! compile time ([`wagon_expr::Expr::compile_with`]), which turns up to three
//! lookups per document into one. [`WagonExprEngine::for_schema`] builds those
//! bindings; the plain [`WagonExprEngine::new`] leaves identifiers dynamic, which
//! is what a caller with no schema in hand (the explain path on an unknown
//! field, a named-query validation) needs.
//!
//! The Tantivy engine does not route through this type for search: `wagon-query`
//! and `wagon-collect` compile expressions themselves, with the same bindings,
//! inside the compiled query. This is what the `MemEngine` uses, and what
//! `_explain` uses to describe a scored document.

use crate::engine::{CompiledExpr, ExprEngine};
use std::collections::BTreeMap;
use wagon_core::store::EvalContext;
use wagon_core::{IndexSchema, Result, Value};
use wagon_expr::{Bindings, Expr};

/// Compiles expression source with `wagon-expr`.
#[derive(Debug, Default)]
pub struct WagonExprEngine {
    bindings: Bindings,
}

impl WagonExprEngine {
    /// Every bare identifier stays dynamic.
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve bare identifiers against a schema's fields and counters, plus the
    /// parameter names a request carries.
    pub fn for_schema(schema: &IndexSchema, params: &BTreeMap<String, Value>) -> Self {
        let bindings = Bindings::new()
            .fields(schema.fields.iter().map(|f| f.name.clone()))
            .counters(schema.counters.iter().map(|c| c.name.clone()))
            .params(params.keys().cloned());
        WagonExprEngine { bindings }
    }
}

impl ExprEngine for WagonExprEngine {
    fn compile(&self, source: &str) -> Result<Box<dyn CompiledExpr>> {
        Ok(Box::new(Expr::compile_with(source, &self.bindings)?))
    }
}

impl CompiledExpr for Expr {
    fn eval_score(&self, ctx: &dyn EvalContext) -> f64 {
        Expr::eval_score(self, ctx)
    }

    fn eval_bool(&self, ctx: &dyn EvalContext) -> bool {
        Expr::eval_bool(self, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wagon_core::WagonError;

    struct Ctx;
    impl EvalContext for Ctx {
        fn field(&self, _: &str) -> Value {
            Value::F64(2.0)
        }
        fn counter(&self, _: &str) -> Value {
            Value::I64(40)
        }
        fn param(&self, _: &str) -> Value {
            Value::Null
        }
        fn score(&self) -> f64 {
            1.5
        }
        fn now_ms(&self) -> i64 {
            0
        }
    }

    #[test]
    fn compiles_and_scores() {
        let e = WagonExprEngine::new();
        let c = e
            .compile("score() * saturation(counter(\"likes\"), 10.0)")
            .unwrap();
        // 1.5 * 40/(40+10) = 1.2
        assert!((c.eval_score(&Ctx) - 1.2).abs() < 1e-9);
        assert!(c.eval_bool(&Ctx));
    }

    #[test]
    fn a_bad_expression_is_an_expr_error_not_a_panic() {
        let err = match WagonExprEngine::new().compile("1 +") {
            Err(e) => e,
            Ok(_) => panic!("`1 +` must not compile"),
        };
        assert!(matches!(err, WagonError::Expr(_)));
        assert_eq!(err.status_code(), 400);
    }
}
