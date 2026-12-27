//! Built-in functions: resolution and arity checking at compile time, dispatch by
//! a `Func` discriminant at run time (no name lookup, no hashing per document).

use crate::eval::eval_node;
use crate::ops::{self, finite_or_null, num, to_f64, Num};
use crate::Node;
use std::borrow::Cow;
use wagon_core::store::EvalContext;
use wagon_core::{Result, Value, WagonError};

/// Every built-in. `field`/`counter`/`param`/`score` are not here: they resolve to
/// their own AST nodes in the parser so the hot path is a direct call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Func {
    Min,
    Max,
    Abs,
    Exp,
    Ln,
    Log10,
    Sqrt,
    Pow,
    Floor,
    Ceil,
    Round,
    Size,
    Contains,
    Sum,
    Any,
    Intersects,
    Coalesce,
    Now,
    Saturation,
    LogFeature,
    Sigmoid,
    Linear,
}

/// How many arguments a built-in accepts.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Arity {
    Exact(usize),
    AtLeast(usize),
}

impl Arity {
    fn accepts(self, n: usize) -> bool {
        match self {
            Arity::Exact(k) => n == k,
            Arity::AtLeast(k) => n >= k,
        }
    }

    fn describe(self) -> String {
        match self {
            Arity::Exact(1) => "exactly 1 argument".into(),
            Arity::Exact(k) => format!("exactly {k} arguments"),
            Arity::AtLeast(k) => format!("at least {k} arguments"),
        }
    }
}

impl Func {
    pub(crate) fn from_name(name: &str) -> Option<Func> {
        Some(match name {
            "min" => Func::Min,
            "max" => Func::Max,
            "abs" => Func::Abs,
            "exp" => Func::Exp,
            "ln" => Func::Ln,
            "log10" => Func::Log10,
            "sqrt" => Func::Sqrt,
            "pow" => Func::Pow,
            "floor" => Func::Floor,
            "ceil" => Func::Ceil,
            "round" => Func::Round,
            "size" => Func::Size,
            "contains" => Func::Contains,
            "sum" => Func::Sum,
            "any" => Func::Any,
            "intersects" => Func::Intersects,
            "coalesce" => Func::Coalesce,
            "now" => Func::Now,
            "saturation" => Func::Saturation,
            "log_feature" => Func::LogFeature,
            "sigmoid" => Func::Sigmoid,
            "linear" => Func::Linear,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Func::Min => "min",
            Func::Max => "max",
            Func::Abs => "abs",
            Func::Exp => "exp",
            Func::Ln => "ln",
            Func::Log10 => "log10",
            Func::Sqrt => "sqrt",
            Func::Pow => "pow",
            Func::Floor => "floor",
            Func::Ceil => "ceil",
            Func::Round => "round",
            Func::Size => "size",
            Func::Contains => "contains",
            Func::Sum => "sum",
            Func::Any => "any",
            Func::Intersects => "intersects",
            Func::Coalesce => "coalesce",
            Func::Now => "now",
            Func::Saturation => "saturation",
            Func::LogFeature => "log_feature",
            Func::Sigmoid => "sigmoid",
            Func::Linear => "linear",
        }
    }

    pub(crate) fn arity(self) -> Arity {
        match self {
            Func::Min | Func::Max | Func::Coalesce => Arity::AtLeast(2),
            Func::Now => Arity::Exact(0),
            Func::Pow
            | Func::Saturation
            | Func::LogFeature
            | Func::Contains
            | Func::Any
            | Func::Intersects => Arity::Exact(2),
            Func::Sigmoid => Arity::Exact(3),
            _ => Arity::Exact(1),
        }
    }

    /// Pure functions may be constant folded at compile time. `now()` may not:
    /// it reads the request clock.
    pub(crate) fn is_pure(self) -> bool {
        self != Func::Now
    }

    /// Strict functions evaluate all of their arguments, so [`apply`] handles
    /// them. `coalesce` and `now` need the argument list itself.
    pub(crate) fn is_strict(self) -> bool {
        !matches!(self, Func::Coalesce | Func::Now)
    }

    /// Compile-time arity check.
    pub(crate) fn check_arity(self, n: usize) -> std::result::Result<(), String> {
        if self.arity().accepts(n) {
            Ok(())
        } else {
            Err(format!(
                "{}() takes {}, found {n}",
                self.name(),
                self.arity().describe()
            ))
        }
    }
}

/// Evaluate a call. Arguments are evaluated here (lazily for `coalesce`), so a
/// cheap short-circuit stays cheap.
pub(crate) fn call<'a>(f: Func, args: &'a [Node], ctx: &dyn EvalContext) -> Result<Cow<'a, Value>> {
    // coalesce and now() need the raw argument list.
    match f {
        Func::Coalesce => {
            for a in args {
                let v = eval_node(a, ctx)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            return Ok(Cow::Owned(Value::Null));
        }
        Func::Now => return Ok(Cow::Owned(Value::I64(ctx.now_ms()))),
        // Variadic, and reducible: fold as we go so even `max(a, b, c, d, e)`
        // never needs a Vec.
        Func::Min | Func::Max => {
            let mut best: Option<Num> = None;
            for a in args {
                let v = eval_node(a, ctx)?;
                if !min_max_step(f, &mut best, &v)? {
                    return Ok(Cow::Owned(Value::Null));
                }
            }
            return Ok(Cow::Owned(best.map(Num::into_value).unwrap_or(Value::Null)));
        }
        _ => {}
    }

    // Everything else is strict in its arguments. The arities that matter on a
    // scoring hot path (1, 2 and 3 — every math function and every rank feature)
    // evaluate into stack slots, so a call allocates nothing per document. Only
    // the variadic `min`/`max` beyond three arguments reach for a Vec.
    match args.len() {
        0 => apply(f, &[]),
        1 => {
            let a = eval_node(&args[0], ctx)?;
            apply(f, &[a])
        }
        2 => {
            let a = eval_node(&args[0], ctx)?;
            let b = eval_node(&args[1], ctx)?;
            apply(f, &[a, b])
        }
        3 => {
            let a = eval_node(&args[0], ctx)?;
            let b = eval_node(&args[1], ctx)?;
            let c = eval_node(&args[2], ctx)?;
            apply(f, &[a, b, c])
        }
        _ => {
            let mut vals: Vec<Cow<'a, Value>> = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval_node(a, ctx)?);
            }
            apply(f, &vals)
        }
    }
}

/// Apply a strict built-in to already-evaluated arguments. Split out so the
/// constant folder in the parser runs exactly the code the evaluator runs.
pub(crate) fn apply<'a>(f: Func, vals: &[Cow<'a, Value>]) -> Result<Cow<'a, Value>> {
    // Defensive: the parser checks arity at compile time, but this is pub(crate)
    // and every index below depends on it. Never index out of bounds.
    if let Err(msg) = f.check_arity(vals.len()) {
        return Err(WagonError::Expr(msg));
    }
    let name = f.name();
    let owned = |v: Value| Ok(Cow::Owned(v));
    match f {
        Func::Coalesce | Func::Now => Err(WagonError::Expr(format!(
            "{name}() is not a strict function"
        ))),

        // ---- math -------------------------------------------------------
        Func::Abs => match num(&vals[0]) {
            _ if vals[0].is_null() => owned(Value::Null),
            Some(Num::I(i)) => owned(match i.checked_abs() {
                Some(r) => Value::I64(r),
                None => finite_or_null((i as f64).abs()),
            }),
            Some(Num::F(x)) => owned(finite_or_null(x.abs())),
            None => Err(type_err(name, &vals[0])),
        },
        Func::Floor | Func::Ceil | Func::Round => match num(&vals[0]) {
            _ if vals[0].is_null() => owned(Value::Null),
            // Already an integer: rounding is the identity, and stays integral.
            Some(Num::I(i)) => owned(Value::I64(i)),
            Some(Num::F(x)) => owned(finite_or_null(match f {
                Func::Floor => x.floor(),
                Func::Ceil => x.ceil(),
                _ => x.round(),
            })),
            None => Err(type_err(name, &vals[0])),
        },
        Func::Exp | Func::Ln | Func::Log10 | Func::Sqrt | Func::Linear => {
            match to_f64(name, &vals[0])? {
                None => owned(Value::Null),
                Some(x) => owned(finite_or_null(match f {
                    Func::Exp => x.exp(),
                    Func::Ln => x.ln(),
                    Func::Log10 => x.log10(),
                    Func::Sqrt => x.sqrt(),
                    // linear(x) = x, kept as a float so rank features compose.
                    _ => x,
                })),
            }
        }
        Func::Pow => match (to_f64(name, &vals[0])?, to_f64(name, &vals[1])?) {
            (Some(x), Some(y)) => owned(finite_or_null(x.powf(y))),
            _ => owned(Value::Null),
        },
        Func::Min | Func::Max => {
            let mut best: Option<Num> = None;
            for v in vals {
                if !min_max_step(f, &mut best, v)? {
                    return owned(Value::Null); // null propagates
                }
            }
            owned(best.map(Num::into_value).unwrap_or(Value::Null))
        }

        // ---- collections ------------------------------------------------
        Func::Size => owned(Value::I64(vals[0].size() as i64)),
        Func::Contains => {
            // contains() is strict: `null` contains nothing, and comparison is
            // `Value`'s own PartialEq, so I64(1) does not equal F64(1.0).
            if vals[0].is_null() {
                owned(Value::Bool(false))
            } else {
                owned(Value::Bool(vals[0].contains(&vals[1])))
            }
        }
        Func::Any => {
            // any() uses the language's `==`, so numeric types compare across
            // widths and `any(xs, null)` finds nulls inside the array.
            if vals[0].is_null() {
                owned(Value::Bool(false))
            } else {
                owned(Value::Bool(
                    vals[0].iter_values().any(|e| ops::eq_values(e, &vals[1])),
                ))
            }
        }
        Func::Intersects => {
            // "does this document's multi-valued field share any value with
            // this list": the shape a feed ranker needs to ask when a document
            // carries many ids and a request carries the ones that matter to
            // this user. `any` answers it for a single needle; doing it for a
            // list meant a loop, which a single expression has no place for.
            //
            // Comparison is the language's `==`, matching `any`, so a field
            // holding I64 ids still matches params that arrived as F64.
            if vals[0].is_null() || vals[1].is_null() {
                owned(Value::Bool(false))
            } else {
                let found = vals[0]
                    .iter_values()
                    .any(|a| vals[1].iter_values().any(|b| ops::eq_values(a, b)));
                owned(Value::Bool(found))
            }
        }

        Func::Sum => {
            let mut acc = Num::I(0);
            for e in vals[0].iter_values() {
                if e.is_null() {
                    continue; // nulls contribute nothing to a sum
                }
                let n = num(e).ok_or_else(|| type_err(name, e))?;
                acc = match (acc, n) {
                    (Num::I(a), Num::I(b)) => match a.checked_add(b) {
                        Some(r) => Num::I(r),
                        None => Num::F(a as f64 + b as f64),
                    },
                    (a, b) => Num::F(a.as_f64() + b.as_f64()),
                };
            }
            owned(acc.into_value())
        }

        // ---- rank features ----------------------------------------------
        // Each one is total: degenerate inputs give 0.0, never NaN, inf or a panic.
        Func::Saturation => match (to_f64(name, &vals[0])?, to_f64(name, &vals[1])?) {
            (Some(x), Some(pivot)) => {
                let denom = x + pivot;
                owned(guarded(x / denom, denom))
            }
            _ => owned(Value::Null),
        },
        Func::LogFeature => match (to_f64(name, &vals[0])?, to_f64(name, &vals[1])?) {
            (Some(x), Some(scaling)) => {
                let inner = scaling + x;
                if !inner.is_finite() || inner <= 0.0 {
                    owned(Value::F64(0.0))
                } else {
                    owned(guarded(inner.ln(), 1.0))
                }
            }
            _ => owned(Value::Null),
        },
        Func::Sigmoid => match (
            to_f64(name, &vals[0])?,
            to_f64(name, &vals[1])?,
            to_f64(name, &vals[2])?,
        ) {
            (Some(x), Some(pivot), Some(e)) => {
                let xe = x.powf(e);
                let pe = pivot.powf(e);
                let denom = xe + pe;
                if !xe.is_finite() || !pe.is_finite() {
                    owned(Value::F64(0.0))
                } else {
                    owned(guarded(xe / denom, denom))
                }
            }
            _ => owned(Value::Null),
        },
    }
}

/// One step of `min`/`max`. Returns `false` when the value is null, which makes
/// the whole call null. Shared so the streaming and slice forms cannot drift.
fn min_max_step(f: Func, best: &mut Option<Num>, v: &Value) -> Result<bool> {
    if v.is_null() {
        return Ok(false);
    }
    let n = num(v).ok_or_else(|| type_err(f.name(), v))?;
    *best = Some(match *best {
        None => n,
        Some(b) => pick(f == Func::Min, b, n),
    });
    Ok(true)
}

fn pick(min: bool, a: Num, b: Num) -> Num {
    let (x, y) = (a.as_f64(), b.as_f64());
    let take_b = if min { y < x } else { y > x };
    if take_b {
        b
    } else {
        a
    }
}

/// Rank-feature guard: a zero or non-finite denominator, or a non-finite result,
/// yields 0.0 rather than NaN or infinity.
fn guarded(result: f64, denom: f64) -> Value {
    if denom == 0.0 || !denom.is_finite() || !result.is_finite() {
        Value::F64(0.0)
    } else {
        Value::F64(result)
    }
}

fn type_err(name: &str, v: &Value) -> WagonError {
    WagonError::Expr(format!(
        "{name}() expects a number, found {}",
        ops::type_name(v)
    ))
}
