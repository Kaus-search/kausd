//! Everything query compilation needs to resolve a Wagon query against one index.

use std::collections::BTreeMap;
use std::sync::Arc;

use tantivy::schema::Field;
use tantivy::tokenizer::TokenizerManager;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::store::CounterView;
use wagon_core::{DocId, Result, Value, WagonError};
use wagon_counters::CounterSnapshot;
use wagon_index::{FieldMap, MappedField, VectorGraphs};

/// Where a query reads counters from.
///
/// `wagon-core`'s [`CounterView`] is the contract, and [`Counters::View`] accepts
/// any implementation of it. [`Counters::Snapshot`] exists because the counter
/// store can resolve a counter *name* to a slot index once per request and then
/// read by slot per document; `CounterView::get` has to redo that lookup on every
/// call, and scoring calls it once per candidate document.
#[derive(Clone, Default)]
pub enum Counters {
    /// No counters: every read is `Value::Null`.
    #[default]
    None,
    /// A `wagon-counters` snapshot, read by slot.
    Snapshot(CounterSnapshot),
    /// Any other implementation of the core trait, read by name.
    View(Arc<dyn CounterView>),
}

impl std::fmt::Debug for Counters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Counters::None => f.write_str("Counters::None"),
            Counters::Snapshot(_) => f.write_str("Counters::Snapshot"),
            Counters::View(_) => f.write_str("Counters::View"),
        }
    }
}

impl Counters {
    /// Slot for a counter name, when the source supports slots. Resolve once per
    /// request, never per document.
    pub fn slot_of(&self, name: &str) -> Option<usize> {
        match self {
            Counters::Snapshot(snapshot) => snapshot.slot_of(name),
            _ => None,
        }
    }

    /// Read by slot. Only meaningful for a slot that came from
    /// [`Counters::slot_of`] on this same source.
    pub fn get_slot(&self, id: &DocId, slot: usize) -> Value {
        match self {
            Counters::Snapshot(snapshot) => snapshot.get_slot(id, slot),
            _ => Value::Null,
        }
    }

    /// Read by name. The fallback for sources without slots.
    pub fn get(&self, id: &DocId, name: &str) -> Value {
        match self {
            Counters::None => Value::Null,
            Counters::Snapshot(snapshot) => snapshot.get(id, name),
            Counters::View(view) => view.get(id, name),
        }
    }
}

impl CounterView for Counters {
    fn get(&self, id: &DocId, name: &str) -> Value {
        Counters::get(self, id, name)
    }
}

/// Compilation context: the fixed facts of one search request.
///
/// Everything a compiled query needs *after* compilation (the field map, params,
/// the counter source, `now_ms`) is cheap to clone or reference counted, because
/// `tantivy::query::Query` is `'static` and the script queries carry these into
/// every segment scorer.
#[derive(Clone)]
pub struct QueryCtx {
    /// The declared Wagon schema: field types, the id field, counters.
    pub schema: Arc<IndexSchema>,
    /// Wagon field name (and subfield) → Tantivy field, owned by `wagon-index`.
    pub fields: Arc<FieldMap>,
    /// The index's tokenizer manager, so `match` analyses query text with exactly
    /// the chain the field was indexed with.
    pub tokenizers: TokenizerManager,
    /// Request parameters, visible to ranking and filter expressions.
    pub params: Arc<BTreeMap<String, Value>>,
    /// Point-in-time counter view for this request.
    pub counters: Counters,
    /// Wall clock in epoch milliseconds, fixed for the whole request.
    pub now_ms: i64,
    /// The HNSW graphs beside this index, when there are any.
    ///
    /// `None` means `knn` scans every segment, which is exact. It is `None`
    /// for a context built by hand with [`QueryCtx::new`] -- the graphs
    /// belong to an open index, and a caller holding only a schema and a
    /// field map does not have one. [`QueryCtx::from_reader`] picks them up,
    /// which is how every real request gets them without changing a line.
    pub graphs: Option<Arc<VectorGraphs>>,
    /// How many candidates `knn` over-fetches from a graph per neighbour
    /// wanted, before rescoring them against the full-precision vectors.
    ///
    /// `None` switches the rescoring off entirely, which leaves `knn`
    /// ranking by the graph's quantised distances. Nothing in production
    /// wants that: it is here because `docs/vector-search.md` publishes
    /// recall with and without, and a knob that cannot be turned off cannot
    /// be shown to be worth having.
    pub rescore: Option<usize>,
}

impl std::fmt::Debug for QueryCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryCtx")
            .field("index", &self.schema.name)
            .field("params", &self.params.len())
            .field("counters", &self.counters)
            .field("now_ms", &self.now_ms)
            .finish()
    }
}

impl QueryCtx {
    /// The minimum: a schema and the index's field map and tokenizers. Everything
    /// else defaults to empty.
    pub fn new(
        schema: Arc<IndexSchema>,
        fields: Arc<FieldMap>,
        tokenizers: TokenizerManager,
    ) -> Self {
        QueryCtx {
            schema,
            fields,
            tokenizers,
            params: Arc::new(BTreeMap::new()),
            counters: Counters::None,
            now_ms: 0,
            graphs: None,
            rescore: Some(crate::knn::DEFAULT_RESCORE),
        }
    }

    /// Build from an open reader, which already holds the schema and field map.
    ///
    /// The analyzers come from the reader too. They used to be passed in,
    /// and every caller passed the process-wide defaults -- which is right
    /// until an index defines an analyzer of its own, and then it is a
    /// query compiled against a chain that does not contain it. There is
    /// one correct answer here and the reader knows it.
    pub fn from_reader(reader: &wagon_index::IndexReader) -> Self {
        QueryCtx {
            graphs: reader.vector_graphs().cloned(),
            ..QueryCtx::new(
                Arc::new(reader.schema().clone()),
                reader.fields().clone(),
                reader.tokenizers().clone(),
            )
        }
    }

    /// Point `knn` at a set of graphs, or away from them.
    ///
    /// `None` is the exhaustive path on every segment, which is what the
    /// recall measurement needs: the same query, the same reader, the exact
    /// answer.
    pub fn with_graphs(mut self, graphs: Option<Arc<VectorGraphs>>) -> Self {
        self.graphs = graphs;
        self
    }

    /// Set, or switch off, `knn`'s full-precision rescoring pass.
    ///
    /// `None` is the quantised graph on its own, which is the other half of
    /// the measurement the ADR asks for and is not a setting to run.
    pub fn with_rescore(mut self, rescore: Option<usize>) -> Self {
        self.rescore = rescore;
        self
    }

    pub fn with_params(mut self, params: Arc<BTreeMap<String, Value>>) -> Self {
        self.params = params;
        self
    }

    pub fn with_counters(mut self, counters: Counters) -> Self {
        self.counters = counters;
        self
    }

    pub fn with_now_ms(mut self, now_ms: i64) -> Self {
        self.now_ms = now_ms;
        self
    }

    /// The field map's record of a declared field.
    ///
    /// `_id` is accepted as a spelling of whichever field the schema names as
    /// its id. Every Elasticsearch client writes it that way -- an `ids` query
    /// is defined in terms of `_id`, and pinning one document is
    /// `{"term": {"_id": ..}}` -- and the schema's own name for that field is
    /// something the caller usually does not know. Resolving it here rather
    /// than in each query type means `term`, `terms`, `ids`, `range`, `sort`
    /// and the rest all accept it, and cannot drift apart.
    pub fn mapped(&self, name: &str) -> Result<&MappedField> {
        let name = if name == "_id" {
            self.schema.id_field.as_str()
        } else {
            name
        };
        self.fields
            .get(name)
            .ok_or_else(|| WagonError::Query(format!("no such field: {name}")))
    }

    /// Resolve a field that a query intends to search. Rejects fields that are
    /// not indexed, since looking them up would silently match nothing.
    pub fn resolve(&self, name: &str) -> Result<(Field, &FieldDef)> {
        let mapped = self.mapped(name)?;
        if !mapped.def.indexed {
            return Err(WagonError::Query(format!(
                "field {name} is not indexed and cannot be searched"
            )));
        }
        Ok((mapped.field, &mapped.def))
    }
}

/// True when the field records term positions, which phrase and phrase-prefix
/// queries require.
pub(crate) fn has_positions(def: &FieldDef) -> bool {
    matches!(
        def.ftype,
        FieldType::Text {
            positions: true,
            ..
        }
    )
}
