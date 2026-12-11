//! Index schema. Declared up front: Kaus has no dynamic mapping, because a field
//! whose type depends on the first document that happened to arrive is a long-term
//! operational hazard.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldType {
    /// Analysed full text. `analyzer` names an analyzer in the registry.
    Text {
        #[serde(default = "default_analyzer")]
        analyzer: String,
        /// Index 2- and 3-gram shingles plus an edge-ngram field, enabling
        /// search-as-you-type on this field.
        #[serde(default)]
        search_as_you_type: bool,
        /// Record term positions, required for phrase and phrase-prefix queries.
        #[serde(default = "default_true")]
        positions: bool,
    },
    /// Verbatim string. `lowercase` additionally indexes a folded form so
    /// case-insensitive term, prefix and regexp queries are possible.
    Keyword {
        #[serde(default)]
        lowercase: bool,
    },
    I64,
    U64,
    F64,
    Bool,
    /// Epoch milliseconds.
    Date,
    /// Stored, not indexed.
    Json,
}

fn default_analyzer() -> String {
    "standard".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldDef {
    pub name: String,
    #[serde(flatten)]
    pub ftype: FieldType,
    /// Returned in `_source`.
    #[serde(default = "default_true")]
    pub stored: bool,
    /// Searchable.
    #[serde(default = "default_true")]
    pub indexed: bool,
    /// Available as a columnar fast field: required for sorting, aggregating,
    /// and for reading the field inside a ranking expression.
    #[serde(default)]
    pub fast: bool,
    /// May hold several values per document.
    #[serde(default)]
    pub multi: bool,
}

/// A counter field lives outside the inverted index, in a column updated in place.
/// This is the engine's central performance idea: a like or a view must not cost a
/// document reindex.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CounterDef {
    pub name: String,
    #[serde(rename = "type")]
    pub ctype: CounterType,
    #[serde(default)]
    pub default: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CounterType {
    I64,
    F64,
    /// A bounded set of i64, supporting append-if-absent and remove. Intended for
    /// small sets (viewer ids, recent timestamps), not unbounded growth.
    I64Set,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexSchema {
    pub name: String,
    /// Field holding the document id. Must be a `Keyword`.
    #[serde(default = "default_id_field")]
    pub id_field: String,
    pub fields: Vec<FieldDef>,
    #[serde(default)]
    pub counters: Vec<CounterDef>,
    /// Commit cadence in milliseconds. Readers see writes after the next commit.
    #[serde(default = "default_commit_ms")]
    pub commit_interval_ms: u64,
}

fn default_id_field() -> String {
    "id".to_string()
}
fn default_commit_ms() -> u64 {
    1000
}

impl IndexSchema {
    pub fn field(&self, name: &str) -> Option<&FieldDef> {
        self.fields.iter().find(|f| f.name == name)
    }
    pub fn counter(&self, name: &str) -> Option<&CounterDef> {
        self.counters.iter().find(|c| c.name == name)
    }
}
