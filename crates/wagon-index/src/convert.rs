//! `wagon_core::Value` <-> Tantivy document conversion, driven by the declared
//! schema. Nothing here guesses a type: a value that does not fit its field is a
//! `WagonError::BadRequest`, never a silent coercion.

use std::collections::BTreeMap;

use tantivy::schema::{OwnedValue, TantivyDocument, Value as _};
use tantivy::DateTime;
use wagon_core::{Document, Result, Value, WagonError};

use crate::fields::{FieldMap, MappedField, ValueKind};

fn mismatch(field: &str, want: &str, got: &Value) -> WagonError {
    WagonError::BadRequest(format!("field `{field}`: expected {want}, got {got:?}"))
}

/// Build the Tantivy document for a Wagon document.
///
/// The id is always written from `doc.id`. A field named like the id field in
/// `doc.fields` must agree with it.
/// `version` is the document store's version for this document, written to
/// the hidden [`VERSION_COLUMN`](crate::fields::VERSION_COLUMN) so that a
/// document evicted from the resident id map can be rebuilt whole. `None`
/// writes nothing, for the paths that have no store behind them.
pub(crate) fn doc_to_tantivy(
    fm: &FieldMap,
    doc: &Document,
    version: Option<u64>,
    source: Option<&str>,
) -> Result<TantivyDocument> {
    if doc.id.is_empty() {
        return Err(WagonError::BadRequest(
            "document id must not be empty".into(),
        ));
    }
    let mut td = TantivyDocument::new();
    td.add_text(fm.id_field(), &doc.id);
    if let Some(version) = version {
        td.add_u64(fm.version_field(), version);
    }
    if let Some(source) = source {
        td.add_text(fm.source_field(), source);
    }
    if let Some(id_mapped) = fm.get(fm.id_name()) {
        if let Some(lower) = id_mapped.lower {
            td.add_text(lower, &doc.id);
        }
    }

    for (name, value) in &doc.fields {
        if name == fm.id_name() {
            match value {
                Value::Null => continue,
                Value::Str(s) if *s == doc.id => continue,
                other => {
                    return Err(WagonError::BadRequest(format!(
                        "field `{name}` is the id field and must equal the document id `{}`, got {other:?}",
                        doc.id
                    )))
                }
            }
        }
        let mapped = fm.get(name).ok_or_else(|| {
            WagonError::BadRequest(format!(
                "unknown field `{name}`: Wagon has no dynamic mapping"
            ))
        })?;
        add_field_value(&mut td, mapped, value)?;
    }
    Ok(td)
}

fn add_field_value(td: &mut TantivyDocument, mapped: &MappedField, value: &Value) -> Result<()> {
    match value {
        Value::Null => Ok(()),
        Value::Arr(items) => {
            if !mapped.def.is_multi() && mapped.kind != ValueKind::Json {
                return Err(WagonError::BadRequest(format!(
                    "field `{}` is not multi-valued but got an array",
                    mapped.name
                )));
            }
            if mapped.kind == ValueKind::Json {
                return Err(mismatch(&mapped.name, "a json object", value));
            }
            for item in items {
                if matches!(item, Value::Arr(_)) {
                    return Err(WagonError::BadRequest(format!(
                        "field `{}`: nested arrays are not supported",
                        mapped.name
                    )));
                }
                add_scalar(td, mapped, item)?;
            }
            Ok(())
        }
        other => add_scalar(td, mapped, other),
    }
}

fn add_scalar(td: &mut TantivyDocument, mapped: &MappedField, value: &Value) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    match mapped.kind {
        ValueKind::Str => {
            let s = value
                .as_str()
                .ok_or_else(|| mismatch(&mapped.name, "a string", value))?;
            if s.is_empty() {
                // The `keyword` analyzer is Tantivy's RawTokenizer, which emits a
                // token even for empty input. Indexing that would put an empty
                // term in the dictionary and make the document look present to a
                // term query for "". An empty string is a value the document does
                // not have, so it is skipped entirely, stored field included.
                return Ok(());
            }
            td.add_text(mapped.field, s);
            for sub in [mapped.gram2, mapped.gram3, mapped.prefix, mapped.lower]
                .into_iter()
                .flatten()
            {
                td.add_text(sub, s);
            }
        }
        ValueKind::I64 => td.add_i64(mapped.field, as_i64(mapped, value)?),
        ValueKind::U64 => {
            let v = as_i64(mapped, value)?;
            let v = u64::try_from(v)
                .map_err(|_| mismatch(&mapped.name, "a non-negative integer", value))?;
            td.add_u64(mapped.field, v);
        }
        ValueKind::F64 => {
            let v = match value {
                Value::Bool(_) | Value::Str(_) | Value::Obj(_) => {
                    return Err(mismatch(&mapped.name, "a number", value))
                }
                other => other
                    .as_f64()
                    .ok_or_else(|| mismatch(&mapped.name, "a number", other))?,
            };
            td.add_f64(mapped.field, v);
        }
        ValueKind::Bool => {
            let b = value
                .as_bool()
                .ok_or_else(|| mismatch(&mapped.name, "a boolean", value))?;
            td.add_bool(mapped.field, b);
        }
        ValueKind::Date => {
            let ms = match value {
                Value::Date(ms) | Value::I64(ms) => *ms,
                Value::U64(u) => i64::try_from(*u)
                    .map_err(|_| mismatch(&mapped.name, "epoch milliseconds", value))?,
                other => return Err(mismatch(&mapped.name, "epoch milliseconds", other)),
            };
            td.add_date(mapped.field, instant(ms));
        }
        ValueKind::Json => {
            let obj = match value {
                Value::Obj(map) => map,
                other => return Err(mismatch(&mapped.name, "a json object", other)),
            };
            let converted: BTreeMap<String, OwnedValue> = obj
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        OwnedValue::from(serde_json::Value::from(v.clone())),
                    )
                })
                .collect();
            td.add_object(mapped.field, converted);
        }
    }
    Ok(())
}

fn as_i64(mapped: &MappedField, value: &Value) -> Result<i64> {
    match value {
        Value::I64(v) | Value::Date(v) => Ok(*v),
        Value::U64(v) => i64::try_from(*v).map_err(|_| mismatch(&mapped.name, "an integer", value)),
        Value::F64(f) if f.fract() == 0.0 && f.is_finite() => Ok(*f as i64),
        other => Err(mismatch(&mapped.name, "an integer", other)),
    }
}

/// Rebuild a Wagon document from the stored fields of a Tantivy document.
///
/// Only `stored` fields come back, which is why this is not what the server's
/// `_update` reads: a document rebuilt here has lost every unstored field, and
/// reindexing it would drop them. `EngineSink::update_doc` reads the document
/// store's whole body instead. An embedder calling `WagonIndex::update_doc`
/// directly has only this, so a schema it updates in place should store
/// everything it wants to keep.
pub(crate) fn tantivy_to_doc(fm: &FieldMap, td: &TantivyDocument) -> Result<Document> {
    let id = td
        .get_first(fm.id_field())
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .ok_or_else(|| WagonError::Internal("stored document has no id field".into()))?;
    let mut doc = Document::new(id);
    for mapped in fm.fields() {
        if mapped.name == fm.id_name() || !mapped.def.stored {
            continue;
        }
        let mut values: Vec<Value> = td
            .get_all(mapped.field)
            .map(|v| owned_to_value(&OwnedValue::from(v.as_value())))
            .collect();
        if values.is_empty() {
            continue;
        }
        let value = if mapped.def.is_multi() {
            Value::Arr(values)
        } else {
            values.swap_remove(0)
        };
        doc.fields.insert(mapped.name.clone(), value);
    }
    Ok(doc)
}

/// The index holds an instant as nanoseconds in 64 bits, which reach from 1677
/// to 2262. One beyond that is kept as the nearest it can hold: a "never" of
/// year 9999 stays after every date that is not one. Written as it is, it would
/// wrap around and sort among the others.
pub fn instant(ms: i64) -> DateTime {
    const NS: i64 = 1_000_000;
    DateTime::from_timestamp_millis(ms.clamp(i64::MIN / NS, i64::MAX / NS))
}

/// Tantivy's owned value, viewed as a Wagon value. Dates come back as epoch
/// milliseconds, matching `Value::Date`.
pub fn owned_to_value(v: &OwnedValue) -> Value {
    match v {
        OwnedValue::Null => Value::Null,
        OwnedValue::Str(s) => Value::Str(s.clone()),
        OwnedValue::PreTokStr(p) => Value::Str(p.text.clone()),
        OwnedValue::U64(u) => Value::U64(*u),
        OwnedValue::I64(i) => Value::I64(*i),
        OwnedValue::F64(f) => Value::F64(*f),
        OwnedValue::Bool(b) => Value::Bool(*b),
        OwnedValue::Date(d) => Value::Date(d.into_timestamp_millis()),
        OwnedValue::Facet(f) => Value::Str(f.to_string()),
        OwnedValue::Bytes(b) => Value::Arr(b.iter().map(|b| Value::U64(u64::from(*b))).collect()),
        OwnedValue::IpAddr(ip) => Value::Str(ip.to_string()),
        OwnedValue::Array(items) => Value::Arr(items.iter().map(owned_to_value).collect()),
        OwnedValue::Object(entries) => Value::Obj(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), owned_to_value(v)))
                .collect(),
        ),
    }
}

/// The store version recorded on a document, if it carries one.
///
/// `None` means the document predates the hidden column, which a caller must
/// treat as "unknown" rather than as version zero.
/// The verbatim JSON a document was written with, if the index carries it.
///
/// `None` means this index does not store bodies -- the engine was not
/// configured to evict when the document was written -- so a caller that
/// needs the exact body has to get it from the document store.
pub(crate) fn source_of(fm: &FieldMap, td: &TantivyDocument) -> Option<String> {
    td.get_all(fm.source_field())
        .next()
        .and_then(|v| match OwnedValue::from(v.as_value()) {
            OwnedValue::Str(s) => Some(s),
            _ => None,
        })
}

pub(crate) fn version_of(fm: &FieldMap, td: &TantivyDocument) -> Option<u64> {
    td.get_all(fm.version_field())
        .next()
        .and_then(|v| match OwnedValue::from(v.as_value()) {
            OwnedValue::U64(n) => Some(n),
            _ => None,
        })
}
