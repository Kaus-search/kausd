//! A mock [`EvalContext`] plus small helpers shared by the test binaries.

#![allow(dead_code)] // each test binary uses a different subset

use std::collections::HashMap;
use wagon_core::store::EvalContext;
use wagon_core::{Result, Value};
use wagon_expr::Expr;

#[derive(Debug, Default, Clone)]
pub struct MockCtx {
    pub fields: HashMap<String, Value>,
    pub counters: HashMap<String, Value>,
    pub params: HashMap<String, Value>,
    pub score: f64,
    pub now: i64,
}

impl MockCtx {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn field(mut self, k: &str, v: Value) -> Self {
        self.fields.insert(k.to_string(), v);
        self
    }

    pub fn counter(mut self, k: &str, v: Value) -> Self {
        self.counters.insert(k.to_string(), v);
        self
    }

    pub fn param(mut self, k: &str, v: Value) -> Self {
        self.params.insert(k.to_string(), v);
        self
    }

    pub fn score(mut self, s: f64) -> Self {
        self.score = s;
        self
    }

    pub fn now(mut self, ms: i64) -> Self {
        self.now = ms;
        self
    }
}

impl EvalContext for MockCtx {
    fn field(&self, name: &str) -> Value {
        self.fields.get(name).cloned().unwrap_or(Value::Null)
    }
    fn counter(&self, name: &str) -> Value {
        self.counters.get(name).cloned().unwrap_or(Value::Null)
    }
    fn param(&self, name: &str) -> Value {
        self.params.get(name).cloned().unwrap_or(Value::Null)
    }
    fn score(&self) -> f64 {
        self.score
    }
    fn now_ms(&self) -> i64 {
        self.now
    }
}

/// Compile and evaluate against an empty context. Panics only if the test's own
/// expression is bad, which is what we want in a test.
pub fn eval(src: &str) -> Value {
    let ctx = MockCtx::new();
    Expr::compile(src)
        .unwrap_or_else(|e| panic!("compile `{src}`: {e}"))
        .eval(&ctx)
        .unwrap_or_else(|e| panic!("eval `{src}`: {e}"))
}

/// Compile and evaluate against `ctx`.
pub fn eval_in(src: &str, ctx: &MockCtx) -> Value {
    Expr::compile(src)
        .unwrap_or_else(|e| panic!("compile `{src}`: {e}"))
        .eval(ctx)
        .unwrap_or_else(|e| panic!("eval `{src}`: {e}"))
}

/// Compile and evaluate, keeping the error.
pub fn try_eval(src: &str) -> Result<Value> {
    let ctx = MockCtx::new();
    Expr::compile(src)?.eval(&ctx)
}

/// Evaluate something that should be a float, to compare numerically.
pub fn f(src: &str) -> f64 {
    match eval(src) {
        Value::F64(v) => v,
        Value::I64(v) => v as f64,
        other => panic!("`{src}` was {other:?}, expected a number"),
    }
}

/// Evaluate something that should be a bool.
pub fn b(src: &str) -> bool {
    match eval(src) {
        Value::Bool(v) => v,
        other => panic!("`{src}` was {other:?}, expected a bool"),
    }
}

/// Assert two floats are equal to within a tight tolerance.
#[track_caller]
pub fn close(got: f64, want: f64) {
    assert!(
        (got - want).abs() < 1e-12,
        "got {got}, want {want} (diff {})",
        (got - want).abs()
    );
}
