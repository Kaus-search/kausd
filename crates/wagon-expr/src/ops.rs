//! Value-level semantics: arithmetic, comparison and truthiness.
//!
//! Everything here is pure and context-free, which is what lets the parser constant
//! fold literal subtrees with exactly the same code the evaluator runs.

use std::cmp::Ordering;
use wagon_core::{Result, Value, WagonError};

/// Binary operators the evaluator understands. `&&`/`||` are not here: they
/// short-circuit and so live in the AST as their own nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl BinOp {
    pub(crate) fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
        }
    }

    fn is_arith(self) -> bool {
        matches!(
            self,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem
        )
    }
}

/// Internal numeric view: integers stay integers until something forces a float.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Num {
    I(i64),
    F(f64),
}

impl Num {
    pub(crate) fn as_f64(self) -> f64 {
        match self {
            Num::I(i) => i as f64,
            Num::F(f) => f,
        }
    }

    pub(crate) fn into_value(self) -> Value {
        match self {
            Num::I(i) => Value::I64(i),
            Num::F(f) => finite_or_null(f),
        }
    }
}

/// A float result only escapes if it is finite. NaN and the infinities become
/// `null`, so a bad input can never poison a sort order or serialise as `null`
/// by accident further downstream.
pub(crate) fn finite_or_null(f: f64) -> Value {
    if f.is_finite() {
        Value::F64(f)
    } else {
        Value::Null
    }
}

/// Numeric view of a value for arithmetic. `Bool` is deliberately *not* numeric
/// here: `true + 1` is a mistake worth reporting, even though `Value::as_f64`
/// would happily give 1.0.
pub(crate) fn num(v: &Value) -> Option<Num> {
    match v {
        Value::I64(i) => Some(Num::I(*i)),
        Value::U64(u) => Some(i64::try_from(*u).map(Num::I).unwrap_or(Num::F(*u as f64))),
        Value::F64(f) => Some(Num::F(*f)),
        Value::Date(d) => Some(Num::I(*d)),
        _ => None,
    }
}

/// The name of a value's type, for error messages.
pub(crate) fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::I64(_) | Value::U64(_) => "integer",
        Value::F64(_) => "float",
        Value::Str(_) => "string",
        Value::Date(_) => "date",
        Value::Arr(_) => "array",
        Value::Obj(_) => "object",
    }
}

/// Truthiness in a boolean context (`&&`, `||`, `!`, ternary condition).
///
/// `null` is false. So are `false`, zero, the empty string, the empty array and
/// the empty object. Everything else is true.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::I64(i) => *i != 0,
        Value::U64(u) => *u != 0,
        Value::F64(f) => *f != 0.0 && !f.is_nan(),
        Value::Date(d) => *d != 0,
        Value::Str(s) => !s.is_empty(),
        Value::Arr(a) => !a.is_empty(),
        Value::Obj(o) => !o.is_empty(),
    }
}

/// Equality as the language defines it.
///
/// * `null == null` is **true**; `null == anything-else` is false.
/// * Numbers compare numerically across `I64`/`U64`/`F64`/`Date`.
/// * Strings, bools, arrays and objects compare structurally; a type mismatch
///   is simply false, never an error.
pub fn eq_values(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Null, _) | (_, Value::Null) => false,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Arr(x), Value::Arr(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| eq_values(p, q))
        }
        (Value::Obj(x), Value::Obj(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((kx, vx), (ky, vy))| kx == ky && eq_values(vx, vy))
        }
        _ => match (num(a), num(b)) {
            (Some(Num::I(x)), Some(Num::I(y))) => x == y,
            (Some(x), Some(y)) => x.as_f64() == y.as_f64(),
            _ => false,
        },
    }
}

/// Ordering for `< <= > >=`. `None` means "not ordered", which the operators
/// turn into `false` — notably whenever either side is null.
pub fn cmp_values(a: &Value, b: &Value) -> Option<Ordering> {
    if a.is_null() || b.is_null() {
        return None;
    }
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        _ => match (num(a), num(b)) {
            (Some(Num::I(x)), Some(Num::I(y))) => Some(x.cmp(&y)),
            (Some(x), Some(y)) => x.as_f64().partial_cmp(&y.as_f64()),
            _ => None,
        },
    }
}

/// Apply a binary operator. Pure: no context, no allocation for numeric operands.
pub fn binary(op: BinOp, a: &Value, b: &Value) -> Result<Value> {
    match op {
        BinOp::Eq => Ok(Value::Bool(eq_values(a, b))),
        BinOp::Ne => Ok(Value::Bool(!eq_values(a, b))),
        BinOp::Lt => Ok(Value::Bool(matches!(
            cmp_values(a, b),
            Some(Ordering::Less)
        ))),
        BinOp::Gt => Ok(Value::Bool(matches!(
            cmp_values(a, b),
            Some(Ordering::Greater)
        ))),
        BinOp::Le => Ok(Value::Bool(matches!(
            cmp_values(a, b),
            Some(Ordering::Less | Ordering::Equal)
        ))),
        BinOp::Ge => Ok(Value::Bool(matches!(
            cmp_values(a, b),
            Some(Ordering::Greater | Ordering::Equal)
        ))),
        _ => arith(op, a, b),
    }
}

fn arith(op: BinOp, a: &Value, b: &Value) -> Result<Value> {
    debug_assert!(op.is_arith());
    // Null propagates through every arithmetic operator.
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    let (x, y) = match (num(a), num(b)) {
        (Some(x), Some(y)) => (x, y),
        _ => {
            return Err(WagonError::Expr(format!(
                "cannot apply `{}` to {} and {}",
                op.symbol(),
                type_name(a),
                type_name(b)
            )))
        }
    };
    Ok(match (op, x, y) {
        // Integer paths use checked arithmetic and fall back to float on overflow,
        // so no input can panic in a debug build or wrap silently in release.
        (BinOp::Add, Num::I(p), Num::I(q)) => match p.checked_add(q) {
            Some(r) => Value::I64(r),
            None => finite_or_null(p as f64 + q as f64),
        },
        (BinOp::Sub, Num::I(p), Num::I(q)) => match p.checked_sub(q) {
            Some(r) => Value::I64(r),
            None => finite_or_null(p as f64 - q as f64),
        },
        (BinOp::Mul, Num::I(p), Num::I(q)) => match p.checked_mul(q) {
            Some(r) => Value::I64(r),
            None => finite_or_null(p as f64 * q as f64),
        },
        (BinOp::Rem, Num::I(p), Num::I(q)) => match p.checked_rem(q) {
            Some(r) => Value::I64(r),
            // q == 0 (or MIN % -1): null rather than a panic.
            None => Value::Null,
        },
        (BinOp::Add, p, q) => finite_or_null(p.as_f64() + q.as_f64()),
        (BinOp::Sub, p, q) => finite_or_null(p.as_f64() - q.as_f64()),
        (BinOp::Mul, p, q) => finite_or_null(p.as_f64() * q.as_f64()),
        (BinOp::Rem, p, q) => {
            let d = q.as_f64();
            if d == 0.0 {
                Value::Null
            } else {
                finite_or_null(p.as_f64() % d)
            }
        }
        // Division is always floating point, and division by zero is null:
        // infinities never escape into a score.
        (BinOp::Div, p, q) => {
            let d = q.as_f64();
            if d == 0.0 {
                Value::Null
            } else {
                finite_or_null(p.as_f64() / d)
            }
        }
        (op, _, _) => {
            return Err(WagonError::Expr(format!(
                "`{}` is not an arithmetic operator",
                op.symbol()
            )))
        }
    })
}

/// Unary `-`. Null in, null out; non-numeric is an error.
pub fn negate(v: &Value) -> Result<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    match num(v) {
        Some(Num::I(i)) => Ok(match i.checked_neg() {
            Some(r) => Value::I64(r),
            None => finite_or_null(-(i as f64)),
        }),
        Some(Num::F(f)) => Ok(finite_or_null(-f)),
        None => Err(WagonError::Expr(format!("cannot negate {}", type_name(v)))),
    }
}

/// Coerce to a float for the math and rank-feature builtins.
/// `Ok(None)` means "null in", which propagates as null.
pub(crate) fn to_f64(fname: &str, v: &Value) -> Result<Option<f64>> {
    if v.is_null() {
        return Ok(None);
    }
    match num(v) {
        Some(n) => Ok(Some(n.as_f64())),
        None => Err(WagonError::Expr(format!(
            "{fname}() expects a number, found {}",
            type_name(v)
        ))),
    }
}
