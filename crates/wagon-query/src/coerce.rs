//! Coercing a [`Value`] from the query AST into a Tantivy [`Term`] of the field's
//! declared type.
//!
//! # Deliberately loose
//!
//! JSON has no field types, and callers migrating from other engines send
//! `{"term": {"sku": 123}}` against a keyword field all the time. Wagon coerces
//! rather than rejects: an integer offered to a keyword field becomes the keyword
//! `"123"`, and the string `"123"` offered to an `i64` field is parsed. The
//! document side applies the same rule, so the two meet. Only values that cannot
//! be represented at all (an object for a keyword field, a non-numeric string for
//! an `i64` field, `null` anywhere) are rejected with [`WagonError::Query`].

use tantivy::schema::Field;
use tantivy::{DateTime, Term};
use wagon_core::schema::{FieldDef, FieldType};
use wagon_core::{Result, Value, WagonError};

/// Render a value the way a keyword field stores it.
pub(crate) fn to_keyword(v: &Value) -> Result<String> {
    match v {
        Value::Str(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(if *b { "true".into() } else { "false".into() }),
        Value::I64(i) => Ok(i.to_string()),
        Value::U64(u) => Ok(u.to_string()),
        Value::Date(d) => Ok(d.to_string()),
        Value::F64(f) => {
            if f.is_finite() {
                Ok(format!("{f}"))
            } else {
                Err(WagonError::Query(format!("cannot use {f} as a keyword")))
            }
        }
        Value::Null => Err(WagonError::Query(
            "null is not a term; use a bool query with must_not/exists instead".into(),
        )),
        Value::Arr(_) | Value::Obj(_) => Err(WagonError::Query(
            "a composite value cannot be used as a single term".into(),
        )),
    }
}

pub(crate) fn to_i64(v: &Value) -> Result<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        .ok_or_else(|| WagonError::Query(format!("cannot read {v:?} as an integer")))
}

pub(crate) fn to_u64(v: &Value) -> Result<u64> {
    let direct = match v {
        Value::U64(u) => Some(*u),
        Value::I64(i) => u64::try_from(*i).ok(),
        Value::Date(d) => u64::try_from(*d).ok(),
        Value::Bool(b) => Some(*b as u64),
        Value::F64(f) if *f >= 0.0 && f.is_finite() => Some(*f as u64),
        Value::Str(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    direct.ok_or_else(|| WagonError::Query(format!("cannot read {v:?} as an unsigned integer")))
}

pub(crate) fn to_f64(v: &Value) -> Result<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .ok_or_else(|| WagonError::Query(format!("cannot read {v:?} as a number")))
}

pub(crate) fn to_bool(v: &Value) -> Result<bool> {
    match v {
        Value::Bool(b) => Ok(*b),
        Value::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(true),
            "false" | "0" | "no" => Ok(false),
            _ => Err(WagonError::Query(format!("cannot read {s:?} as a boolean"))),
        },
        Value::I64(_) | Value::U64(_) | Value::F64(_) => Ok(v.as_f64().unwrap_or(0.0) != 0.0),
        _ => Err(WagonError::Query(format!("cannot read {v:?} as a boolean"))),
    }
}

/// Epoch milliseconds for a date field. Strings are parsed as integer
/// milliseconds; ISO-8601 parsing belongs in `wagon-api`, which owns the wire
/// format.
pub(crate) fn to_millis(v: &Value) -> Result<i64> {
    // Only a date field reaches here, so a string bound is unambiguous: it is
    // an instant, not a term. The write path has always read one (a document
    // may carry `"2026-12-14T07:32:36Z"`), and until this did too, a range
    // query could be refused for the very timestamp the index had accepted.
    if let Value::Str(s) = v {
        let s = s.trim();
        if let Ok(ms) = s.parse::<i64>() {
            return Ok(ms);
        }
        return wagon_core::date::parse_iso_millis(s)
            .map_err(|e| WagonError::Query(format!("cannot read {s:?} as a date: {e}")));
    }
    to_i64(v).map_err(|_| WagonError::Query(format!("cannot read {v:?} as epoch milliseconds")))
}

/// Build the term a `term`/`terms`/`range` query should look up.
pub(crate) fn term_for(field: Field, def: &FieldDef, v: &Value) -> Result<Term> {
    match &def.ftype {
        // A term query on a text field is not analysed, matching the behaviour of
        // the engines callers are migrating from. Use `match` for analysed text.
        FieldType::Text { .. } | FieldType::Keyword { .. } => {
            Ok(Term::from_field_text(field, &to_keyword(v)?))
        }
        // There is no term to look up. A vector is matched by distance, not
        // by equality, and a `term` query over one is asking the wrong
        // question rather than asking a hard one -- so it is named as such.
        FieldType::DenseVector { .. } => Err(WagonError::Query(format!(
            "field {:?} is a dense_vector: it has no terms to match. Use a `knn` \
             query, which ranks by distance",
            def.name
        ))),
        FieldType::I64 => Ok(Term::from_field_i64(field, to_i64(v)?)),
        FieldType::U64 => Ok(Term::from_field_u64(field, to_u64(v)?)),
        FieldType::F64 => Ok(Term::from_field_f64(field, to_f64(v)?)),
        FieldType::Bool => Ok(Term::from_field_bool(field, to_bool(v)?)),
        FieldType::Date => Ok(Term::from_field_date_for_search(
            field,
            DateTime::from_timestamp_millis(to_millis(v)?),
        )),
        FieldType::Json => Err(WagonError::Query(format!(
            "field {} is json: stored, not indexed",
            def.name
        ))),
    }
}

#[cfg(test)]
mod date_bound_tests {
    use super::to_millis;
    use wagon_core::Value;

    /// The bug this guards: a document could be written with an ISO timestamp
    /// and then not be found by a range query using the same spelling, because
    /// only the write path knew how to read one.
    #[test]
    fn a_range_bound_may_be_written_the_way_the_document_was() {
        let from_text = to_millis(&Value::Str("2026-12-14T07:32:36Z".into())).unwrap();
        let from_number = to_millis(&Value::I64(1_797_233_556_000)).unwrap();
        assert_eq!(from_text, from_number);
    }

    #[test]
    fn a_date_only_bound_is_midnight_utc() {
        assert_eq!(
            to_millis(&Value::Str("1970-01-02".into())).unwrap(),
            86_400_000
        );
    }

    #[test]
    fn epoch_milliseconds_still_work_as_a_number_and_as_a_string() {
        assert_eq!(to_millis(&Value::I64(1_000)).unwrap(), 1_000);
        assert_eq!(to_millis(&Value::Str("1000".into())).unwrap(), 1_000);
    }

    /// A bound that is not a date is refused by name, rather than silently
    /// becoming some other instant.
    #[test]
    fn a_bound_that_is_not_a_date_is_refused() {
        let err = to_millis(&Value::Str("not-a-date".into())).unwrap_err();
        assert!(
            err.to_string().contains("not-a-date"),
            "the message should quote what it could not read: {err}"
        );
    }
}
