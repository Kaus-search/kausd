//! Per-document predicates, for the `filter` aggregation.
//!
//! A `filter` aggregation runs its sub-aggregations over the subset of the hit set
//! that matches a second query. Two ways to answer "does this document match?" are
//! supported, both behind [`PredicateFactory`]:
//!
//! * [`FastFieldPredicate`] evaluates the query AST directly against columnar fast
//!   fields. It needs no analyzer and no inverted-index lookup, which makes it the
//!   natural fit for a filter nested inside a per-document aggregation loop, and it
//!   covers the structural and term-level query shapes a filter aggregation almost
//!   always uses.
//! * [`TantivyQueryPredicate`] wraps an already-compiled Tantivy query and
//!   materialises its matching documents into a bitmap once per segment. This is the
//!   seam for `wagon-query`: anything with a text analyzer behind it (`match`,
//!   `phrase`, `fuzzy`, …) is compiled there and passed in here.

use crate::eval::{EvalEnv, SegmentEval};
use crate::fields::{self, AggKey, SegmentFastFields};
use std::cmp::Ordering;
use std::sync::Arc;
use tantivy::query::{EnableScoring, Query as TQuery};
use tantivy::{DocSet, SegmentReader, TERMINATED};
use wagon_core::query::Query as KQuery;
use wagon_core::{Result, Value, WagonError};

/// Decides, for one segment, whether a document matches.
pub trait DocPredicate: Send {
    fn matches(&self, doc: u32, eval: &SegmentEval) -> bool;
}

/// Builds a [`DocPredicate`] per segment. Shared across segment threads.
pub trait PredicateFactory: Send + Sync {
    fn for_segment(
        &self,
        reader: &SegmentReader,
        ff: &Arc<SegmentFastFields>,
    ) -> Result<Box<dyn DocPredicate>>;
}

// ---------------------------------------------------------------- fast fields

#[derive(Debug, Clone)]
enum Node {
    All,
    None,
    /// Matches when any value of the slot equals one of `keys`.
    AnyOf {
        slot: usize,
        keys: Vec<AggKey>,
    },
    Range {
        slot: usize,
        /// `(bound, inclusive)`
        lower: Option<(AggKey, bool)>,
        upper: Option<(AggKey, bool)>,
    },
    Exists {
        slot: usize,
    },
    /// Every child must match.
    Conj(Vec<Node>),
    /// At least `min` children must match.
    Disj(Vec<Node>, usize),
    Not(Box<Node>),
    Script(usize),
}

/// A query AST compiled into a predicate over fast fields.
#[derive(Clone)]
pub struct FastFieldPredicate {
    root: Node,
    scripts: Vec<Arc<wagon_expr::Expr>>,
}

struct Builder<'a> {
    env: &'a EvalEnv,
    scripts: Vec<Arc<wagon_expr::Expr>>,
}

impl Builder<'_> {
    fn key(field: &str, v: &Value) -> Result<AggKey> {
        AggKey::from_value(v).ok_or_else(|| {
            WagonError::BadRequest(format!(
                "filter aggregation on `{field}`: {v:?} is not a value a fast field can hold"
            ))
        })
    }

    fn build(&mut self, q: &KQuery) -> Result<Node> {
        Ok(match q {
            KQuery::MatchAll => Node::All,
            KQuery::MatchNone => Node::None,
            // `case_insensitive` is refused rather than ignored: this
            // compiles to a lookup in a fast column, which holds the value
            // as written and has no folded twin to consult. Answering
            // case-sensitively would be the silent wrong answer this flag
            // was added to stop.
            KQuery::Term {
                field,
                value,
                case_insensitive,
            } => {
                if *case_insensitive {
                    return Err(WagonError::BadRequest(format!(
                        "filter aggregation on `{field}`: term with case_insensitive                          reads the fast column, which holds the value as written                          and has no folded form"
                    )));
                }
                Node::AnyOf {
                    slot: self.env.fast_slot(field)?,
                    keys: vec![Self::key(field, value)?],
                }
            }
            KQuery::Terms { field, values } => {
                let slot = self.env.fast_slot(field)?;
                let mut keys = Vec::with_capacity(values.len());
                for v in values {
                    keys.push(Self::key(field, v)?);
                }
                Node::AnyOf { slot, keys }
            }
            KQuery::Range {
                field,
                gte,
                gt,
                lte,
                lt,
            } => {
                let slot = self.env.fast_slot(field)?;
                let lower = match (gte, gt) {
                    (Some(v), _) => Some((Self::key(field, v)?, true)),
                    (None, Some(v)) => Some((Self::key(field, v)?, false)),
                    (None, None) => None,
                };
                let upper = match (lte, lt) {
                    (Some(v), _) => Some((Self::key(field, v)?, true)),
                    (None, Some(v)) => Some((Self::key(field, v)?, false)),
                    (None, None) => None,
                };
                Node::Range { slot, lower, upper }
            }
            KQuery::Exists { field } => Node::Exists {
                slot: self.env.fast_slot(field)?,
            },
            KQuery::Bool {
                must,
                should,
                filter,
                must_not,
                minimum_should_match,
            } => {
                let mut required: Vec<Node> = Vec::new();
                for q in must.iter().chain(filter.iter()) {
                    required.push(self.build(q)?);
                }
                for q in must_not {
                    let inner = self.build(q)?;
                    required.push(Node::Not(Box::new(inner)));
                }
                if !should.is_empty() {
                    let mut alts = Vec::with_capacity(should.len());
                    for q in should {
                        alts.push(self.build(q)?);
                    }
                    // Matching the family convention: `should` is optional once a
                    // `must` or `filter` clause is present, and required otherwise.
                    let default_min = usize::from(must.is_empty() && filter.is_empty());
                    let min = minimum_should_match
                        .map(|m| {
                            if m < 0 {
                                alts.len().saturating_sub(m.unsigned_abs() as usize)
                            } else {
                                m as usize
                            }
                        })
                        .unwrap_or(default_min)
                        .min(alts.len());
                    required.push(Node::Disj(alts, min));
                }
                if required.is_empty() {
                    Node::All
                } else {
                    Node::Conj(required)
                }
            }
            KQuery::ConstScore { query, .. }
            | KQuery::Boost { query, .. }
            | KQuery::ScriptScore { query, .. } => self.build(query)?,
            KQuery::ScriptFilter { query, expr } => {
                let inner = self.build(query)?;
                self.scripts
                    .push(Arc::new(wagon_expr::Expr::compile(expr)?));
                Node::Conj(vec![inner, Node::Script(self.scripts.len() - 1)])
            }
            other => {
                return Err(WagonError::BadRequest(format!(
                    "filter aggregation cannot evaluate {} over fast fields alone; compile it \
                     with wagon-query and pass it as a TantivyQueryPredicate",
                    variant_name(other)
                )))
            }
        })
    }
}

fn variant_name(q: &KQuery) -> &'static str {
    match q {
        KQuery::Match { .. } => "`match`",
        KQuery::MultiMatch { .. } => "`multi_match`",
        KQuery::Phrase { .. } => "`phrase`",
        KQuery::PhrasePrefix { .. } => "`phrase_prefix`",
        KQuery::Prefix { .. } => "`prefix`",
        KQuery::Fuzzy { .. } => "`fuzzy`",
        KQuery::Regexp { .. } => "`regexp`",
        KQuery::Wildcard { .. } => "`wildcard`",
        _ => "this query",
    }
}

impl FastFieldPredicate {
    /// Compile `query` into a fast-field predicate. Field slots are resolved here,
    /// once per request.
    pub fn compile(query: &KQuery, env: &EvalEnv) -> Result<Self> {
        let mut builder = Builder {
            env,
            scripts: Vec::new(),
        };
        let root = builder.build(query)?;
        Ok(FastFieldPredicate {
            root,
            scripts: builder.scripts,
        })
    }

    fn eval(&self, node: &Node, doc: u32, ff: &SegmentFastFields, eval: &SegmentEval) -> bool {
        match node {
            Node::All => true,
            Node::None => false,
            Node::AnyOf { slot, keys } => {
                if keys.is_empty() {
                    return false;
                }
                let mut hit = false;
                fields::for_each_key(ff, *slot, doc, &mut |k| {
                    hit |= keys.contains(&k);
                });
                hit
            }
            Node::Range { slot, lower, upper } => {
                let mut hit = false;
                fields::for_each_key(ff, *slot, doc, &mut |k| {
                    let ok_low = match lower {
                        None => true,
                        Some((b, true)) => k.cmp(b) != Ordering::Less,
                        Some((b, false)) => k.cmp(b) == Ordering::Greater,
                    };
                    let ok_high = match upper {
                        None => true,
                        Some((b, true)) => k.cmp(b) != Ordering::Greater,
                        Some((b, false)) => k.cmp(b) == Ordering::Less,
                    };
                    hit |= ok_low && ok_high;
                });
                hit
            }
            Node::Exists { slot } => {
                let mut any = false;
                fields::for_each_key(ff, *slot, doc, &mut |_| any = true);
                any
            }
            Node::Conj(children) => children.iter().all(|c| self.eval(c, doc, ff, eval)),
            Node::Disj(children, min) => {
                children
                    .iter()
                    .filter(|c| self.eval(c, doc, ff, eval))
                    .count()
                    >= *min
            }
            Node::Not(inner) => !self.eval(inner, doc, ff, eval),
            Node::Script(i) => {
                eval.position(doc, 0.0);
                self.scripts[*i].eval_bool(eval)
            }
        }
    }
}

impl PredicateFactory for FastFieldPredicate {
    fn for_segment(
        &self,
        _reader: &SegmentReader,
        ff: &Arc<SegmentFastFields>,
    ) -> Result<Box<dyn DocPredicate>> {
        Ok(Box::new(SegmentFastFieldPredicate {
            plan: self.clone(),
            ff: ff.clone(),
        }))
    }
}

struct SegmentFastFieldPredicate {
    plan: FastFieldPredicate,
    ff: Arc<SegmentFastFields>,
}

impl DocPredicate for SegmentFastFieldPredicate {
    fn matches(&self, doc: u32, eval: &SegmentEval) -> bool {
        self.plan.eval(&self.plan.root, doc, &self.ff, eval)
    }
}

// ------------------------------------------------------- compiled tantivy query

/// Wraps a compiled Tantivy query. The segment's matching documents are collected
/// into a bitmap once, when the segment opens, so the per-document test is a bit
/// lookup rather than a second postings walk interleaved with the first.
pub struct TantivyQueryPredicate {
    query: Arc<dyn TQuery>,
}

impl TantivyQueryPredicate {
    pub fn new(query: Arc<dyn TQuery>) -> Self {
        TantivyQueryPredicate { query }
    }
}

impl PredicateFactory for TantivyQueryPredicate {
    fn for_segment(
        &self,
        reader: &SegmentReader,
        _ff: &Arc<SegmentFastFields>,
    ) -> Result<Box<dyn DocPredicate>> {
        let weight = self
            .query
            .weight(EnableScoring::disabled_from_schema(reader.schema()))
            .map_err(|e| WagonError::Query(e.to_string()))?;
        let mut scorer = weight
            .scorer(reader, 1.0)
            .map_err(|e| WagonError::Query(e.to_string()))?;
        let mut bits = vec![0u64; (reader.max_doc() as usize).div_ceil(64).max(1)];
        let mut doc = scorer.doc();
        while doc != TERMINATED {
            bits[doc as usize / 64] |= 1 << (doc % 64);
            doc = scorer.advance();
        }
        Ok(Box::new(BitmapPredicate { bits }))
    }
}

struct BitmapPredicate {
    bits: Vec<u64>,
}

impl DocPredicate for BitmapPredicate {
    fn matches(&self, doc: u32, _eval: &SegmentEval) -> bool {
        self.bits
            .get(doc as usize / 64)
            .map(|w| w & (1 << (doc % 64)) != 0)
            .unwrap_or(false)
    }
}
