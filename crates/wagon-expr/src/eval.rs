//! The evaluator: a tight recursive walk over the compiled AST.
//!
//! Why an AST walk and not a tree of boxed closures? A closure tree in Rust is a
//! tree of `Box<dyn Fn>`: the same pointer chase as an AST walk, but with an
//! indirect call the branch predictor cannot specialise, no ability to inspect or
//! constant fold the program after building it, and `Debug` output that says
//! nothing. The walk below matches on a small, flat enum whose hot arms
//! (literals, accessors, arithmetic) are leaf calls — the dispatch is a jump
//! table over ~16 variants, which predicts well because every document in a
//! query takes the same path through the same tree.
//!
//! Values are returned as `Cow<'_, Value>`: a literal (including a literal string
//! or array, which the parser folds) is *borrowed* straight out of the AST, so a
//! comparison against a constant costs no allocation per document.

use crate::ops::{self, truthy};
use crate::{funcs, Node};
use std::borrow::Cow;
use wagon_core::store::EvalContext;
use wagon_core::{Result, Value};

pub(crate) fn eval_node<'a>(n: &'a Node, ctx: &dyn EvalContext) -> Result<Cow<'a, Value>> {
    Ok(match n {
        Node::Lit(v) => Cow::Borrowed(v),
        Node::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                out.push(eval_node(it, ctx)?.into_owned());
            }
            Cow::Owned(Value::Arr(out))
        }
        Node::Neg(inner) => {
            let v = eval_node(inner, ctx)?;
            Cow::Owned(ops::negate(&v)?)
        }
        Node::Not(inner) => {
            let v = eval_node(inner, ctx)?;
            Cow::Owned(Value::Bool(!truthy(&v)))
        }
        Node::Binary { op, lhs, rhs } => {
            let a = eval_node(lhs, ctx)?;
            let b = eval_node(rhs, ctx)?;
            Cow::Owned(ops::binary(*op, &a, &b)?)
        }
        Node::And(lhs, rhs) => {
            let a = eval_node(lhs, ctx)?;
            if truthy(&a) {
                let b = eval_node(rhs, ctx)?;
                Cow::Owned(Value::Bool(truthy(&b)))
            } else {
                Cow::Owned(Value::Bool(false))
            }
        }
        Node::Or(lhs, rhs) => {
            let a = eval_node(lhs, ctx)?;
            if truthy(&a) {
                Cow::Owned(Value::Bool(true))
            } else {
                let b = eval_node(rhs, ctx)?;
                Cow::Owned(Value::Bool(truthy(&b)))
            }
        }
        Node::Ternary {
            cond,
            then,
            otherwise,
        } => {
            let c = eval_node(cond, ctx)?;
            if truthy(&c) {
                eval_node(then, ctx)?
            } else {
                eval_node(otherwise, ctx)?
            }
        }
        Node::Field(name) => Cow::Owned(ctx.field(name)),
        Node::Counter(name) => Cow::Owned(ctx.counter(name)),
        Node::Param(name) => Cow::Owned(ctx.param(name)),
        Node::Ident(name) => {
            // Unresolved bare identifier: field, then counter, then param.
            // `Expr::compile_with` collapses this to a single accessor when the
            // caller knows the names up front.
            let v = ctx.field(name);
            if !v.is_null() {
                return Ok(Cow::Owned(v));
            }
            let v = ctx.counter(name);
            if !v.is_null() {
                return Ok(Cow::Owned(v));
            }
            Cow::Owned(ctx.param(name))
        }
        Node::Score => Cow::Owned(Value::F64(ctx.score())),
        Node::Call { func, args } => funcs::call(*func, args, ctx)?,
    })
}
