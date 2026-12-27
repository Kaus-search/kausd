//! The dynamic value type crossing every boundary.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A field value.
///
/// `Null` is a real inhabited value, distinct from an absent field. Comparison
/// semantics around it are defined by `wagon-expr` and are migration-critical:
/// systems moving off another engine depend on matching how it treated missing
/// fields, so this is never silently coerced.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Value {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Str(String),
    /// Epoch milliseconds. Serialised as a number; the API layer may render ISO-8601.
    Date(i64),
    Arr(Vec<Value>),
    Obj(BTreeMap<String, Value>),
}

// ----------------------------------------------------------- deserialization

/// Hand-written because `#[serde(untagged)]` is the wrong shape for a hot path.
///
/// An untagged enum cannot know which variant it holds without looking, so serde
/// buffers the input into its internal `Content` tree and then *tries each variant
/// in turn*, building — and discarding — a fully formatted error for every variant
/// that does not match. Deserialising the string `"hello"` meant five failed
/// attempts, five `Unexpected` values and five formatted messages before `Str`
/// matched. Profiling a bulk load found the request handler spending almost all of
/// its time there, inside `FlatMapDeserializer` and `serde_json::Error::make_error`.
///
/// `serde_json` already knows which JSON type it is looking at, so a visitor reads
/// it in one pass with no buffering, no probing and no error construction.
///
/// The mapping reproduces the derived behaviour exactly, including two details that
/// look like bugs and are not:
///
/// * A number that fits an `i64` becomes [`Value::I64`], even when `serde_json`
///   hands it over as a `u64`, because the untagged order tried `I64` first.
/// * Nothing on the wire produces a [`Value::Date`]. A date is epoch milliseconds
///   and serialises as a plain number, so `I64` always wins. Dates are built from
///   the schema, not from parsing.
///
/// `value::deserialize_pins` holds those as tests, generated from the derived
/// implementation before it was replaced.
impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
        d.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> serde::de::Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(ValueVisitor)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::I64(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        // `I64` came first in the untagged order, so anything that fits lands
        // there and only a genuinely larger integer reaches `U64`.
        Ok(match i64::try_from(v) {
            Ok(i) => Value::I64(i),
            Err(_) => Value::U64(v),
        })
    }

    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(Value::F64(v))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::Str(v.to_string()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::Str(v))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(v) = seq.next_element()? {
            out.push(v);
        }
        Ok(Value::Arr(out))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = BTreeMap::new();
        while let Some((k, v)) = map.next_entry::<String, Value>()? {
            out.insert(k, v);
        }
        Ok(Value::Obj(out))
    }
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Numeric view, for arithmetic and scoring. `None` when not numeric.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::I64(v) => Some(*v as f64),
            Value::U64(v) => Some(*v as f64),
            Value::F64(v) => Some(*v),
            Value::Date(v) => Some(*v as f64),
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::I64(v) => Some(*v),
            Value::U64(v) => i64::try_from(*v).ok(),
            Value::F64(v) => Some(*v as i64),
            Value::Date(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Length of an array; 1 for a present scalar; 0 for null.
    pub fn size(&self) -> usize {
        match self {
            Value::Null => 0,
            Value::Arr(a) => a.len(),
            _ => 1,
        }
    }

    /// Membership. A scalar contains only itself. Comparison is by `PartialEq`,
    /// so `I64(1)` does not equal `Str("1")`; callers needing the loose form
    /// coerce first.
    pub fn contains(&self, needle: &Value) -> bool {
        match self {
            Value::Arr(a) => a.iter().any(|v| v == needle),
            other => other == needle,
        }
    }

    /// View any value as a slice of values, so single and multi-valued fields
    /// are handled by one code path.
    pub fn iter_values(&self) -> std::slice::Iter<'_, Value> {
        match self {
            Value::Arr(a) => a.iter(),
            _ => std::slice::from_ref(self).iter(),
        }
    }
}

impl From<serde_json::Value> for Value {
    fn from(j: serde_json::Value) -> Self {
        use serde_json::Value as J;
        match j {
            J::Null => Value::Null,
            J::Bool(b) => Value::Bool(b),
            J::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Value::I64(i)
                } else if let Some(u) = n.as_u64() {
                    Value::U64(u)
                } else {
                    Value::F64(n.as_f64().unwrap_or(f64::NAN))
                }
            }
            J::String(s) => Value::Str(s),
            J::Array(a) => Value::Arr(a.into_iter().map(Value::from).collect()),
            J::Object(o) => Value::Obj(o.into_iter().map(|(k, v)| (k, Value::from(v))).collect()),
        }
    }
}

impl From<Value> for serde_json::Value {
    fn from(v: Value) -> Self {
        use serde_json::Value as J;
        match v {
            Value::Null => J::Null,
            Value::Bool(b) => J::Bool(b),
            Value::I64(i) => J::from(i),
            Value::U64(u) => J::from(u),
            Value::F64(f) => serde_json::Number::from_f64(f)
                .map(J::Number)
                .unwrap_or(J::Null),
            Value::Str(s) => J::String(s),
            Value::Date(d) => J::from(d),
            Value::Arr(a) => J::Array(a.into_iter().map(Into::into).collect()),
            Value::Obj(o) => J::Object(o.into_iter().map(|(k, v)| (k, v.into())).collect()),
        }
    }
}

#[cfg(test)]
mod deserialize_pins {
    //! What JSON turns into, pinned before the hand-written deserializers
    //! replaced `#[serde(untagged)]` and `#[serde(flatten)]`.
    //!
    //! These are not aspirational: each one was generated from the derived
    //! implementations and must keep passing unchanged. The surprising one is
    //! `Date`: it is a number on the wire and `I64` is tried first, so parsing
    //! never yields a `Date`. Anything that needs one builds it from the schema.
    use super::*;

    fn parse(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn scalars_land_on_the_same_variants_as_before() {
        assert_eq!(parse("null"), Value::Null);
        assert_eq!(parse("true"), Value::Bool(true));
        assert_eq!(parse("false"), Value::Bool(false));
        assert_eq!(parse("0"), Value::I64(0));
        assert_eq!(parse("-7"), Value::I64(-7));
        assert_eq!(parse("42"), Value::I64(42));
        assert_eq!(parse("1.5"), Value::F64(1.5));
        assert_eq!(parse("-0.25"), Value::F64(-0.25));
        assert_eq!(parse(r#""hi""#), Value::Str("hi".into()));
        assert_eq!(parse(r#""""#), Value::Str(String::new()));
    }

    #[test]
    fn an_integer_past_i64_becomes_u64_not_a_float() {
        // 2^63 does not fit an i64; the untagged order fell through to U64.
        assert_eq!(
            parse("9223372036854775808"),
            Value::U64(9_223_372_036_854_775_808)
        );
        assert_eq!(parse("9223372036854775807"), Value::I64(i64::MAX));
    }

    #[test]
    fn a_number_never_parses_as_a_date() {
        // `Date` is epoch millis and serialises as a number, but `I64` is tried
        // first, so nothing on the wire can produce one.
        assert_eq!(parse("1733875200000"), Value::I64(1_733_875_200_000));
    }

    #[test]
    fn containers_recurse() {
        assert_eq!(parse("[]"), Value::Arr(vec![]));
        assert_eq!(
            parse(r#"[1,"a",null,[true]]"#),
            Value::Arr(vec![
                Value::I64(1),
                Value::Str("a".into()),
                Value::Null,
                Value::Arr(vec![Value::Bool(true)]),
            ])
        );
        assert_eq!(parse("{}"), Value::Obj(BTreeMap::new()));
        let nested = parse(r#"{"b":{"c":2},"a":1}"#);
        let Value::Obj(m) = nested else {
            panic!("expected an object")
        };
        assert_eq!(m.get("a"), Some(&Value::I64(1)));
        assert_eq!(
            m.get("b"),
            Some(&Value::Obj(
                [("c".to_string(), Value::I64(2))].into_iter().collect()
            ))
        );
    }

    #[test]
    fn every_variant_round_trips_through_json() {
        // `Date` is the exception by design: it serialises as a number and comes
        // back as `I64`. Stated here so a change to that is a deliberate one.
        for v in [
            Value::Null,
            Value::Bool(true),
            Value::I64(-3),
            Value::U64(u64::MAX),
            Value::F64(0.5),
            Value::Str("x".into()),
            Value::Arr(vec![Value::I64(1)]),
            Value::Obj([("k".to_string(), Value::Null)].into_iter().collect()),
        ] {
            let json = serde_json::to_string(&v).unwrap();
            assert_eq!(parse(&json), v, "round trip of {v:?} through {json}");
        }
        let date = serde_json::to_string(&Value::Date(7)).unwrap();
        assert_eq!(date, "7");
        assert_eq!(parse(&date), Value::I64(7));
    }
}
