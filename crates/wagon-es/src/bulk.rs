//! The Elasticsearch `_bulk` format.
//!
//! Newline-delimited JSON in pairs: an action line saying what to do and to
//! which document, then, for anything but a delete, the document itself. The
//! format is unforgiving about newlines and deliberately so -- it is meant to be
//! streamed without parsing the whole body first.

use serde_json::{Map, Value};
use wagon_core::{Result, WagonError};

/// One operation read out of a bulk body.
#[derive(Debug, Clone, PartialEq)]
pub struct BulkOp {
    pub action: Action,
    /// The index the line named, if it named one. Otherwise the request's.
    pub index: Option<String>,
    pub id: Option<String>,
    pub doc: Option<Value>,
    /// `doc_as_upsert` on an `update`: create the document from `doc` when it
    /// is not there, instead of failing the line. Elasticsearch's own default
    /// is false, and an update of a document that does not exist is an error.
    /// What an update writes where there is no document to update.
    pub upsert: Option<Value>,
    pub doc_as_upsert: bool,
    /// `if_seq_no` / `if_primary_term` on the action line: the optimistic
    /// concurrency precondition. Elasticsearch requires the pair, and so
    /// does this. Dropping one of these silently is how a client that
    /// believes it is protected against a lost update is not.
    pub if_seq_no: Option<u64>,
    pub if_primary_term: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Index,
    Create,
    Update,
    Delete,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Index => "index",
            Action::Create => "create",
            Action::Update => "update",
            Action::Delete => "delete",
        }
    }
}

fn bad(msg: impl Into<String>) -> WagonError {
    WagonError::BadRequest(msg.into())
}

/// An id as it may be written: a string, a number, or a boolean.
///
/// An empty string is treated as absent, because it is: an id nothing can be
/// fetched by is not an id, and saying so beats storing a document under one.
fn scalar_as_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Why a write that carries `key` is refused.
pub fn unsupported(key: &str) -> &'static str {
    match key {
        "pipeline" => {
            "Wagon has no ingest pipelines, so `pipeline` would leave the document unprocessed"
        }
        _ => {
            "`version` and `version_type` are not supported; use `if_seq_no` and \
             `if_primary_term` for conditional writes"
        }
    }
}

/// Parse a bulk body into its operations.
pub fn parse(body: &str) -> Result<Vec<BulkOp>> {
    let mut out = Vec::new();
    let mut lines = body
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty());

    while let Some((lineno, header)) = lines.next() {
        let header: Map<String, Value> =
            serde_json::from_str(header).map_err(|e| bad(format!("line {}: {e}", lineno + 1)))?;
        if header.len() != 1 {
            return Err(bad(format!(
                "line {}: a bulk action names exactly one of index, create, \
                 update or delete",
                lineno + 1
            )));
        }
        let (name, meta) = header.iter().next().expect("checked above");
        let action = match name.as_str() {
            "index" => Action::Index,
            "create" => Action::Create,
            "update" => Action::Update,
            "delete" => Action::Delete,
            other => {
                return Err(bad(format!(
                    "line {}: `{other}` is not a bulk action",
                    lineno + 1
                )))
            }
        };
        // Each of these changes what is written, so none is passed over.
        let action = match meta.get("op_type").and_then(Value::as_str) {
            Some("create") if action == Action::Index => Action::Create,
            _ => action,
        };
        for key in ["version", "version_type", "pipeline"] {
            if meta.get(key).is_some_and(|v| !v.is_null()) {
                return Err(bad(format!("line {}: {}", lineno + 1, unsupported(key))));
            }
        }
        let index = meta
            .get("_index")
            .and_then(Value::as_str)
            .map(str::to_string);
        // `_id` is whatever the record's key was. A client indexing rows keyed
        // by an integer sends `"_id": 7`, not `"_id": "7"`, and reading only
        // strings here dropped the id and failed the write -- for `"_id": 0`
        // most visibly of all, since that is the first row of a fresh table.
        let id = meta.get("_id").and_then(scalar_as_id);
        let if_seq_no = meta.get("if_seq_no").and_then(Value::as_u64);
        let if_primary_term = meta.get("if_primary_term").and_then(Value::as_u64);
        // Elasticsearch requires the pair, and refusing a half-given
        // precondition is the point: a line carrying only `if_seq_no` was
        // written by someone who meant to guard the write, and applying it
        // unguarded is the one outcome they did not ask for.
        if if_seq_no.is_some() != if_primary_term.is_some() {
            return Err(bad(format!(
                "line {}: `if_seq_no` and `if_primary_term` must be given together",
                lineno + 1
            )));
        }

        let mut doc_as_upsert = false;
        let mut upsert = None;

        let doc = if action == Action::Delete {
            None
        } else {
            let (dl, body) = lines.next().ok_or_else(|| {
                bad(format!(
                    "line {}: `{name}` needs a document on the next line",
                    lineno + 1
                ))
            })?;
            let mut v: Value =
                serde_json::from_str(body).map_err(|e| bad(format!("line {}: {e}", dl + 1)))?;
            // An update wraps the document in `doc`, and may ask for an upsert.
            if action == Action::Update {
                // `doc_as_upsert` is read before `v` is replaced by its `doc`.
                // It used to be read with `.and(None)`, which is always None
                // whatever the flag said -- so the flag was parsed, discarded,
                // and had no effect on anything.
                doc_as_upsert = v
                    .get("doc_as_upsert")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                upsert = v.get("upsert").cloned();
                v = v.get("doc").cloned().ok_or_else(|| {
                    bad(format!(
                        "line {}: an `update` needs a `doc`. Wagon has no scripted \
                         updates, so `script` is not accepted here",
                        dl + 1
                    ))
                })?;
            }
            Some(v)
        };

        out.push(BulkOp {
            action,
            index,
            id,
            doc,
            doc_as_upsert,
            upsert,
            if_seq_no,
            if_primary_term,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_index_pair() {
        let ops = parse("{\"index\":{\"_index\":\"i\",\"_id\":\"1\"}}\n{\"a\":1}\n").unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].action, Action::Index);
        assert_eq!(ops[0].index.as_deref(), Some("i"));
        assert_eq!(ops[0].id.as_deref(), Some("1"));
    }

    #[test]
    fn a_delete_has_no_document_line() {
        let ops = parse(
            "{\"delete\":{\"_index\":\"i\",\"_id\":\"1\"}}\n\
             {\"index\":{\"_index\":\"i\",\"_id\":\"2\"}}\n{\"a\":1}\n",
        )
        .unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].action, Action::Delete);
        assert!(ops[0].doc.is_none());
        assert_eq!(ops[1].action, Action::Index);
    }

    #[test]
    fn an_update_is_unwrapped() {
        let ops = parse("{\"update\":{\"_id\":\"1\"}}\n{\"doc\":{\"a\":1}}\n").unwrap();
        assert_eq!(ops[0].doc, Some(serde_json::json!({"a": 1})));
    }

    #[test]
    fn a_numeric_id_is_read() {
        // A client indexing rows keyed by an integer sends the number.
        let ops = parse("{\"index\":{\"_id\":7}}\n{\"a\":1}\n").unwrap();
        assert_eq!(ops[0].id.as_deref(), Some("7"));
    }

    /// Zero is a real id, and it is the one a naive truthiness check loses.
    #[test]
    fn an_id_of_zero_is_read() {
        let ops = parse("{\"index\":{\"_id\":0}}\n{\"a\":1}\n").unwrap();
        assert_eq!(ops[0].id.as_deref(), Some("0"));
    }

    #[test]
    fn an_empty_id_counts_as_absent() {
        let ops = parse("{\"index\":{\"_id\":\"\"}}\n{\"a\":1}\n").unwrap();
        assert_eq!(ops[0].id, None);
    }

    #[test]
    fn blank_lines_are_skipped() {
        let ops = parse("{\"index\":{\"_id\":\"1\"}}\n{\"a\":1}\n\n").unwrap();
        assert_eq!(ops.len(), 1);
    }

    #[test]
    fn a_missing_document_line_is_an_error() {
        let err = parse("{\"index\":{\"_id\":\"1\"}}\n").unwrap_err();
        assert!(err.to_string().contains("next line"), "{err}");
    }

    #[test]
    fn a_scripted_update_is_refused_by_name() {
        let err = parse("{\"update\":{\"_id\":\"1\"}}\n{\"script\":\"ctx\"}\n").unwrap_err();
        assert!(err.to_string().contains("script"), "{err}");
    }
}
