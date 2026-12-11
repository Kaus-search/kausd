//! A document as it crosses the API boundary.

use crate::value::Value;
use crate::DocId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub id: DocId,
    #[serde(flatten)]
    pub fields: BTreeMap<String, Value>,
}

impl Document {
    pub fn new(id: impl Into<DocId>) -> Self {
        Document {
            id: id.into(),
            fields: BTreeMap::new(),
        }
    }
    pub fn with(mut self, k: impl Into<String>, v: Value) -> Self {
        self.fields.insert(k.into(), v);
        self
    }
    /// Absent and explicitly-null are both `Value::Null` to a reader; use
    /// `fields.contains_key` where the distinction matters.
    pub fn get(&self, k: &str) -> Value {
        self.fields.get(k).cloned().unwrap_or(Value::Null)
    }
}
