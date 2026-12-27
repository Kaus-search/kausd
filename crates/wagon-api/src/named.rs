//! Named query templates.
//!
//! A template holds the query, the ranking expression, the collapse and the sort.
//! Clients call `GET /v1/q/{name}?lang=te&boost=2` and never learn what ranking
//! the server is running, which is the point: ranking changes ship by
//! re-registering a template, not by releasing every client.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::RwLock;
use wagon_core::search::SearchRequest;
use wagon_core::{Result, Value, WagonError};

/// What `PUT /v1/q/{name}` stores.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NamedQuery {
    /// Taken from the path on registration.
    #[serde(default)]
    pub name: String,
    /// Index the template runs against. May also be set inside `template`.
    #[serde(default)]
    pub index: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Parameter values used when the caller does not supply one.
    #[serde(default)]
    pub defaults: BTreeMap<String, Value>,
    /// A `SearchRequest` as JSON, with `{{param}}` placeholders anywhere a string
    /// may appear. A string that is exactly `"{{p}}"` is replaced by the
    /// parameter's typed value; placeholders inside a longer string interpolate
    /// textually.
    pub template: serde_json::Value,
}

/// The registry. Optionally backed by a JSON file so templates survive a restart.
#[derive(Debug, Default)]
pub struct NamedQueries {
    inner: RwLock<BTreeMap<String, NamedQuery>>,
    path: Option<PathBuf>,
}

impl NamedQueries {
    pub fn new() -> Self {
        Self::default()
    }

    /// Back the registry with `path`, loading anything already there.
    pub fn with_file(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let inner = if path.exists() {
            let bytes = std::fs::read(&path)?;
            serde_json::from_slice(&bytes).map_err(|e| WagonError::Storage(e.to_string()))?
        } else {
            BTreeMap::new()
        };
        Ok(NamedQueries {
            inner: RwLock::new(inner),
            path: Some(path),
        })
    }

    pub fn put(&self, q: NamedQuery) -> Result<()> {
        if q.name.is_empty() {
            return Err(WagonError::BadRequest("named query needs a name".into()));
        }
        // Fail registration rather than first use when the template is not a
        // SearchRequest at all.
        validate(&q)?;
        // Held until the file is written: two registrations at once would
        // otherwise write it together, or the older of them last.
        let mut queries = self.inner.write().expect("named queries lock");
        queries.insert(q.name.clone(), q);
        self.persist(&queries)
    }

    pub fn get(&self, name: &str) -> Result<NamedQuery> {
        self.inner
            .read()
            .expect("named queries lock")
            .get(name)
            .cloned()
            // Not `DocNotFound`: both are 404s, but a client that cannot tell
            // "no such template" from "no such document" cannot tell a
            // deployment mistake from a data one.
            .ok_or_else(|| WagonError::QueryNotFound(name.to_string()))
    }

    pub fn list(&self) -> Vec<NamedQuery> {
        self.inner
            .read()
            .expect("named queries lock")
            .values()
            .cloned()
            .collect()
    }

    pub fn delete(&self, name: &str) -> Result<bool> {
        let mut queries = self.inner.write().expect("named queries lock");
        let removed = queries.remove(name).is_some();
        self.persist(&queries)?;
        Ok(removed)
    }

    fn persist(&self, queries: &BTreeMap<String, NamedQuery>) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            wagon_core::fsutil::create_dir_all(parent)?;
        }
        let bytes =
            serde_json::to_vec_pretty(queries).map_err(|e| WagonError::Storage(e.to_string()))?;
        // Every named query is in this one file, so half of it is none of them.
        wagon_core::fsutil::atomic_write(path, &bytes)
    }
}

/// Check the template deserialises as a `SearchRequest` once its defaults are
/// bound and any remaining placeholder is stood in for by a string. A typo in a
/// query type is then a 400 at registration rather than a surprise on the first
/// call.
fn validate(q: &NamedQuery) -> Result<()> {
    let mut probe = q.template.clone();
    substitute(&mut probe, &q.defaults, true)?;
    let obj = probe.as_object_mut().ok_or_else(|| {
        WagonError::BadRequest("named query template must be a search request object".into())
    })?;
    if !obj.contains_key("index") {
        let index = q
            .index
            .clone()
            .ok_or_else(|| WagonError::BadRequest("named query needs an index".into()))?;
        obj.insert("index".into(), serde_json::Value::String(index));
    }
    serde_json::from_value::<SearchRequest>(probe)
        .map(|_| ())
        .map_err(|e| {
            WagonError::BadRequest(format!(
                "named query template is not a search request: {e}. A parameter that is not a \
             string needs a `defaults` entry so the template can be checked here."
            ))
        })
}

/// `"{{name}}"` and nothing else.
fn whole_placeholder(s: &str) -> Option<&str> {
    let t = s.trim();
    let inner = t.strip_prefix("{{")?.strip_suffix("}}")?;
    (!inner.contains("{{") && !inner.contains("}}")).then(|| inner.trim())
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        Value::Null => String::new(),
        other => serde_json::Value::from(other.clone()).to_string(),
    }
}

/// Bind parameters into a template, producing a runnable `SearchRequest`.
///
/// Every placeholder must resolve, from the caller's parameters or the
/// template's defaults; an unbound one is a 400 rather than a silently empty
/// query.
pub fn bind(q: &NamedQuery, supplied: &BTreeMap<String, Value>) -> Result<SearchRequest> {
    let mut params = q.defaults.clone();
    params.extend(supplied.clone());

    let mut body = q.template.clone();
    substitute(&mut body, &params, false)?;

    let obj = body
        .as_object_mut()
        .ok_or_else(|| WagonError::BadRequest("named query template must be an object".into()))?;
    if !obj.contains_key("index") {
        let index = q
            .index
            .clone()
            .ok_or_else(|| WagonError::BadRequest("named query needs an index".into()))?;
        obj.insert("index".into(), serde_json::Value::String(index));
    }

    let mut req: SearchRequest = serde_json::from_value(body)
        .map_err(|e| WagonError::BadRequest(format!("named query did not bind: {e}")))?;

    // Everything the caller passed is visible to ranking expressions, which is
    // how a template keeps ranking server-side but still request-aware.
    for (k, v) in params {
        req.params.entry(k).or_insert(v);
    }
    Ok(req)
}

/// Replace placeholders in place. With `lenient`, an unbound parameter becomes
/// the string `"placeholder"` (validation); otherwise it is a 400 (binding).
fn substitute(
    v: &mut serde_json::Value,
    params: &BTreeMap<String, Value>,
    lenient: bool,
) -> Result<()> {
    match v {
        serde_json::Value::String(s) => {
            if let Some(name) = whole_placeholder(s) {
                match params.get(name) {
                    Some(bound) => *v = serde_json::Value::from(bound.clone()),
                    None if lenient => *v = serde_json::Value::String("placeholder".into()),
                    None => {
                        return Err(WagonError::BadRequest(format!(
                            "missing parameter {name:?}"
                        )))
                    }
                }
            } else if s.contains("{{") {
                let mut out = String::with_capacity(s.len());
                let mut rest = s.as_str();
                while let Some(start) = rest.find("{{") {
                    out.push_str(&rest[..start]);
                    let after = &rest[start + 2..];
                    let Some(end) = after.find("}}") else {
                        out.push_str(&rest[start..]);
                        rest = "";
                        break;
                    };
                    let name = after[..end].trim();
                    match params.get(name) {
                        Some(val) => out.push_str(&value_to_string(val)),
                        None if lenient => out.push_str("placeholder"),
                        None => {
                            return Err(WagonError::BadRequest(format!(
                                "missing parameter {name:?}"
                            )))
                        }
                    }
                    rest = &after[end + 2..];
                }
                out.push_str(rest);
                *s = out;
            }
        }
        serde_json::Value::Array(a) => {
            for item in a {
                substitute(item, params, lenient)?;
            }
        }
        serde_json::Value::Object(o) => {
            for item in o.values_mut() {
                substitute(item, params, lenient)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Query-string values arrive as strings; ranking expressions want numbers.
/// Parse the obvious cases and leave everything else a string.
pub fn parse_param(raw: &str) -> Value {
    if raw.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if raw.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if raw.eq_ignore_ascii_case("null") {
        return Value::Null;
    }
    if let Ok(i) = raw.parse::<i64>() {
        return Value::I64(i);
    }
    if let Ok(f) = raw.parse::<f64>() {
        if f.is_finite() {
            return Value::F64(f);
        }
    }
    Value::Str(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template() -> NamedQuery {
        NamedQuery {
            name: "feed".into(),
            index: Some("posts".into()),
            description: None,
            defaults: BTreeMap::from([
                ("lang".to_string(), Value::Str("en".into())),
                // A parameter that is not a string needs a default, so the
                // template can be type-checked at registration.
                ("size".to_string(), Value::I64(10)),
            ]),
            template: serde_json::json!({
                "query": {
                    "type": "bool",
                    "must": [{"type": "match", "field": "title", "text": "{{q}}"}],
                    "filter": [{"type": "term", "field": "lang", "value": "{{lang}}"}]
                },
                "size": "{{size}}"
            }),
        }
    }

    #[test]
    fn binds_typed_parameters() {
        let q = template();
        let supplied = BTreeMap::from([
            ("q".to_string(), Value::Str("hello".into())),
            ("size".to_string(), Value::I64(3)),
        ]);
        let req = bind(&q, &supplied).unwrap();
        assert_eq!(req.index, "posts");
        assert_eq!(req.size, 3);
        assert_eq!(req.params.get("lang"), Some(&Value::Str("en".into())));
    }

    #[test]
    fn unbound_parameter_is_a_bad_request() {
        let q = template();
        let err = bind(&q, &BTreeMap::new()).unwrap_err();
        assert_eq!(err.status_code(), 400);
    }

    #[test]
    fn parses_query_string_scalars() {
        assert_eq!(parse_param("12"), Value::I64(12));
        assert_eq!(parse_param("1.5"), Value::F64(1.5));
        assert_eq!(parse_param("true"), Value::Bool(true));
        assert_eq!(parse_param("te"), Value::Str("te".into()));
    }

    #[test]
    fn registry_round_trips_through_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q.json");
        let r = NamedQueries::with_file(&path).unwrap();
        r.put(template()).unwrap();
        let r2 = NamedQueries::with_file(&path).unwrap();
        assert_eq!(r2.get("feed").unwrap().name, "feed");
    }
}
