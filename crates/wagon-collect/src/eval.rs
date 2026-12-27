//! The [`EvalContext`] collectors hand to compiled expressions.

use crate::fields::{self, FieldMap, SegmentFastFields};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use wagon_core::store::{CounterView, EvalContext};
use wagon_core::{IndexSchema, Result, Value};

/// Everything an expression can see that does not depend on the segment.
///
/// Built once per request and shared by `Arc` across segment threads, so it must
/// stay immutable. In particular the counter view is **one snapshot per request**:
/// taking a snapshot shallow-copies the counter store's shard maps, which is free
/// when nothing has been written since the last one and not free under a write
/// stream, so taking one per segment or per document would be a real cost for no
/// gain — and it would also let different segments of one response see different
/// counter values.
pub struct EvalEnv {
    pub params: BTreeMap<String, Value>,
    /// Point-in-time counter view. `None` leaves `counter(...)` evaluating to null,
    /// which is what an index without counters should do.
    pub counters: Option<Arc<dyn CounterView>>,
    /// Epoch milliseconds, fixed for the whole request so every document in one
    /// response is scored against the same instant (SPEC: `now()`).
    pub now_ms: i64,
    pub fields: Arc<FieldMap>,
    pub schema: Arc<IndexSchema>,
}

impl std::fmt::Debug for EvalEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalEnv")
            .field("params", &self.params)
            .field("counters", &self.counters.is_some())
            .field("now_ms", &self.now_ms)
            .field("index", &self.schema.name)
            .finish_non_exhaustive()
    }
}

impl EvalEnv {
    /// No parameters, no counters: for requests that never evaluate an expression.
    pub fn new(fields: Arc<FieldMap>, schema: Arc<IndexSchema>, now_ms: i64) -> Self {
        EvalEnv {
            params: BTreeMap::new(),
            counters: None,
            now_ms,
            fields,
            schema,
        }
    }

    /// The fast slot for a field, or an error naming what the caller must declare.
    pub fn fast_slot(&self, name: &str) -> Result<usize> {
        fields::fast_slot(&self.fields, &self.schema, name)
    }

    /// The fast slot of the id field. `wagon-index` always makes the id fast, so this
    /// never fails on a real index.
    pub fn id_slot(&self) -> usize {
        self.fields.fast_slot(self.fields.id_name()).unwrap_or(0)
    }
}

/// A per-segment [`EvalContext`].
///
/// Slots are resolved on first use and cached, because a compiled `Expr` does not
/// report which fields it touches. One `SegmentEval` lives for the whole segment, so
/// each field is resolved at most once per segment rather than once per document.
pub struct SegmentEval {
    env: Arc<EvalEnv>,
    ff: Arc<SegmentFastFields>,
    slots: RefCell<HashMap<String, Option<usize>>>,
    id_slot: usize,
    doc: Cell<u32>,
    score: Cell<f32>,
    cached_id: RefCell<Option<(u32, String)>>,
}

impl SegmentEval {
    pub fn new(env: Arc<EvalEnv>, ff: Arc<SegmentFastFields>) -> Self {
        let id_slot = env.id_slot();
        SegmentEval {
            env,
            ff,
            slots: RefCell::new(HashMap::new()),
            id_slot,
            doc: Cell::new(0),
            score: Cell::new(0.0),
            cached_id: RefCell::new(None),
        }
    }

    /// Point the context at one document before evaluating.
    #[inline]
    pub fn position(&self, doc: u32, score: f32) {
        self.doc.set(doc);
        self.score.set(score);
    }

    /// The score of the document [`SegmentEval::position`] was last called
    /// with. `top_hits` orders a bucket by it, and reading it here is what
    /// keeps the aggregation collect path free of a score parameter it would
    /// otherwise have to thread through every aggregation that ignores it.
    pub fn score(&self) -> f32 {
        self.score.get()
    }

    pub fn env(&self) -> &EvalEnv {
        &self.env
    }

    pub fn fast_fields(&self) -> &SegmentFastFields {
        &self.ff
    }

    /// The Wagon document id of `doc`.
    ///
    /// Collectors call this for every candidate that might make the cut — it is the
    /// final sort tie-break as well as the value `Hit::id` returns — so the result
    /// is memoised for the document the context is currently positioned on.
    /// The document id's **segment-local** term ordinal.
    ///
    /// The id is a keyword fast field, so its column is dictionary-encoded and the
    /// dictionary is sorted: inside one segment, ordinal order is exactly id order.
    /// That makes the ordinal a stand-in for the id in the one place the id is
    /// needed during collection — the final tie-break — at the cost of a columnar
    /// read instead of an sstable lookup, a possible ZSTD block decompression and a
    /// `String` allocation.
    ///
    /// `None` is a document with no id in this column, which sorts before every
    /// Resolve many documents' ids in one pass over the id dictionary.
    ///
    /// Same contract as [`SegmentFastFields::resolve_term_ords`]: `batch` is
    /// `(ordinal, index)`, ids land in `out[index]`, and false means the caller should
    /// fall back to [`SegmentEval::doc_id`] per document.
    pub fn resolve_doc_ids(&self, batch: &mut [(u64, usize)], out: &mut [String]) -> bool {
        self.ff.resolve_term_ords(self.id_slot, batch, out)
    }

    /// real id, matching how [`SegmentEval::doc_id`] yields an empty string.
    pub fn doc_id_ord(&self, doc: u32) -> Option<u64> {
        self.ff.term_ord(self.id_slot, doc)
    }

    pub fn doc_id(&self, doc: u32) -> String {
        let mut cache = self.cached_id.borrow_mut();
        if let Some((cached_doc, id)) = cache.as_ref() {
            if *cached_doc == doc {
                return id.clone();
            }
        }
        let mut buf = String::new();
        if !self.ff.str_into(self.id_slot, doc, &mut buf) {
            buf.clear();
        }
        *cache = Some((doc, buf.clone()));
        buf
    }
}

impl EvalContext for SegmentEval {
    fn field(&self, name: &str) -> Value {
        let slot = {
            let mut slots = self.slots.borrow_mut();
            *slots
                .entry(name.to_string())
                .or_insert_with(|| self.env.fields.fast_slot(name))
        };
        match slot {
            Some(slot) => fields::value_of(&self.ff, slot, self.doc.get()),
            // A field that is not fast is invisible to an expression. `wagon-expr`
            // compiles against the schema and rejects those, so reaching here means
            // a name nothing declared: null, not an error, matching how a missing
            // field behaves everywhere else.
            None => Value::Null,
        }
    }

    fn counter(&self, name: &str) -> Value {
        match &self.env.counters {
            Some(view) => view.get(&self.doc_id(self.doc.get()), name),
            None => Value::Null,
        }
    }

    fn param(&self, name: &str) -> Value {
        self.env.params.get(name).cloned().unwrap_or(Value::Null)
    }

    fn score(&self) -> f64 {
        self.score.get() as f64
    }

    fn now_ms(&self) -> i64 {
        self.env.now_ms
    }
}

/// Produces a number for one document.
///
/// `wagon-expr`'s [`Expr`](wagon_expr::Expr) is the production implementation; the
/// trait exists so this crate's sort machinery can be exercised without a working
/// expression compiler, and so an embedder can plug in a ranker that is not an
/// expression. `None` means "this document has no value for the key", which the
/// sort treats exactly like a missing fast field.
pub trait DocScorer: Send + Sync {
    fn score(&self, ctx: &dyn EvalContext) -> Option<f64>;
    /// Source text, for error messages and `_explain`.
    fn source(&self) -> &str {
        "<scorer>"
    }
}

impl DocScorer for wagon_expr::Expr {
    fn score(&self, ctx: &dyn EvalContext) -> Option<f64> {
        match self.eval(ctx) {
            Ok(Value::Null) | Err(_) => None,
            Ok(v) => v.as_f64(),
        }
    }

    fn source(&self) -> &str {
        wagon_expr::Expr::source(self)
    }
}
