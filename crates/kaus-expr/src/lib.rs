//! Typed expression language for ranking and filtering.
//!
//! Source is compiled once into a closure tree and evaluated per document against
//! an [`EvalContext`]. See SPEC.md for the required surface.
//!
//! The public API below is fixed: other crates compile against it.

use kaus_core::store::EvalContext;
use kaus_core::{KausError, Result, Value};

/// A compiled expression, ready to evaluate. Cheap to clone and share across threads.
#[derive(Debug, Clone)]
pub struct Expr {
    pub(crate) source: String,
    pub(crate) node: std::sync::Arc<Node>,
}

/// Internal AST node. Public only so the crate's own modules can build it.
#[derive(Debug)]
#[non_exhaustive]
pub enum Node {
    /// Placeholder until the parser lands.
    Unimplemented,
}

impl Expr {
    /// Parse and typecheck. Returns [`KausError::Expr`] on bad input; never panics.
    pub fn compile(source: &str) -> Result<Expr> {
        let _ = source;
        Err(KausError::Expr("expression compiler not implemented".into()))
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Evaluate against one document.
    pub fn eval(&self, ctx: &dyn EvalContext) -> Result<Value> {
        let _ = ctx;
        Err(KausError::Expr("expression evaluation not implemented".into()))
    }

    /// Evaluate and coerce to a score. Null and non-numeric results become 0.0.
    pub fn eval_score(&self, ctx: &dyn EvalContext) -> f64 {
        self.eval(ctx).ok().and_then(|v| v.as_f64()).unwrap_or(0.0)
    }

    /// Evaluate for a filter. Null, false, 0 and empty are false; everything else true.
    pub fn eval_bool(&self, ctx: &dyn EvalContext) -> bool {
        match self.eval(ctx) {
            Ok(Value::Null) | Err(_) => false,
            Ok(Value::Bool(b)) => b,
            Ok(Value::Arr(a)) => !a.is_empty(),
            Ok(v) => v.as_f64().map(|f| f != 0.0).unwrap_or(true),
        }
    }
}
