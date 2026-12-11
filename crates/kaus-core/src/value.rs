//! The dynamic value type crossing every boundary.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A field value.
///
/// `Null` is a real inhabited value, distinct from an absent field. Comparison
/// semantics around it are defined by `kaus-expr` and are migration-critical:
/// systems moving off another engine depend on matching how it treated missing
/// fields, so this is never silently coerced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
