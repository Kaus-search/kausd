//! Fitting an Elasticsearch document to a Wagon schema.
//!
//! Wagon is strict about field types on purpose: a string arriving in a numeric
//! field is a mistake worth hearing about, not something to paper over. That
//! strictness is right for Wagon's own API, where the schema and the writer were
//! designed together.
//!
//! It is the wrong behaviour for a document arriving from an Elasticsearch
//! client, because Elasticsearch coerces, and the coercion is part of the wire
//! contract rather than an accident of its implementation. A `keyword` field
//! sent `true` is indexed as `"true"`; a `long` field sent `"42"` is indexed as
//! `42`. An application relying on that is not doing anything unusual, and
//! rejecting its documents would mean rewriting the application to adopt Wagon --
//! exactly what this layer exists to avoid.
//!
//! So the conversions Elasticsearch documents are done here, at the boundary,
//! and the engine stays strict. **Only lossless, unambiguous conversions are
//! made.** `"42"` into a `long` is 42; `"forty-two"` is an error naming the
//! field, because guessing would store a number nobody sent.

use serde_json::Value;
use wagon_core::schema::{FieldType, IndexSchema};
use wagon_core::{Result, Value as KValue, WagonError};

/// Convert one JSON value to what the schema declares for `field`.
///
/// A field the schema does not declare is passed through untouched, to be
/// accepted or refused by the engine as usual.
pub fn value_for(schema: &IndexSchema, field: &str, v: &Value) -> Result<KValue> {
    let Some(def) = schema.fields.iter().find(|f| f.name == field) else {
        return Ok(KValue::from(v.clone()));
    };

    // A vector arrives as an array and is one value, not a list of values, so
    // it is checked whole: the length is part of what makes it valid, and
    // element-by-element coercion cannot see a length.
    if let FieldType::DenseVector { .. } = &def.ftype {
        return one(&def.ftype, field, v);
    }

    // An array is coerced element by element.
    if let Value::Array(items) = v {
        let out: Result<Vec<KValue>> = items
            .iter()
            .map(|item| one(&def.ftype, field, item))
            .collect();
        return Ok(KValue::Arr(out?));
    }
    one(&def.ftype, field, v)
}

fn one(ftype: &FieldType, field: &str, v: &Value) -> Result<KValue> {
    // Null means absent in Elasticsearch, whatever the field's type.
    if v.is_null() {
        return Ok(KValue::Null);
    }
    match ftype {
        FieldType::DenseVector { dims, .. } => {
            let arr = v.as_array().ok_or_else(|| {
                bad(format!(
                    "field `{field}` is a dense_vector and takes an array"
                ))
            })?;
            if arr.len() != *dims {
                return Err(bad(format!(
                    "field `{field}` takes {dims} dimensions and was given {}. A \
                     similarity between vectors of different lengths is a different \
                     question, not a weaker answer, so this is refused rather than \
                     padded or cut",
                    arr.len()
                )));
            }
            let mut out = Vec::with_capacity(arr.len());
            for (i, x) in arr.iter().enumerate() {
                let n = x.as_f64().ok_or_else(|| {
                    bad(format!("field `{field}` has a non-number at position {i}"))
                })?;
                if !n.is_finite() {
                    return Err(bad(format!(
                        "field `{field}` has a non-finite value at position {i}; a \
                         distance involving it would be meaningless"
                    )));
                }
                out.push(KValue::F64(n));
            }
            Ok(KValue::Arr(out))
        }
        FieldType::Text { .. } | FieldType::Keyword { .. } => Ok(KValue::Str(as_text(v, field)?)),
        FieldType::I64 => as_i64(v, field).map(KValue::I64),
        FieldType::U64 => as_i64(v, field).and_then(|i| {
            u64::try_from(i)
                .map(KValue::U64)
                .map_err(|_| bad(format!("field `{field}` is unsigned, and {i} is negative")))
        }),
        FieldType::F64 => as_f64(v, field).map(KValue::F64),
        FieldType::Bool => as_bool(v, field).map(KValue::Bool),
        FieldType::Date => as_date(v, field).map(KValue::Date),
        // A JSON field keeps whatever shape it arrived in; that is the point.
        FieldType::Json => Ok(KValue::from(v.clone())),
    }
}

/// Anything scalar reads as text. Elasticsearch indexes `true` as `"true"`.
fn as_text(v: &Value, field: &str) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        other => Err(bad(format!(
            "field `{field}` is text, and {other} is not a value that can be \
             written as text"
        ))),
    }
}

fn as_i64(v: &Value, field: &str) -> Result<i64> {
    match v {
        Value::Number(n) => n
            .as_i64()
            // A whole number that arrived as a float, which JSON does for
            // anything written `7.0`.
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
            .ok_or_else(|| {
                bad(format!(
                    "field `{field}` is a whole number, and {n} has a fractional part"
                ))
            }),
        Value::String(s) => s.trim().parse::<i64>().map_err(|_| {
            bad(format!(
                "field `{field}` is a whole number, and {s:?} is not one"
            ))
        }),
        other => Err(bad(format!(
            "field `{field}` is a whole number, and {other} is not"
        ))),
    }
}

fn as_f64(v: &Value, field: &str) -> Result<f64> {
    match v {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| bad(format!("field `{field}`: cannot read {n} as a number"))),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| bad(format!("field `{field}` is a number, and {s:?} is not"))),
        other => Err(bad(format!(
            "field `{field}` is a number, and {other} is not"
        ))),
    }
}

/// Elasticsearch accepts `"true"`, `"false"` and `""` for a boolean field.
fn as_bool(v: &Value, field: &str) -> Result<bool> {
    match v {
        Value::Bool(b) => Ok(*b),
        Value::String(s) => match s.trim() {
            "true" => Ok(true),
            // Elasticsearch treats the empty string as false here.
            "false" | "" => Ok(false),
            other => Err(bad(format!(
                "field `{field}` is a boolean, and {other:?} is neither true nor false"
            ))),
        },
        other => Err(bad(format!(
            "field `{field}` is a boolean, and {other} is not"
        ))),
    }
}

/// Epoch milliseconds, or a date Wagon can read without guessing.
///
/// This is the conversion that makes an ordinary Elasticsearch document loadable
/// at all: dates are written as ISO 8601 by nearly everything, and Wagon stores
/// epoch milliseconds. Converting here means a document crosses unchanged, and a
/// value that cannot be read is an error naming the field rather than a date
/// quietly set to the epoch.
fn as_date(v: &Value, field: &str) -> Result<i64> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .ok_or_else(|| bad(format!("field `{field}`: cannot read {n} as a date"))),
        Value::String(s) => {
            // Epoch milliseconds may also arrive as a string.
            if let Ok(ms) = s.trim().parse::<i64>() {
                return Ok(ms);
            }
            crate::datemath::resolve(s, 0, crate::datemath::Bound::Lower).map_err(|e| {
                bad(format!(
                    "field `{field}` is a date, and {s:?} could not be read as one: {e}"
                ))
            })
        }
        other => Err(bad(format!(
            "field `{field}` is a date, and {other} is not"
        ))),
    }
}

/// The schema's multi-fields: `parent.sub` names whose parent is also a field.
///
/// OpenSearch indexes one value several ways under one name, so a document
/// carries `title` and the cluster derives `title.keyword` and
/// `title.analyzed` from it. Wagon's schema is flat, so the translation turns
/// each into a field of its own -- and a field of its own is empty unless
/// something fills it.
///
/// Filling them here is what keeps that translation honest. A document arrives
/// with `title` alone, exactly as it would have been sent to OpenSearch, and
/// leaves with every view of `title` the mapping asked for. Without this, a
/// search library's own queries -- which name `title.analyzed`, never `title` --
/// would match nothing at all, and nothing would say why.
pub fn derive_multi_fields(
    schema: &IndexSchema,
    doc: &serde_json::Map<String, Value>,
    out: &mut std::collections::BTreeMap<String, KValue>,
) -> Result<()> {
    for def in &schema.fields {
        let Some((parent, _)) = def.name.rsplit_once('.') else {
            continue;
        };
        // Only a name whose parent is itself a field is a multi-field. A dotted
        // name from a nested object -- `author.id`, say -- has no field called
        // `author`, and the document carries it under its own dotted key.
        if !schema.fields.iter().any(|f| f.name == parent) {
            continue;
        }
        // A value the document sent explicitly wins; this only fills gaps.
        if out.contains_key(&def.name) {
            continue;
        }
        let Some(value) = doc.get(parent) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        out.insert(def.name.clone(), value_for(schema, &def.name, value)?);
    }
    Ok(())
}

fn bad(msg: impl Into<String>) -> WagonError {
    WagonError::BadRequest(msg.into())
}

#[cfg(test)]
mod tests;
