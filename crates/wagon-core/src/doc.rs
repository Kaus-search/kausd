//! A document as it crosses the API boundary.

use crate::value::Value;
use crate::DocId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Serialize)]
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

/// Hand-written for the same reason as [`Value`](crate::Value)'s: `#[serde(flatten)]`
/// is a buffering deserializer.
///
/// Flatten cannot stream, because it must read every key before it knows which ones
/// the named fields claimed and which belong in the map. serde therefore collects
/// the whole object into its `Content` tree first, then replays it — allocating the
/// document twice and, through `FlatMapDeserializer`, constructing formatted errors
/// while it probes. On a bulk load that was the single largest cost in the request
/// handler, ahead of indexing the document.
///
/// The shape here is simple enough not to need any of that: one known key, `id`, and
/// everything else goes in the map. One pass, one allocation per value.
///
/// Behaviour is unchanged, including a duplicate `id` taking the last value, which
/// is what the derived implementation did.
impl<'de> Deserialize<'de> for Document {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Document, D::Error> {
        d.deserialize_map(DocumentVisitor)
    }
}

struct DocumentVisitor;

impl<'de> serde::de::Visitor<'de> for DocumentVisitor {
    type Value = Document;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a document object with an `id`")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Document, A::Error> {
        let mut id: Option<DocId> = None;
        let mut fields = BTreeMap::new();
        while let Some(key) = map.next_key::<String>()? {
            if key == "id" {
                id = Some(map.next_value()?);
            } else {
                fields.insert(key, map.next_value()?);
            }
        }
        match id {
            Some(id) => Ok(Document { id, fields }),
            None => Err(serde::de::Error::missing_field("id")),
        }
    }
}

#[cfg(test)]
mod deserialize_pins {
    //! Pinned against the derived `#[serde(flatten)]` implementation before it was
    //! replaced by hand.
    use super::*;
    use crate::Value;

    #[test]
    fn id_is_lifted_out_and_everything_else_stays_in_fields() {
        let d: Document = serde_json::from_str(r#"{"id":"a1","n":3,"s":"x"}"#).unwrap();
        assert_eq!(d.id, "a1");
        assert_eq!(d.get("n"), Value::I64(3));
        assert_eq!(d.get("s"), Value::Str("x".into()));
        assert!(!d.fields.contains_key("id"), "id must not also be a field");
    }

    #[test]
    fn a_document_without_an_id_is_rejected_by_name() {
        let err = serde_json::from_str::<Document>(r#"{"n":1}"#).unwrap_err();
        assert!(
            err.to_string().contains("missing field `id`"),
            "unhelpful message: {err}"
        );
    }

    #[test]
    fn key_order_and_nesting_survive() {
        let d: Document = serde_json::from_str(r#"{"z":[1,2],"id":"b","a":{"k":null}}"#).unwrap();
        assert_eq!(d.id, "b");
        assert_eq!(d.get("z"), Value::Arr(vec![Value::I64(1), Value::I64(2)]));
        assert_eq!(
            d.get("a"),
            Value::Obj([("k".to_string(), Value::Null)].into_iter().collect())
        );
    }

    #[test]
    fn it_round_trips() {
        let d = Document::new("x")
            .with("n", Value::I64(1))
            .with("s", Value::Str("y".into()));
        let json = serde_json::to_string(&d).unwrap();
        assert_eq!(serde_json::from_str::<Document>(&json).unwrap(), d);
    }

    #[test]
    fn an_empty_document_is_just_its_id() {
        let d: Document = serde_json::from_str(r#"{"id":"solo"}"#).unwrap();
        assert_eq!(d.id, "solo");
        assert!(d.fields.is_empty());
    }
}
