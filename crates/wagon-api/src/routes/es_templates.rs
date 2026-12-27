//! Index templates, for the Elasticsearch-compatible layer.
//!
//! An index template says what an index should look like before anybody has
//! created it. That matters for exactly one shape of workload, and it is the
//! one Wagon is most often pointed at: time-series indices that are born on a
//! schedule -- `logs-2024.01.01`, then `logs-2024.01.02` -- and that nobody is
//! going to hand-create at midnight. Every shipper that writes them assumes the
//! server already knows what a `logs-*` index means.
//!
//! Wagon otherwise refuses to create an index it was not asked for, and that
//! refusal is worth keeping: a typo in an index name should be a loud error
//! rather than an empty index nobody notices. A template is what makes the
//! difference. Someone has said in advance what an index of this name should
//! be, so creating one is following an instruction rather than guessing.
//!
//! Templates for different series tend to say the same things: the same three
//! fields, the same shard count. Those can be registered once as *component*
//! templates, and an index template names the ones it is composed of. The
//! merging happens when an index is made, so changing a part changes every
//! index born afterwards and none born before.
//!
//! Like aliases, templates are small, change rarely and are consulted on write
//! paths, so they live in memory behind a lock and are written through to one
//! JSON file beside `aliases.json`.

use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use wagon_core::{IndexSchema, Result, WagonError};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Stored {
    /// name -> the template body exactly as it was sent.
    templates: BTreeMap<String, Value>,
    /// name -> a part that templates are composed of. Absent from a file
    /// written before there were any.
    #[serde(default)]
    components: BTreeMap<String, Value>,
}

impl Stored {
    /// Templates written before the project was renamed keep Wagon's own
    /// settings under `kaus`, which nothing below here looks for.
    fn with_current_names(mut self) -> Self {
        self.templates
            .values_mut()
            .chain(self.components.values_mut())
            .for_each(current_names);
        self
    }
}

fn current_names(body: &mut Value) {
    if let Some(template) = body.get_mut("template") {
        wagon_core::former_name::rename_extension(template);
    }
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
    /// `PUT /{index}` already reports them under `wagon_notes`.
    pub notes: Vec<Value>,
}

impl Templates {
    /// Load the templates recorded under `data_dir`, or start empty.
    pub fn load(data_dir: Option<&Path>) -> Self {
        let path = data_dir.map(|d| d.join("index_templates.json"));
        let state = path
            .as_ref()
            .and_then(|p| {
                wagon_core::fsutil::read_json::<Stored>(p).unwrap_or_else(|e| {
                    tracing::error!(error = %e, "starting without any index templates");
                    None
                })
            })
            .map(Stored::with_current_names)
            .unwrap_or_default();
        Templates {
            state: RwLock::new(state),
            path,
        }
    }

    /// Store a template under `name`, replacing any template of that name.
    pub fn put(&self, name: &str, mut body: Value) -> Result<()> {
        current_names(&mut body);
        validate(name, &body)?;
        // Translated now as well as at use, so a template whose mappings Wagon
        // cannot represent is refused by whoever is registering it rather than
        // at the midnight when the first index matching it is written to and a
        // log shipper is the only thing awake to hear about it.
        let mut state = self.state.write();
        let absent = missing_parts(&state, &body);
        if !absent.is_empty() {
            return Err(WagonError::BadRequest(format!(
                "`composed_of` names component templates that do not exist: {}. \
                 Register them first, or list the ones that may be absent under \
                 `ignore_missing_component_templates`",
                absent.join(", ")
            )));
        }
        apply(name, &composed(&state, &body))?;
        state.templates.insert(name.to_string(), body);
        self.persist(&state)
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        self.state.read().templates.get(name).cloned()
    }

    pub fn all(&self) -> BTreeMap<String, Value> {
        self.state.read().templates.clone()
    }

    /// Forget a template. `false` if there was none of that name.
    pub fn delete(&self, name: &str) -> Result<bool> {
        let mut state = self.state.write();
        let had = state.templates.remove(name).is_some();
        if had {
            self.persist(&state)?;
        }
        Ok(had)
    }

    /// Store a component template, replacing any of that name.
    ///
    /// Every index template built on it is checked with the new part in place.
    /// The next index one of them creates is made from it, and a part that
    /// breaks one should be refused here rather than then.
    pub fn put_component(&self, name: &str, mut body: Value) -> Result<()> {
        current_names(&mut body);
        validate_component(name, &body)?;
        let mut alone = body.clone();
        if let Some(template) = alone.get_mut("template").and_then(Value::as_object_mut) {
            // Placement and routing may refer to fields and shards that
            // another part declares, so they are only checked in company.
            template.remove("wagon");
        }
        apply(name, &alone)?;

        let mut state = self.state.write();
        let mut next = state.clone();
        next.components.insert(name.to_string(), body);
        for (user, template) in &next.templates {
            if parts_of(template).contains(&name) {
                apply(user, &composed(&next, template)).map_err(|e| {
                    WagonError::BadRequest(format!(
                        "this would break index template `{user}`, which is composed of \
                         `{name}`: {e}"
                    ))
                })?;
            }
        }
        self.persist(&next)?;
        *state = next;
        Ok(())
    }

    pub fn component(&self, name: &str) -> Option<Value> {
        let state = self.state.read();
        state.components.get(name).cloned()
    }

    pub fn components(&self) -> BTreeMap<String, Value> {
        self.state.read().components.clone()
    }

    /// Forget a component template. `false` if there was none of that name, and
    /// an error while an index template still needs it.
    pub fn delete_component(&self, name: &str) -> Result<bool> {
        let mut state = self.state.write();
        if !state.components.contains_key(name) {
            return Ok(false);
        }
        let users: Vec<&str> = state
            .templates
            .iter()
            .filter(|(_, t)| parts_of(t).contains(&name) && !may_be_missing(t).contains(&name))
            .map(|(user, _)| user.as_str())
            .collect();
        if !users.is_empty() {
            return Err(WagonError::BadRequest(format!(
                "component template `{name}` is still used by: {}",
                users.join(", ")
            )));
        }
        state.components.remove(name);
        self.persist(&state)?;
        Ok(true)
    }

    /// The template that governs an index of this name, if any, with the parts
    /// it is composed of already merged in.
    ///
    /// Highest `priority` wins, and a template with no `priority` is priority
    /// zero, which is what Elasticsearch does. Two templates that match the
    /// same name at the same priority are broken by name, the one that sorts
    /// first winning: Elasticsearch refuses to register the second such
    /// template at all, but refusing at write time would leave an index
    /// uncreatable until someone noticed, and an arbitrary-but-stable answer
    /// is the one that can be reasoned about afterwards.
    pub fn matching(&self, index: &str) -> Option<(String, Value)> {
        let state = self.state.read();
        state
            .templates
            .iter()
            .filter(|(_, body)| patterns_of(body).iter().any(|p| glob_matches(p, index)))
            // `BTreeMap` iterates by name, and `max_by_key` keeps the *last*
            // maximum, so the comparison carries the name reversed to make the
            // first-sorting name win a tie.
            .max_by_key(|(name, body)| (priority_of(body), std::cmp::Reverse((*name).clone())))
            .map(|(name, body)| (name.clone(), composed(&state, body)))
    }

    fn persist(&self, state: &Stored) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let body = serde_json::to_vec_pretty(state)
            .map_err(|e| WagonError::Internal(format!("cannot write index templates: {e}")))?;
        wagon_core::fsutil::atomic_write(path, &body)
            .map_err(|e| WagonError::Internal(format!("cannot write {}: {e}", path.display())))
    }
}

fn strings<'a>(body: &'a Value, key: &str) -> Vec<&'a str> {
    body.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// The component templates this one is made from, in the order they apply.
fn parts_of(body: &Value) -> Vec<&str> {
    strings(body, "composed_of")
}

fn may_be_missing(body: &Value) -> Vec<&str> {
    strings(body, "ignore_missing_component_templates")
}

fn missing_parts<'a>(state: &Stored, body: &'a Value) -> Vec<&'a str> {
    let excused = may_be_missing(body);
    parts_of(body)
        .into_iter()
        .filter(|p| !state.components.contains_key(*p) && !excused.contains(p))
        .collect()
}

/// A template with its parts merged in: each in the order `composed_of` lists
/// them, a later one winning, and the template's own words last of all.
fn composed(state: &Stored, body: &Value) -> Value {
    let parts = parts_of(body);
    if parts.is_empty() {
        return body.clone();
    }
    let mut merged = json!({});
    let layers = parts
        .into_iter()
        .filter_map(|p| state.components.get(p))
        .chain(std::iter::once(body))
        .filter_map(|layer| layer.get("template"));
    for layer in layers {
        lay_over(&mut merged, layer);
    }
    let mut out = body.clone();
    out["template"] = merged;
    out
}

/// Lay one `template` object over what the parts before it came to.
fn lay_over(merged: &mut Value, layer: &Value) {
    let Some(layer) = layer.as_object() else {
        return;
    };
    for (key, value) in layer {
        match key.as_str() {
            // One spelling first, or `number_of_shards` in one part and
            // `index.number_of_shards` in the next would both survive.
            "settings" => wagon_schema::opensearch::merge(
                &mut merged["settings"],
                wagon_schema::opensearch::index_settings(value),
            ),
            "mappings" => lay_mappings(&mut merged["mappings"], value),
            // By name: an alias or a `wagon` setting defined twice is the later
            // one whole, not a mixture of two.
            _ => match (merged[key].as_object_mut(), value.as_object()) {
                (Some(base), Some(over)) => {
                    base.extend(over.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
                _ => merged[key] = value.clone(),
            },
        }
    }
}

/// Mappings merge through their objects, down to the fields, and a field
/// defined twice is the later definition whole. Mixing the options of two
/// definitions would make a field neither part describes.
fn lay_mappings(base: &mut Value, over: &Value) {
    let (Some(from), true) = (over.as_object(), base.is_object()) else {
        *base = over.clone();
        return;
    };
    for (key, value) in from {
        if key != "properties" || !base["properties"].is_object() {
            base[key] = value.clone();
            continue;
        }
        for (field, spec) in value.as_object().into_iter().flatten() {
            let existing = &mut base["properties"][field];
            let both_objects =
                existing.get("properties").is_some() && spec.get("properties").is_some();
            if both_objects {
                lay_mappings(existing, spec);
            } else {
                *existing = spec.clone();
            }
        }
    }
}

fn validate_component(name: &str, body: &Value) -> Result<()> {
    if name.starts_with('_') {
        return Err(WagonError::BadRequest(format!(
            "`{name}` cannot be a component template name: a leading underscore is \
             reserved for Wagon's own paths"
        )));
    }
    if let Some(template) = body.get("template") {
        validate_parts(template)?;
    }
    if !body.get("template").is_some_and(Value::is_object) {
        return Err(WagonError::BadRequest(
            "a component template needs `template`, an object holding `settings`, \
             `mappings` and `aliases`"
                .into(),
        ));
    }
    // Which indices it reaches is the index template's to say. Accepting these
    // here would look like it had been said.
    for key in ["index_patterns", "composed_of", "priority"] {
        if body.get(key).is_some() {
            return Err(WagonError::BadRequest(format!(
                "`{key}` belongs to an index template, not to a component template"
            )));
        }
    }
    Ok(())
}

/// Refuse a template that cannot mean anything, at registration rather than at
/// the midnight when the first index matching it is written to.
fn validate(name: &str, body: &Value) -> Result<()> {
    if name.starts_with('_') {
        return Err(WagonError::BadRequest(format!(
            "`{name}` cannot be a template name: a leading underscore is \
             reserved for Wagon's own paths"
        )));
    }
    let obj = body.as_object().ok_or_else(|| {
        WagonError::BadRequest("an index template body must be a JSON object".into())
    })?;

    let patterns = obj.get("index_patterns").ok_or_else(|| {
        WagonError::BadRequest(
            "an index template needs `index_patterns`, the names it governs: \
             [\"logs-*\"]"
                .into(),
        )
    })?;
    let patterns = patterns.as_array().ok_or_else(|| {
        WagonError::BadRequest("`index_patterns` must be an array of name patterns".into())
    })?;
    if patterns.is_empty() {
        return Err(WagonError::BadRequest(
            "`index_patterns` is empty, so this template would govern nothing. \
             Name at least one pattern, such as \"logs-*\""
                .into(),
        ));
    }
    for p in patterns {
        match p.as_str() {
            Some(s) if !s.is_empty() => {}
            _ => {
                return Err(WagonError::BadRequest(
                    "every entry in `index_patterns` must be a non-empty string".into(),
                ))
            }
        }
    }

    if let Some(priority) = obj.get("priority") {
        match priority.as_i64() {
            Some(n) if n >= 0 => {}
            _ => {
                return Err(WagonError::BadRequest(
                    "`priority` must be a whole number of zero or more; the \
                     highest-priority template matching an index wins"
                        .into(),
                ))
            }
        }
    }

    for key in ["composed_of", "ignore_missing_component_templates"] {
        let names = obj.get(key).map(|v| {
            v.as_array()
                .is_some_and(|a| a.iter().all(|n| n.as_str().is_some_and(|s| !s.is_empty())))
        });
        if names == Some(false) {
            return Err(WagonError::BadRequest(format!(
                "`{key}` must be an array of component template names"
            )));
        }
    }

    if let Some(t) = obj.get("template") {
        if !t.is_object() {
            return Err(WagonError::BadRequest(
                "`template` must be an object holding `settings`, `mappings` \
                 and `aliases`"
                    .into(),
            ));
        }
        validate_parts(t)?;
    }
    Ok(())
}

/// Each part of a `template` is merged and translated as an object.
fn validate_parts(template: &Value) -> Result<()> {
    for key in ["settings", "mappings", "aliases", "wagon"] {
        if template.get(key).is_some_and(|part| !part.is_object()) {
            return Err(WagonError::BadRequest(format!(
                "`template.{key}` must be an object"
            )));
        }
    }
    Ok(())
}

fn patterns_of(body: &Value) -> Vec<&str> {
    strings(body, "index_patterns")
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
        .get("wagon")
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
    // One stored by a version that did not look.
    validate_parts(&template)?;
    if for_translation["mappings"].get("properties").is_none() {
        for_translation["mappings"]["properties"] = json!({});
    }

    let translation = wagon_schema::opensearch::translate(index, &id_field, &for_translation)
        .map_err(|e| WagonError::BadRequest(format!("cannot translate the template: {e}")))?;

    let mut schema = translation.schema;

    // Wagon routes on a field and Elasticsearch routes on a value carried in
    // the query string, so there is nothing in a standard template to read
    // this from. It lives under `wagon` for the same reason `id_field` does:
    // named so it cannot be mistaken for something Elasticsearch defines.
    if let Some(field) = template
        .get("wagon")
        .and_then(|k| k.get("routing_field"))
        .and_then(Value::as_str)
    {
        if !schema.fields.iter().any(|f| f.name == field) {
            return Err(WagonError::BadRequest(format!(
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
    // index born from a template on a Wagon cluster still has to land on the
    // same nodes as the one before it, or a rolled-over series would quietly
    // stop being distributed.
    if let Some(nodes) = template.get("wagon").and_then(|k| k.get("shard_nodes")) {
        schema.shard_nodes = Some(serde_json::from_value(nodes.clone()).map_err(|e| {
            WagonError::BadRequest(format!(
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
