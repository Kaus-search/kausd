//! Field-level updates. The semantics are the ones documented on
//! `wagon_core::event::UpdateOp`; this module is the single place they are
//! implemented, and the tests in `lib.rs` pin each variant.

use wagon_core::event::UpdateOp;
use wagon_core::schema::FieldType;
use wagon_core::{Document, Result, Value, WagonError};

use crate::fields::FieldMap;

/// Apply `ops` to `doc` in order. The caller reindexes the whole document
/// afterwards: Wagon has no partial-document write into the inverted index.
pub(crate) fn apply_ops(fm: &FieldMap, doc: &mut Document, ops: &[UpdateOp]) -> Result<()> {
    for op in ops {
        apply_one(fm, doc, op)?;
    }
    Ok(())
}

fn guard_not_id(fm: &FieldMap, field: &str) -> Result<()> {
    if field == fm.id_name() {
        return Err(WagonError::BadRequest(format!(
            "field `{field}` is the id field and cannot be updated; index a new document instead"
        )));
    }
    if fm.get(field).is_none() {
        return Err(WagonError::BadRequest(format!(
            "unknown field `{field}`: Wagon has no dynamic mapping"
        )));
    }
    Ok(())
}

fn apply_one(fm: &FieldMap, doc: &mut Document, op: &UpdateOp) -> Result<()> {
    match op {
        UpdateOp::Set { field, value } => {
            guard_not_id(fm, field)?;
            doc.fields.insert(field.clone(), value.clone());
        }
        UpdateOp::SetIfAbsent { field, value } => {
            guard_not_id(fm, field)?;
            let absent = doc.fields.get(field).map(Value::is_null).unwrap_or(true);
            if absent {
                doc.fields.insert(field.clone(), value.clone());
            }
        }
        UpdateOp::Unset { field } => {
            guard_not_id(fm, field)?;
            doc.fields.remove(field);
        }
        UpdateOp::Incr { field, by } => {
            guard_not_id(fm, field)?;
            let current = doc.fields.get(field).cloned().unwrap_or(Value::Null);
            let base = match &current {
                Value::Null => 0.0,
                other => other.as_f64().ok_or_else(|| {
                    WagonError::BadRequest(format!(
                        "field `{field}`: incr needs a number, found {other:?}"
                    ))
                })?,
            };
            let next = base + by;
            // The declared type decides the result type, so repeated increments
            // never drift an integer field into a float.
            let ftype = &fm.get(field).expect("checked above").def.ftype;
            let value = match ftype {
                FieldType::I64 => Value::I64(next as i64),
                FieldType::U64 => {
                    if next < 0.0 {
                        return Err(WagonError::BadRequest(format!(
                            "field `{field}`: incr would make an unsigned field negative"
                        )));
                    }
                    Value::U64(next as u64)
                }
                FieldType::F64 => Value::F64(next),
                FieldType::Date => Value::Date(next as i64),
                other => {
                    return Err(WagonError::BadRequest(format!(
                        "field `{field}`: incr is only defined on numeric fields, not {other:?}"
                    )))
                }
            };
            doc.fields.insert(field.clone(), value);
        }
        UpdateOp::AppendUnique { field, values } => {
            guard_not_id(fm, field)?;
            let current = doc.fields.get(field).cloned().unwrap_or(Value::Null);
            let mut items: Vec<Value> = match current {
                Value::Null => Vec::new(),
                Value::Arr(a) => a,
                scalar => vec![scalar],
            };
            for v in values {
                if v.is_null() || items.contains(v) {
                    continue;
                }
                items.push(v.clone());
            }
            doc.fields.insert(field.clone(), Value::Arr(items));
        }
        UpdateOp::RemoveValues { field, values } => {
            guard_not_id(fm, field)?;
            let Some(current) = doc.fields.get(field).cloned() else {
                return Ok(());
            };
            match current {
                Value::Null => {}
                Value::Arr(a) => {
                    let kept: Vec<Value> = a.into_iter().filter(|v| !values.contains(v)).collect();
                    doc.fields.insert(field.clone(), Value::Arr(kept));
                }
                scalar => {
                    if values.contains(&scalar) {
                        doc.fields.remove(field);
                    }
                }
            }
        }
        UpdateOp::Trim { field, max } => {
            guard_not_id(fm, field)?;
            let Some(current) = doc.fields.get(field).cloned() else {
                return Ok(());
            };
            match current {
                Value::Arr(mut a) => {
                    if a.len() > *max {
                        // Oldest first: the head of the array is the oldest.
                        a.drain(0..a.len() - *max);
                    }
                    doc.fields.insert(field.clone(), Value::Arr(a));
                }
                Value::Null => {}
                _ if *max == 0 => {
                    doc.fields.remove(field);
                }
                _ => {}
            }
        }
    }
    Ok(())
}
