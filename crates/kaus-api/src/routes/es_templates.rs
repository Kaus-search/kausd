//! Index templates, for the Elasticsearch-compatible layer.
//!
//! An index template says what an index should look like before anybody has
//! created it. That matters for exactly one shape of workload, and it is the
//! one Kaus is most often pointed at: time-series indices that are born on a
//! schedule -- `logs-2024.01.01`, then `logs-2024.01.02` -- and that nobody is
//! going to hand-create at midnight. Every shipper that writes them assumes the
//! server already knows what a `logs-*` index means.
//!
//! Kaus otherwise refuses to create an index it was not asked for, and that
//! refusal is worth keeping: a typo in an index name should be a loud error
//! rather than an empty index nobody notices. A template is what makes the
//! difference. Someone has said in advance what an index of this name should
//! be, so creating one is following an instruction rather than guessing.
//!
//! Like aliases, templates are small, change rarely and are consulted on write
//! paths, so they live in memory behind a lock and are written through to one
//! JSON file beside `aliases.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use kaus_core::{IndexSchema, KausError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Stored {
    /// name -> the template body exactly as it was sent.
    templates: BTreeMap<String, Value>,
}

#[derive(Debug)]
pub struct Templates {
    state: RwLock<Stored>,
    /// Where to persist. `None` for an in-memory engine, where there is
    /// nowhere to persist to and nothing to survive.
    path: Option<PathBuf>,
}

/// What a template says an index should be.
#[derive(Debug, Clone)]
pub struct Applied {
    pub schema: IndexSchema,
    /// Aliases the template declares, and whether each takes the writes.
    pub aliases: Vec<(String, bool)>,
    /// Fields the mapping could not bring across exactly, in the shape
    /// `PUT /{index}` already reports them under `kaus_notes`.
    pub notes: Vec<Value>,
}

impl Templates {
    /// Load the templates recorded under `data_dir`, or start empty.
    pub fn load(data_dir: Option<&Path>) -> Self {
        let path = data_dir.map(|d| d.join("index_templates.json"));
        let state = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<Stored>(&b).ok())
            .unwrap_or_default();
        Templates {
            state: RwLock::new(state),
            path,
        }
    }

    /// Store a template under `name`, replacing any template of that name.
    pub fn put(&self, name: &str, body: Value) -> Result<()> {
        validate(name, &body)?;
        // Translated now as well as at use, so a template whose mappings Kaus
        // cannot represent is refused by whoever is registering it rather than
        // at the midnight when the first index matching it is written to and a
        // log shipper is the only thing awake to hear about it.
        apply(name, &body)?;
        let mut state = self.state.write().expect("templates lock");
        state.templates.insert(name.to_string(), body);
        self.persist(&state)
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        self.state
            .read()
            .expect("templates lock")
            .templates
            .get(name)
            .cloned()
    }

    pub fn all(&self) -> BTreeMap<String, Value> {
        self.state.read().expect("templates lock").templates.clone()
    }

    /// Forget a template. `false` if there was none of that name.
    pub fn delete(&self, name: &str) -> Result<bool> {
        let mut state = self.state.write().expect("templates lock");
        let had = state.templates.remove(name).is_some();
        if had {
            self.persist(&state)?;
        }
        Ok(had)
    }

    /// The template that governs an index of this name, if any.
    ///
    /// Highest `priority` wins, and a template with no `priority` is priority
    /// zero, which is what Elasticsearch does. Two templates that match the
    /// same name at the same priority are broken by name, the one that sorts
    /// first winning: Elasticsearch refuses to register the second such
    /// template at all, but refusing at write time would leave an index
    /// uncreatable until someone noticed, and an arbitrary-but-stable answer
    /// is the one that can be reasoned about afterwards.
    pub fn matching(&self, index: &str) -> Option<(String, Value)> {
        let state = self.state.read().expect("templates lock");
        state
            .templates
            .iter()
            .filter(|(_, body)| patterns_of(body).iter().any(|p| glob_matches(p, index)))
            // `BTreeMap` iterates by name, and `max_by_key` keeps the *last*
            // maximum, so the comparison carries the name reversed to make the
            // first-sorting name win a tie.
            .max_by_key(|(name, body)| (priority_of(body), std::cmp::Reverse((*name).clone())))
            .map(|(name, body)| (name.clone(), body.clone()))
    }

    fn persist(&self, state: &Stored) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let body = serde_json::to_vec_pretty(state)
            .map_err(|e| KausError::Internal(format!("cannot write index templates: {e}")))?;
        // Written beside the target and renamed, so a crash mid-write leaves
        // the previous set rather than half of this one.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &body)
            .map_err(|e| KausError::Internal(format!("cannot write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| KausError::Internal(format!("cannot rename {}: {e}", tmp.display())))?;
        Ok(())
    }
}

/// Refuse a template that cannot mean anything, at registration rather than at
/// the midnight when the first index matching it is written to.
fn validate(name: &str, body: &Value) -> Result<()> {
    if name.starts_with('_') {
        return Err(KausError::BadRequest(format!(
            "`{name}` cannot be a template name: a leading underscore is \
             reserved for Kaus's own paths"
        )));
    }
    let obj = body.as_object().ok_or_else(|| {
        KausError::BadRequest("an index template body must be a JSON object".into())
    })?;

    let patterns = obj.get("index_patterns").ok_or_else(|| {
        KausError::BadRequest(
            "an index template needs `index_patterns`, the names it governs: \
             [\"logs-*\"]"
                .into(),
        )
    })?;
    let patterns = patterns.as_array().ok_or_else(|| {
        KausError::BadRequest("`index_patterns` must be an array of name patterns".into())
    })?;
    if patterns.is_empty() {
        return Err(KausError::BadRequest(
            "`index_patterns` is empty, so this template would govern nothing. \
             Name at least one pattern, such as \"logs-*\""
                .into(),
        ));
    }
    for p in patterns {
        match p.as_str() {
            Some(s) if !s.is_empty() => {}
            _ => {
                return Err(KausError::BadRequest(
                    "every entry in `index_patterns` must be a non-empty string".into(),
                ))
            }
        }
    }

    if let Some(priority) = obj.get("priority") {
        match priority.as_i64() {
            Some(n) if n >= 0 => {}
            _ => {
                return Err(KausError::BadRequest(
                    "`priority` must be a whole number of zero or more; the \
                     highest-priority template matching an index wins"
                        .into(),
                ))
            }
        }
    }

    if let Some(t) = obj.get("template") {
        if !t.is_object() {
            return Err(KausError::BadRequest(
                "`template` must be an object holding `settings`, `mappings` \
                 and `aliases`"
                    .into(),
            ));
        }
    }
    Ok(())
}

fn patterns_of(body: &Value) -> Vec<&str> {
    body.get("index_patterns")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn priority_of(body: &Value) -> i64 {
    body.get("priority").and_then(Value::as_i64).unwrap_or(0)
}

/// Elasticsearch's index patterns, which are `*` and literal text and nothing
/// else. `?` is deliberately not a wildcard here, because it is not one there.
fn glob_matches(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    // No `*` at all: the whole name has to be the one literal.
    if parts.len() == 1 {
        return pattern == name;
    }
    let Some(rest) = name.strip_prefix(parts[0]) else {
        return false;
    };
    let mut rest = rest;
    for part in &parts[1..parts.len() - 1] {
        if part.is_empty() {
            continue;
        }
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    // The trailing literal must be where the name ends, and must not overlap
    // what the leading literals have already consumed.
    let tail = parts[parts.len() - 1];
    rest.len() >= tail.len() && rest.ends_with(tail)
}

/// Turn a template into the index it describes.
///
/// The mapping goes through the same translator `PUT /{index}` uses, so a
/// template and a hand-written create body make the same decisions about what
/// each Elasticsearch type means -- there is no second opinion about `text`
/// here to drift away from the first.
pub fn apply(index: &str, body: &Value) -> Result<Applied> {
    let template = body.get("template").cloned().unwrap_or_else(|| json!({}));

    let id_field = template
        .get("kaus")
        .and_then(|k| k.get("id_field"))
        .and_then(Value::as_str)
        .unwrap_or("id")
        .to_string();

    // `translate` reads a create-index body, so the template's two halves are
    // handed to it in the shape it already knows. A template that names no
    // mappings still produces an index -- the id field and whatever the
    // documents turn out to carry -- which is the point of one that only sets
    // a shard count.
    let mut for_translation = json!({
        "mappings": template
            .get("mappings")
            .cloned()
            .unwrap_or_else(|| json!({"properties": {}})),
    });
    if let Some(settings) = template.get("settings") {
        for_translation["settings"] = settings.clone();
    }
    if for_translation["mappings"].get("properties").is_none() {
        for_translation["mappings"]["properties"] = json!({});
    }

    let translation = kaus_schema::opensearch::translate(index, &id_field, &for_translation)
        .map_err(|e| KausError::BadRequest(format!("cannot translate the template: {e}")))?;

    let mut schema = translation.schema;

    // Kaus routes on a field and Elasticsearch routes on a value carried in
    // the query string, so there is nothing in a standard template to read
    // this from. It lives under `kaus` for the same reason `id_field` does:
    // named so it cannot be mistaken for something Elasticsearch defines.
    if let Some(field) = template
        .get("kaus")
        .and_then(|k| k.get("routing_field"))
        .and_then(Value::as_str)
    {
        if !schema.fields.iter().any(|f| f.name == field) {
            return Err(KausError::BadRequest(format!(
                "this template routes on `{field}`, which its mappings do not \
                 declare. A routing field decides which shard every document \
                 lands on, so it cannot be one that may never arrive: declare \
                 it in the template's mappings"
            )));
        }
        schema.routing_field = Some(field.to_string());
    }

    // Which machine holds which shard. An Elasticsearch template has nowhere
    // to say this -- allocation there is the cluster's business -- but an
    // index born from a template on a Kaus cluster still has to land on the
    // same nodes as the one before it, or a rolled-over series would quietly
    // stop being distributed.
    if let Some(nodes) = template.get("kaus").and_then(|k| k.get("shard_nodes")) {
        schema.shard_nodes = Some(serde_json::from_value(nodes.clone()).map_err(|e| {
            KausError::BadRequest(format!(
                "this template's `shard_nodes` is not a placement: {e}. Give one \
                 node per shard, or a list of copies per shard with the primary \
                 first"
            ))
        })?);
    }

    let aliases = template
        .get("aliases")
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .map(|(alias, spec)| {
                    let write = spec
                        .get("is_write_index")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    (alias.clone(), write)
                })
                .collect()
        })
        .unwrap_or_default();

    let notes: Vec<Value> = translation
        .unsupported
        .iter()
        .map(|u| json!({"field": u.field, "type": u.source_type, "dropped": true, "reason": u.reason}))
        .chain(translation.approximations.iter().map(|u| {
            json!({"field": u.field, "type": u.source_type, "dropped": false, "reason": u.reason})
        }))
        .collect();

    Ok(Applied {
        schema,
        aliases,
        notes,
    })
}

#[cfg(test)]
mod tests;
