//! Expression-driven scoring and filtering.
//!
//! `script_score` and `script_filter` wrap an inner query and run a compiled
//! `wagon-expr` expression over every document the inner query produces. The
//! expression sees the document's columnar fast fields, its counters, the
//! request's params, the inner query's BM25 score and a `now_ms` fixed for the
//! whole request.
//!
//! # Where the work happens
//!
//! Three things are resolved once and then only read:
//!
//! * The **expression** is compiled once, at query-compile time, with
//!   `Expr::compile_with` so bare identifiers bind to a field, counter or param
//!   at compile time instead of costing up to three lookups per document.
//! * **Slots** — the fast-field slot for every declared field and the counter
//!   slot for every declared counter — are resolved once per request into two
//!   small tables.
//! * **Columnar readers** are opened once per segment, in [`Weight::scorer`],
//!   through `wagon_index::SegmentFastFields`.
//!
//! Per document the work is a slot lookup, a column read and the expression's own
//! closure tree. Reads go through `SegmentFastFields`' allocation-free accessors;
//! the only allocation is a string value or a document id, and the id is resolved
//! at most once per document and only if the expression reads a counter.
//!
//! A document missing a field reads as `Value::Null`, and `wagon-expr` absorbs
//! null arithmetic into a 0.0 score (or `false` for a filter), so a sparse field
//! never errors a query.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use tantivy::index::SegmentReader;
use tantivy::query::{EnableScoring, Explanation, Query, QueryClone, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, TantivyError, TERMINATED};
use wagon_core::query::ScoreMode;
use wagon_core::schema::{FieldType, IndexSchema};
use wagon_core::store::EvalContext;
use wagon_core::Value;
use wagon_expr::Expr;
use wagon_index::{FieldMap, SegmentFastFields};

use crate::ctx::{Counters, QueryCtx};

/// What a field's fast column holds, resolved once per request.
#[derive(Debug, Clone, Copy)]
struct FieldSlot {
    slot: usize,
    multi: bool,
    numeric: NumericKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumericKind {
    I64,
    U64,
    F64,
    Bool,
    Date,
    NotNumeric,
}

impl NumericKind {
    fn wrap(self, v: f64) -> Value {
        match self {
            NumericKind::I64 => Value::I64(v as i64),
            NumericKind::U64 => Value::U64(v.max(0.0) as u64),
            NumericKind::F64 => Value::F64(v),
            NumericKind::Bool => Value::Bool(v != 0.0),
            NumericKind::Date => Value::Date(v as i64),
            NumericKind::NotNumeric => Value::F64(v),
        }
    }
}

/// The per-request facts a script query carries into every segment.
pub struct ScriptRuntime {
    fields: Arc<FieldMap>,
    /// Field name → fast-field slot. Resolved once per request.
    field_slots: HashMap<String, FieldSlot>,
    /// Counter name → counter slot, when the source supports slots. Resolved
    /// once per request.
    counter_slots: HashMap<String, usize>,
    /// Fast-field slot of the id field, for turning a segment doc id into the
    /// `DocId` the counter store is keyed by.
    id_slot: Option<usize>,
    counters: Counters,
    params: Arc<BTreeMap<String, Value>>,
    now_ms: i64,
    index_name: String,
}

impl std::fmt::Debug for ScriptRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptRuntime")
            .field("index", &self.index_name)
            .field("fast_slots", &self.field_slots.len())
            .field("counter_slots", &self.counter_slots.len())
            .field("now_ms", &self.now_ms)
            .finish()
    }
}

impl ScriptRuntime {
    /// Resolve every slot a script query could need, once.
    pub fn new(ctx: &QueryCtx) -> Arc<ScriptRuntime> {
        let mut field_slots = HashMap::new();
        for mapped in ctx.fields.fields() {
            let Some(slot) = mapped.fast_slot else {
                continue;
            };
            let numeric = match mapped.def.ftype {
                FieldType::I64 => NumericKind::I64,
                FieldType::U64 => NumericKind::U64,
                FieldType::F64 => NumericKind::F64,
                FieldType::Bool => NumericKind::Bool,
                FieldType::Date => NumericKind::Date,
                _ => NumericKind::NotNumeric,
            };
            field_slots.insert(
                mapped.name.clone(),
                FieldSlot {
                    slot,
                    multi: mapped.def.multi,
                    numeric,
                },
            );
        }
        let mut counter_slots = HashMap::new();
        for counter in &ctx.schema.counters {
            if let Some(slot) = ctx.counters.slot_of(&counter.name) {
                counter_slots.insert(counter.name.clone(), slot);
            }
        }
        let id_slot = ctx.fields.fast_slot(ctx.fields.id_name());
        Arc::new(ScriptRuntime {
            fields: ctx.fields.clone(),
            field_slots,
            counter_slots,
            id_slot,
            counters: ctx.counters.clone(),
            params: ctx.params.clone(),
            now_ms: ctx.now_ms,
            index_name: ctx.schema.name.clone(),
        })
    }

    /// The bindings an expression compiled for this index should use, so bare
    /// identifiers resolve to a single accessor at compile time.
    pub fn bindings(
        schema: &IndexSchema,
        params: &BTreeMap<String, Value>,
    ) -> wagon_expr::Bindings {
        wagon_expr::Bindings::new()
            .fields(schema.fields.iter().map(|f| f.name.clone()))
            .counters(schema.counters.iter().map(|c| c.name.clone()))
            .params(params.keys().cloned())
    }
}

/// What the expression decides.
#[derive(Debug, Clone, Copy)]
pub enum ScriptRole {
    /// The expression produces a score, combined with the inner score per
    /// [`ScoreMode`]; documents scoring below `min_score` are dropped.
    Score {
        mode: ScoreMode,
        min_score: Option<f32>,
    },
    /// The expression decides membership. Matching documents score 0, so a
    /// `script_filter` contributes nothing to ranking.
    Filter,
}

/// `script_score` / `script_filter`.
pub struct ScriptQuery {
    inner: Box<dyn Query>,
    expr: Expr,
    role: ScriptRole,
    runtime: Arc<ScriptRuntime>,
}

impl ScriptQuery {
    pub fn score(
        inner: Box<dyn Query>,
        expr: Expr,
        mode: ScoreMode,
        min_score: Option<f32>,
        runtime: Arc<ScriptRuntime>,
    ) -> ScriptQuery {
        ScriptQuery {
            inner,
            expr,
            role: ScriptRole::Score { mode, min_score },
            runtime,
        }
    }

    pub fn filter(inner: Box<dyn Query>, expr: Expr, runtime: Arc<ScriptRuntime>) -> ScriptQuery {
        ScriptQuery {
            inner,
            expr,
            role: ScriptRole::Filter,
            runtime,
        }
    }
}

impl Clone for ScriptQuery {
    fn clone(&self) -> Self {
        ScriptQuery {
            inner: self.inner.box_clone(),
            expr: self.expr.clone(),
            role: self.role,
            runtime: self.runtime.clone(),
        }
    }
}

impl std::fmt::Debug for ScriptQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptQuery")
            .field("expr", &self.expr.source())
            .field("role", &self.role)
            .field("inner", &self.inner)
            .finish()
    }
}

impl Query for ScriptQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        // The inner weight keeps whatever scoring mode the caller asked for. When
        // scoring is disabled (a `_count`, say) the inner score reaching the
        // expression is 0, so `score()` inside an expression is only meaningful
        // on the scoring path.
        //
        // Except under a `min_score`, where the score decides whether the
        // document matches at all. Reading 0 there would make the same query
        // match different documents depending on how its hits are sorted.
        let enable_scoring = match (enable_scoring, self.role) {
            (
                EnableScoring::Disabled {
                    searcher_opt: Some(searcher),
                    ..
                },
                ScriptRole::Score {
                    min_score: Some(_), ..
                },
            ) => EnableScoring::enabled_from_searcher(searcher),
            (asked, _) => asked,
        };
        let inner = self.inner.weight(enable_scoring)?;
        Ok(Box::new(ScriptWeight {
            inner,
            expr: self.expr.clone(),
            role: self.role,
            runtime: self.runtime.clone(),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a tantivy::Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

struct ScriptWeight {
    inner: Box<dyn Weight>,
    expr: Expr,
    role: ScriptRole,
    runtime: Arc<ScriptRuntime>,
}

impl ScriptWeight {
    fn segment(&self, reader: &SegmentReader) -> tantivy::Result<SegmentEval> {
        let fast = SegmentFastFields::open(&self.runtime.fields, reader)
            .map_err(|e| TantivyError::InvalidArgument(e.to_string()))?;
        Ok(SegmentEval {
            fast,
            runtime: self.runtime.clone(),
        })
    }
}

impl Weight for ScriptWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        // Once per segment, not once per document.
        let segment = self.segment(reader)?;
        // The boost is on what the expression makes of the inner score. Handed
        // to the inner query it would be lost wherever that score is replaced.
        let inner = self.inner.scorer(reader, 1.0)?;
        Ok(Box::new(ScriptScorer::new(
            inner,
            segment,
            self.expr.clone(),
            self.role,
            boost,
        )))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let inner = self.inner.explain(reader, doc)?;
        let segment = self.segment(reader)?;
        let eval = DocEval::new(&segment, doc, inner.value() as f64);
        let mut explanation = match self.role {
            ScriptRole::Score { mode, min_score } => {
                let produced = self.expr.eval_score(&eval);
                let combined = combine(mode, inner.value() as f64, produced) as Score;
                if min_score.is_some_and(|min| combined < min) {
                    return Err(TantivyError::InvalidArgument(format!(
                        "Document #{doc} scores {combined}, below min_score"
                    )));
                }
                let mut e = Explanation::new_with_string(
                    format!("script_score({}) mode={mode:?}", self.expr.source()),
                    combined,
                );
                e.add_const("expression", produced as Score);
                e
            }
            ScriptRole::Filter => {
                if !self.expr.eval_bool(&eval) {
                    return Err(TantivyError::InvalidArgument(format!(
                        "Document #{doc} is excluded by the script filter"
                    )));
                }
                Explanation::new_with_string(
                    format!(
                        "script_filter({}) (no score contribution)",
                        self.expr.source()
                    ),
                    0.0,
                )
            }
        };
        explanation.add_detail(inner);
        Ok(explanation)
    }
}

/// Combine the inner query's score with the expression's result.
pub(crate) fn combine(mode: ScoreMode, inner: f64, produced: f64) -> f64 {
    match mode {
        ScoreMode::Replace => produced,
        ScoreMode::Multiply => inner * produced,
        ScoreMode::Sum => inner + produced,
        ScoreMode::Min => inner.min(produced),
        ScoreMode::Max => inner.max(produced),
    }
}

/// One segment's columnar readers plus the per-request slot tables.
struct SegmentEval {
    fast: SegmentFastFields,
    runtime: Arc<ScriptRuntime>,
}

impl SegmentEval {
    fn field_value(&self, name: &str, doc: DocId) -> Value {
        let Some(info) = self.runtime.field_slots.get(name) else {
            // Not declared fast: an expression cannot see it. `wagon-expr` turns
            // null arithmetic into a 0.0 score rather than an error.
            return Value::Null;
        };
        if info.multi && info.numeric != NumericKind::NotNumeric {
            let mut out = Vec::new();
            self.fast
                .for_each_f64(info.slot, doc, |v| out.push(info.numeric.wrap(v)));
            // A field *may* hold several values and still hold one. Handing back
            // a one-element array would make `field("price") * 2` arithmetic on
            // an array, which is an error, which the scoring helpers turn into a
            // score of zero -- so every document would rank the same and nothing
            // would say the field was the reason. Translated Elasticsearch
            // mappings make this the common case, because a mapping never says a
            // field is single-valued.
            if out.len() == 1 {
                return out.remove(0);
            }
            return Value::Arr(out);
        }
        self.fast.value(info.slot, doc)
    }

    fn doc_id(&self, doc: DocId) -> Option<String> {
        let slot = self.runtime.id_slot?;
        let mut buf = String::new();
        if self.fast.str_into(slot, doc, &mut buf) {
            Some(buf)
        } else {
            None
        }
    }
}

/// The view of one document handed to the expression. Created per document on the
/// stack; it borrows the segment's already-open readers.
struct DocEval<'a> {
    segment: &'a SegmentEval,
    doc: DocId,
    score: f64,
    /// The Wagon id, resolved at most once per document and only if the
    /// expression actually reads a counter.
    id: OnceCell<Option<String>>,
}

impl<'a> DocEval<'a> {
    fn new(segment: &'a SegmentEval, doc: DocId, score: f64) -> DocEval<'a> {
        DocEval {
            segment,
            doc,
            score,
            id: OnceCell::new(),
        }
    }
}

impl EvalContext for DocEval<'_> {
    fn field(&self, name: &str) -> Value {
        self.segment.field_value(name, self.doc)
    }

    fn counter(&self, name: &str) -> Value {
        let id = self.id.get_or_init(|| self.segment.doc_id(self.doc));
        let Some(id) = id else { return Value::Null };
        let runtime = &self.segment.runtime;
        match runtime.counter_slots.get(name) {
            Some(slot) => runtime.counters.get_slot(id, *slot),
            None => runtime.counters.get(id, name),
        }
    }

    fn param(&self, name: &str) -> Value {
        self.segment
            .runtime
            .params
            .get(name)
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn score(&self) -> f64 {
        self.score
    }

    fn now_ms(&self) -> i64 {
        self.segment.runtime.now_ms
    }
}

struct ScriptScorer {
    inner: Box<dyn Scorer>,
    segment: SegmentEval,
    expr: Expr,
    role: ScriptRole,
    boost: Score,
    current: Score,
}

impl ScriptScorer {
    fn new(
        inner: Box<dyn Scorer>,
        segment: SegmentEval,
        expr: Expr,
        role: ScriptRole,
        boost: Score,
    ) -> ScriptScorer {
        let mut scorer = ScriptScorer {
            inner,
            segment,
            expr,
            role,
            boost,
            current: 0.0,
        };
        scorer.settle();
        scorer
    }

    /// Evaluate the expression for the document the inner scorer is parked on.
    /// `None` means the document is rejected (filtered out, or below min_score).
    fn evaluate(&mut self) -> Option<Score> {
        let inner_score = self.inner.score() as f64;
        let doc = self.inner.doc();
        let eval = DocEval::new(&self.segment, doc, inner_score);
        match self.role {
            ScriptRole::Score { mode, min_score } => {
                let combined = combine(mode, inner_score, self.expr.eval_score(&eval)) as Score;
                match min_score {
                    Some(min) if combined < min => None,
                    _ => Some(combined),
                }
            }
            ScriptRole::Filter => self.expr.eval_bool(&eval).then_some(0.0),
        }
    }

    /// Move forward from the inner scorer's current position to the first
    /// document the expression accepts.
    fn settle(&mut self) -> DocId {
        loop {
            if self.inner.doc() == TERMINATED {
                self.current = 0.0;
                return TERMINATED;
            }
            if let Some(score) = self.evaluate() {
                self.current = score;
                return self.inner.doc();
            }
            self.inner.advance();
        }
    }
}

impl DocSet for ScriptScorer {
    fn advance(&mut self) -> DocId {
        if self.inner.advance() == TERMINATED {
            self.current = 0.0;
            return TERMINATED;
        }
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        let doc = self.inner.doc();
        if doc >= target {
            return doc;
        }
        if self.inner.seek(target) == TERMINATED {
            self.current = 0.0;
            return TERMINATED;
        }
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.inner.doc()
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

impl Scorer for ScriptScorer {
    fn score(&mut self) -> Score {
        self.current * self.boost
    }
}
