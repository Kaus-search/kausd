//! Inferring a field from the value a document carries: dynamic mapping.
//!
//! Elasticsearch adds a field to the mapping the first time it sees one, and
//! nearly every client relies on it. A popular indexing library declares only
//! the fields it needs special treatment for -- the keyword subfields, the
//! as-you-type fields -- and lets dynamic mapping cover the rest, so an index
//! created from its mapping has a dozen fields declared and documents with
//! fifty. Without this, such a client cannot write its first document.
//!
//! Wagon refuses a field it was not told about, and that refusal is worth
//! keeping: it is how a typo in a field name is a loud error rather than a
//! document that silently does not match anything. So the inference happens
//! here, at the boundary, where the document and the schema are both in hand,
//! and the engine is told about the field before the document is written.
//!
//! # What is inferred, and what is not
//!
//! The type comes from the JSON value, which is the only evidence there is:
//!
//! | value | field |
//! |---|---|
//! | `true` | boolean |
//! | `42` | whole number |
//! | `1.5`, and `7.0` | number |
//! | `"text"` | text, analysed, with a keyword twin for sorting |
//! | `[...]` | the first value's type, multi-valued |
//! | `{...}` | **refused** |
//!
//! A string becomes **text**, matching Elasticsearch's own default. Unlike every
//! other inferred type it is not made fast, because sorting on analysed text
//! sorts by whichever token comes first -- an answer that looks like a sort and
//! is not one. Elasticsearch draws the same line, which is why its `text` fields
//! carry a `.keyword` twin for sorting and aggregating.
//!
//! An object is refused rather than flattened. Elasticsearch would map
//! `{"a": {"b": 1}}` as a field named `a.b`, and Wagon has no nested documents,
//! so flattening would quietly change what a query for `a` means. Saying so is
//! better than guessing.
//!
//! A `null` infers nothing: there is no evidence in it. The field is left
//! undeclared, and a later document with a real value declares it.

use serde_json::Value;
use wagon_core::schema::{FieldDef, FieldType, IndexSchema};
use wagon_core::{Result, WagonError};

/// Field definitions for everything in `doc` that `schema` does not declare.
///
/// Returns an empty vector when the document fits the schema, which is the
/// common case and costs one pass over its keys.
pub fn missing_fields(
    schema: &IndexSchema,
    doc: &serde_json::Map<String, Value>,
) -> Result<Vec<FieldDef>> {
    let mut out: Vec<FieldDef> = Vec::new();
    for (name, value) in doc {
        // Elasticsearch's own metadata is not document content.
        if name.starts_with('_') {
            continue;
        }
        if schema.fields.iter().any(|f| f.name == *name) {
            continue;
        }
        if out.iter().any(|f| f.name == *name) {
            continue;
        }
        if let Some(def) = infer(name, value)? {
            out.push(def);
        }
    }
    Ok(out)
}

/// A field definition for one value, or `None` when the value says nothing.
pub fn infer(name: &str, value: &Value) -> Result<Option<FieldDef>> {
    // An array is the type of what is in it, held many times over. An empty one
    // says nothing, like null.
    let (sample, multi) = match value {
        Value::Array(items) => match items.iter().find(|v| !v.is_null()) {
            Some(first) => (first, true),
            None => return Ok(None),
        },
        other => (other, false),
    };

    let ftype = match sample {
        Value::Null => return Ok(None),
        Value::Bool(_) => FieldType::Bool,
        // How the number was *written* decides, not what it happens to equal.
        // `7` is a whole number and `7.0` is not, which is Elasticsearch's rule
        // too, and it is the safe one: inferring a whole number from `7.0` would
        // mean the next document's `7.5` no longer fits a field it should.
        Value::Number(n) if n.is_f64() => FieldType::F64,
        Value::Number(_) => FieldType::I64,
        Value::String(_) => FieldType::Text {
            analyzer: "standard".into(),
            search_as_you_type: false,
            positions: true,
        },
        Value::Object(_) => {
            return Err(WagonError::BadRequest(format!(
                "field `{name}` holds an object, and Wagon has no nested \
                 documents to map it onto. Elasticsearch would spread it into \
                 fields named `{name}.<key>`, which would change what a query \
                 for `{name}` means; flatten it before indexing, or declare the \
                 field yourself"
            )))
        }
        Value::Array(_) => {
            return Err(WagonError::BadRequest(format!(
                "field `{name}` holds an array of arrays, which has no field \
                 type. Flatten it before indexing"
            )))
        }
    };

    // Everything is stored and indexed, and everything that *can* be fast is:
    // a field that arrived undeclared is as likely to be sorted or aggregated
    // on as searched, and there is no second chance to decide, because
    // narrowing it later means rebuilding the index.
    //
    // Analysed text is the exception, and Wagon refuses it outright. Sorting on
    // analysed text sorts by whichever token happens to come first, which is an
    // answer that looks like a sort and is not one. Elasticsearch draws the
    // same line: its `text` fields have no doc values either, and the `.keyword`
    // twin beside them is what sorting and aggregation actually use.
    let fast = !matches!(ftype, FieldType::Text { .. });
    Ok(Some(FieldDef {
        name: name.to_string(),
        ftype,
        stored: true,
        indexed: true,
        fast,
        multi,
    }))
}

#[cfg(test)]
mod tests;
