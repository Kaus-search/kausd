//! A Painless front-end for Wagon expressions.
//!
//! Painless is Elasticsearch's scripting language: a cut-down Java that scripts
//! are written in to score, filter and sort. Wagon has its own expression
//! language, `wagon-expr`, which is a single expression -- no statements, no
//! variables, no loops -- compiled once and evaluated per document.
//!
//! Real Painless scoring scripts are written as a sequence of statements:
//!
//! ```text
//! double age = (now - doc['created'].value) / 3600000.0;
//! double base = Math.sqrt(doc['likes'].value);
//! return base * Math.exp(-age / 24);
//! ```
//!
//! That is not a different language from an expression so much as a more
//! convenient spelling of one: every declaration is a name bound to a value that
//! later lines use. This compiler takes that shape and folds it back down into
//! the single expression `wagon-expr` wants, by substituting each binding into the
//! expression that returns.
//!
//! # What it refuses
//!
//! Loops, reassignment that changes meaning, object construction beyond the
//! handful of idioms below, and anything else it does not recognise are refused
//! **by name**, with the construct quoted. A scoring script that silently loses a
//! clause still returns documents, in a different order, and nobody finds out.
//! That is the failure this design exists to prevent, so the compiler is
//! deliberately strict: it either produces an expression that means the same
//! thing, or it tells you which line it could not take.
//!
//! # What it accepts
//!
//! - `def`, `double`, `float`, `long`, `int`, `String`, `boolean` declarations
//! - `return <expr>;`, and a bare trailing expression
//! - `if (c) { ... } else { ... }` where both branches return, folded to a ternary
//! - the ternary, the arithmetic and comparison operators, `&&`, `||`, `!`
//! - `doc['f'].value`, `doc['f'].size()`, `doc['f'].empty`
//! - `params.x`, `params._source.x`
//! - `_score`
//! - `Math.*` for the functions Wagon has
//! - `new Date().getTime()` and `System.currentTimeMillis()`, as `now()`

use std::collections::HashMap;
use wagon_core::{Result, WagonError};

mod lower;
mod parse;

#[cfg(test)]
mod tests;

/// Compile a Painless script into a Wagon expression.
pub fn compile_to_expr(source: &str) -> Result<String> {
    let statements = parse::parse(source)?;
    lower::lower(&statements)
}

pub(crate) fn err(msg: impl Into<String>) -> WagonError {
    WagonError::Expr(msg.into())
}

/// A binding in flight while the script is folded down.
pub(crate) type Bindings = HashMap<String, String>;
