//! Precedence-climbing (Pratt) parser over the hand-written lexer.
//!
//! Three things happen here besides parsing:
//!
//! 1. **Arity and shape checking.** Every built-in's argument count is checked,
//!    and `field`/`counter`/`param` are required to take a string *literal*, so
//!    the name is known before the first document is scored.
//! 2. **Constant folding.** Any subtree made only of literals and pure functions
//!    is evaluated once, here, using the very same code the evaluator runs. That
//!    turns `[1, 2, 3]` and `"a"` into borrowable constants (no per-document
//!    allocation) and surfaces type errors like `1 + "a"` at compile time.
//! 3. **Depth capping.** Recursion is bounded by [`MAX_DEPTH`], so deeply nested
//!    input returns an error instead of blowing the stack — and because the AST
//!    can then never be deeper than the cap, the evaluator's own recursion is
//!    safe without a second check.

use crate::funcs::{self, Func};
use crate::lexer::{err_at, lex, Lexed, Tok};
use crate::ops::{self, BinOp};
use crate::{Bindings, Node};
use std::borrow::Cow;
use wagon_core::{Result, Value, WagonError};

/// Maximum parser recursion depth, counted in parser levels (an expression,
/// its unary prefix and its primary are one level each, so this is roughly 50
/// levels of `(`-nesting). Chosen so the deepest legal program is still far from
/// the smallest stack a worker thread may have, while anything a human would
/// write fits comfortably.
pub const MAX_DEPTH: usize = 150;

pub(crate) fn parse(src: &str, bindings: &Bindings) -> Result<Node> {
    let lexed = lex(src)?;
    let mut p = Parser {
        src,
        lexed: &lexed,
        i: 0,
        bindings,
    };
    let node = p.expr(0, 0)?;
    match p.peek() {
        Tok::Eof => Ok(node),
        other => Err(p.err(format!(
            "unexpected {} after the end of the expression",
            other.describe()
        ))),
    }
}

struct Parser<'a> {
    src: &'a str,
    lexed: &'a Lexed,
    i: usize,
    bindings: &'a Bindings,
}

/// Binding powers. Left-associative operators use `(n, n + 1)`.
fn bin_bp(t: &Tok) -> Option<(u8, u8, BinOp)> {
    Some(match t {
        Tok::OrOr => (1, 2, BinOp::Eq),   // op unused; handled as a node
        Tok::AndAnd => (3, 4, BinOp::Eq), // ditto
        Tok::EqEq => (5, 6, BinOp::Eq),
        Tok::Ne => (5, 6, BinOp::Ne),
        Tok::Lt => (7, 8, BinOp::Lt),
        Tok::Le => (7, 8, BinOp::Le),
        Tok::Gt => (7, 8, BinOp::Gt),
        Tok::Ge => (7, 8, BinOp::Ge),
        Tok::Plus => (9, 10, BinOp::Add),
        Tok::Minus => (9, 10, BinOp::Sub),
        Tok::Star => (11, 12, BinOp::Mul),
        Tok::Slash => (11, 12, BinOp::Div),
        Tok::Percent => (11, 12, BinOp::Rem),
        _ => return None,
    })
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &'a Tok {
        &self.lexed.toks[self.i]
    }

    fn pos(&self) -> usize {
        self.lexed.spans[self.i]
    }

    fn bump(&mut self) -> &'a Tok {
        let t = &self.lexed.toks[self.i];
        if self.i + 1 < self.lexed.toks.len() {
            self.i += 1;
        }
        t
    }

    fn err(&self, msg: impl std::fmt::Display) -> WagonError {
        err_at(self.src, self.pos(), msg)
    }

    fn err_at_pos(&self, pos: usize, msg: impl std::fmt::Display) -> WagonError {
        err_at(self.src, pos, msg)
    }

    fn expect(&mut self, want: &Tok, ctx: &str) -> Result<()> {
        if self.peek() == want {
            self.bump();
            Ok(())
        } else {
            Err(self.err(format!(
                "expected {} {ctx}, found {}",
                want.describe(),
                self.peek().describe()
            )))
        }
    }

    fn depth_check(&self, depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            Err(self.err(format!(
                "expression nests too deeply (limit is {MAX_DEPTH} parser levels)"
            )))
        } else {
            Ok(())
        }
    }

    /// `expr(min_bp)` in the usual precedence-climbing sense. The ternary is the
    /// lowest-precedence form and is right-associative, so it is only taken at
    /// `min_bp == 0`.
    fn expr(&mut self, min_bp: u8, depth: usize) -> Result<Node> {
        self.depth_check(depth)?;
        let mut lhs = self.unary(depth + 1)?;
        loop {
            let t = self.peek();
            if let Some((lbp, rbp, op)) = bin_bp(t) {
                if lbp < min_bp {
                    break;
                }
                let op_pos = self.pos();
                let t = self.bump().clone();
                let rhs = self.expr(rbp, depth + 1)?;
                lhs = match t {
                    Tok::AndAnd => fold_and(lhs, rhs),
                    Tok::OrOr => fold_or(lhs, rhs),
                    _ => self.fold_binary(op, lhs, rhs, op_pos)?,
                };
                continue;
            }
            if matches!(t, Tok::Question) && min_bp == 0 {
                self.bump();
                let then = self.expr(0, depth + 1)?;
                self.expect(&Tok::Colon, "in a ternary `cond ? a : b`")?;
                let otherwise = self.expr(0, depth + 1)?;
                lhs = fold_ternary(lhs, then, otherwise);
                continue;
            }
            break;
        }
        Ok(lhs)
    }

    fn unary(&mut self, depth: usize) -> Result<Node> {
        self.depth_check(depth)?;
        match self.peek() {
            Tok::Minus => {
                let pos = self.pos();
                self.bump();
                let inner = self.unary(depth + 1)?;
                if let Node::Lit(v) = &inner {
                    return ops::negate(v)
                        .map(Node::Lit)
                        .map_err(|e| self.err_at_pos(pos, msg_of(e)));
                }
                Ok(Node::Neg(Box::new(inner)))
            }
            Tok::Bang => {
                self.bump();
                let inner = self.unary(depth + 1)?;
                if let Node::Lit(v) = &inner {
                    return Ok(Node::Lit(Value::Bool(!ops::truthy(v))));
                }
                Ok(Node::Not(Box::new(inner)))
            }
            _ => self.primary(depth + 1),
        }
    }

    fn primary(&mut self, depth: usize) -> Result<Node> {
        self.depth_check(depth)?;
        let pos = self.pos();
        match self.peek().clone() {
            Tok::Int(v) => {
                self.bump();
                Ok(Node::Lit(Value::I64(v)))
            }
            Tok::Float(v) => {
                self.bump();
                Ok(Node::Lit(Value::F64(v)))
            }
            Tok::Str(s) => {
                self.bump();
                Ok(Node::Lit(Value::Str(s)))
            }
            Tok::True => {
                self.bump();
                Ok(Node::Lit(Value::Bool(true)))
            }
            Tok::False => {
                self.bump();
                Ok(Node::Lit(Value::Bool(false)))
            }
            Tok::Null => {
                self.bump();
                Ok(Node::Lit(Value::Null))
            }
            Tok::LParen => {
                self.bump();
                let inner = self.expr(0, depth + 1)?;
                self.expect(&Tok::RParen, &format!("to close the `(` at byte {pos}"))?;
                Ok(inner)
            }
            Tok::LBracket => {
                self.bump();
                let mut items = Vec::new();
                if !matches!(self.peek(), Tok::RBracket) {
                    loop {
                        items.push(self.expr(0, depth + 1)?);
                        match self.peek() {
                            Tok::Comma => {
                                self.bump();
                            }
                            _ => break,
                        }
                    }
                }
                self.expect(&Tok::RBracket, &format!("to close the `[` at byte {pos}"))?;
                Ok(fold_array(items))
            }
            Tok::Ident(name) => {
                self.bump();
                if matches!(self.peek(), Tok::LParen) {
                    self.call(&name, pos, depth)
                } else {
                    Ok(self.bindings.resolve(&name))
                }
            }
            other => Err(self.err(format!(
                "expected an expression, found {}",
                other.describe()
            ))),
        }
    }

    /// A call: `name ( args )`. The `(` is the current token.
    fn call(&mut self, name: &str, name_pos: usize, depth: usize) -> Result<Node> {
        // Accessors take one string literal so the name is fixed at compile time.
        if matches!(name, "field" | "counter" | "param") {
            self.bump(); // (
            let lit_pos = self.pos();
            let key = match self.peek().clone() {
                Tok::Str(s) => {
                    self.bump();
                    s
                }
                other => {
                    return Err(self.err_at_pos(
                        lit_pos,
                        format!(
                            "{name}() takes one string literal, e.g. {name}(\"price\"), found {}",
                            other.describe()
                        ),
                    ))
                }
            };
            self.expect(&Tok::RParen, &format!("to close {name}("))?;
            let key: Box<str> = key.into_boxed_str();
            return Ok(match name {
                "field" => Node::Field(key),
                "counter" => Node::Counter(key),
                _ => Node::Param(key),
            });
        }
        if name == "score" {
            self.bump(); // (
            self.expect(&Tok::RParen, "to close score() — it takes no arguments")?;
            return Ok(Node::Score);
        }

        let func = Func::from_name(name)
            .ok_or_else(|| self.err_at_pos(name_pos, format!("unknown function `{name}`")))?;

        self.bump(); // (
        let mut args = Vec::new();
        if !matches!(self.peek(), Tok::RParen) {
            loop {
                args.push(self.expr(0, depth + 1)?);
                match self.peek() {
                    Tok::Comma => {
                        self.bump();
                    }
                    _ => break,
                }
            }
        }
        self.expect(&Tok::RParen, &format!("to close {name}("))?;

        func.check_arity(args.len())
            .map_err(|m| self.err_at_pos(name_pos, m))?;

        // `coalesce` is pure but lazy: fold it by hand.
        if func == Func::Coalesce && args.iter().all(is_lit) {
            let first = args
                .iter()
                .find_map(|a| match a {
                    Node::Lit(v) if !v.is_null() => Some(v.clone()),
                    _ => None,
                })
                .unwrap_or(Value::Null);
            return Ok(Node::Lit(first));
        }

        // Fold a pure, strict call over literal arguments into its result.
        if func.is_pure() && func.is_strict() && args.iter().all(is_lit) {
            let vals: Vec<Cow<'_, Value>> = args
                .iter()
                .map(|a| match a {
                    Node::Lit(v) => Cow::Borrowed(v),
                    _ => unreachable!("checked by is_lit"),
                })
                .collect();
            return match funcs::apply(func, &vals) {
                Ok(v) => Ok(Node::Lit(v.into_owned())),
                Err(e) => Err(self.err_at_pos(name_pos, msg_of(e))),
            };
        }
        Ok(Node::Call { func, args })
    }

    fn fold_binary(&self, op: BinOp, lhs: Node, rhs: Node, pos: usize) -> Result<Node> {
        if let (Node::Lit(a), Node::Lit(b)) = (&lhs, &rhs) {
            return match ops::binary(op, a, b) {
                Ok(v) => Ok(Node::Lit(v)),
                // A type error between two literals can only ever be a bug in the
                // expression: report it now, not once per document.
                Err(e) => Err(self.err_at_pos(pos, msg_of(e))),
            };
        }
        Ok(Node::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        })
    }
}

fn is_lit(n: &Node) -> bool {
    matches!(n, Node::Lit(_))
}

fn fold_array(items: Vec<Node>) -> Node {
    if items.iter().all(is_lit) {
        let vals = items
            .into_iter()
            .map(|n| match n {
                Node::Lit(v) => v,
                _ => Value::Null,
            })
            .collect();
        Node::Lit(Value::Arr(vals))
    } else {
        Node::Array(items)
    }
}

fn fold_and(lhs: Node, rhs: Node) -> Node {
    match (&lhs, &rhs) {
        (Node::Lit(a), Node::Lit(b)) => Node::Lit(Value::Bool(ops::truthy(a) && ops::truthy(b))),
        // `false && x` is false whatever x does; `true && x` is x's truthiness.
        (Node::Lit(a), _) if !ops::truthy(a) => Node::Lit(Value::Bool(false)),
        _ => Node::And(Box::new(lhs), Box::new(rhs)),
    }
}

fn fold_or(lhs: Node, rhs: Node) -> Node {
    match (&lhs, &rhs) {
        (Node::Lit(a), Node::Lit(b)) => Node::Lit(Value::Bool(ops::truthy(a) || ops::truthy(b))),
        (Node::Lit(a), _) if ops::truthy(a) => Node::Lit(Value::Bool(true)),
        _ => Node::Or(Box::new(lhs), Box::new(rhs)),
    }
}

fn fold_ternary(cond: Node, then: Node, otherwise: Node) -> Node {
    if let Node::Lit(c) = &cond {
        return if ops::truthy(c) { then } else { otherwise };
    }
    Node::Ternary {
        cond: Box::new(cond),
        then: Box::new(then),
        otherwise: Box::new(otherwise),
    }
}

/// Strip the `WagonError` wrapper so a folded error reads as one message.
fn msg_of(e: WagonError) -> String {
    match e {
        WagonError::Expr(m) => m,
        other => other.to_string(),
    }
}
