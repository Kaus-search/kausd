//! Index aliases, for the Elasticsearch-compatible layer.
//!
//! Kaus has no aliases of its own: an index is named once and searched by that
//! name. Elasticsearch clients lean on them hard, though, and for one reason
//! above all -- reindexing without downtime. The pattern is always the same:
//! build `things_20260101120000` beside the live index, fill it, then atomically
//! point the alias `things` at the new one and delete the old. Without aliases a
//! reindex means a window where searches hit a half-filled index, which is why
//! this exists rather than being left to the caller.
//!
//! The mapping is small, changes rarely, and is read on nearly every request, so
//! it lives in memory behind a lock and is written through to one JSON file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use kaus_core::{KausError, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Stored {
    /// alias -> the indices it points at.
    aliases: BTreeMap<String, Vec<String>>,
}

#[derive(Debug)]
pub struct Aliases {
    state: RwLock<Stored>,
    /// Where to persist. `None` for an in-memory engine, where there is nowhere
    /// to persist to and nothing to survive.
    path: Option<PathBuf>,
}

impl Aliases {
    /// Load the aliases recorded under `data_dir`, or start empty.
    pub fn load(data_dir: Option<&Path>) -> Self {
        let path = data_dir.map(|d| d.join("aliases.json"));
        let state = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<Stored>(&b).ok())
            .unwrap_or_default();
        Aliases {
            state: RwLock::new(state),
            path,
        }
    }

    /// Resolve a name to the index to act on.
    ///
    /// A name that is an alias resolves to what it points at; anything else is
    /// taken to be an index name as given. An alias pointing at several indices
    /// cannot be written through, so that case is refused when it matters rather
    /// than silently picking one.
    pub fn resolve(&self, name: &str) -> Vec<String> {
        let state = self.state.read().expect("aliases lock");
        match state.aliases.get(name) {
            Some(targets) if !targets.is_empty() => targets.clone(),
            _ => vec![name.to_string()],
        }
    }

    /// The single index a name resolves to, for a write.
    pub fn resolve_one(&self, name: &str) -> Result<String> {
        let mut targets = self.resolve(name);
        match targets.len() {
            1 => Ok(targets.remove(0)),
            n => Err(KausError::BadRequest(format!(
                "`{name}` is an alias for {n} indices, so there is no one index to \
                 write to. Point it at a single index, or name the index directly"
            ))),
        }
    }

    pub fn is_alias(&self, name: &str) -> bool {
        self.state
            .read()
            .expect("aliases lock")
            .aliases
            .contains_key(name)
    }

    /// Every alias, with what it points at.
    pub fn all(&self) -> BTreeMap<String, Vec<String>> {
        self.state.read().expect("aliases lock").aliases.clone()
    }

    /// The aliases that point at `index`.
    pub fn for_index(&self, index: &str) -> Vec<String> {
        self.state
            .read()
            .expect("aliases lock")
            .aliases
            .iter()
            .filter(|(_, targets)| targets.iter().any(|t| t == index))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Apply a list of actions as one atomic change.
    ///
    /// Atomicity is the entire point of the `_aliases` endpoint: a reindex
    /// removes the old target and adds the new one in a single call precisely so
    /// that no search can land in between and find nothing.
    pub fn apply(&self, actions: &[AliasAction]) -> Result<()> {
        let mut state = self.state.write().expect("aliases lock");
        let mut next = state.clone();
        for action in actions {
            match action {
                AliasAction::Add { index, alias } => {
                    if alias == index {
                        return Err(KausError::BadRequest(format!(
                            "an alias cannot have the same name as its index (`{alias}`)"
                        )));
                    }
                    let targets = next.aliases.entry(alias.clone()).or_default();
                    if !targets.contains(index) {
                        targets.push(index.clone());
                    }
                }
                AliasAction::Remove { index, alias } => {
                    if let Some(targets) = next.aliases.get_mut(alias) {
                        targets.retain(|t| t != index);
                        if targets.is_empty() {
                            next.aliases.remove(alias);
                        }
                    }
                }
                AliasAction::RemoveIndex { index } => {
                    // Elasticsearch's `remove_index` deletes the index itself.
                    // Only the alias bookkeeping belongs here; the caller does the
                    // deleting, because this type must not reach the engine.
                    for targets in next.aliases.values_mut() {
                        targets.retain(|t| t != index);
                    }
                    next.aliases.retain(|_, t| !t.is_empty());
                }
            }
        }
        *state = next;
        self.persist(&state)
    }

    /// Forget every alias pointing at an index that has been deleted.
    pub fn drop_index(&self, index: &str) -> Result<()> {
        self.apply(&[AliasAction::RemoveIndex {
            index: index.to_string(),
        }])
    }

    fn persist(&self, state: &Stored) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let body = serde_json::to_vec_pretty(state)
            .map_err(|e| KausError::Internal(format!("cannot write aliases: {e}")))?;
        // Written beside the target and renamed, so a crash mid-write leaves the
        // previous mapping rather than half of this one.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &body)
            .map_err(|e| KausError::Internal(format!("cannot write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| KausError::Internal(format!("cannot rename {}: {e}", tmp.display())))?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasAction {
    Add { index: String, alias: String },
    Remove { index: String, alias: String },
    RemoveIndex { index: String },
}

/// Read the `actions` of a `POST /_aliases` body.
pub fn parse_actions(body: &serde_json::Value) -> Result<Vec<AliasAction>> {
    let actions = body
        .get("actions")
        .and_then(|a| a.as_array())
        .ok_or_else(|| KausError::BadRequest("`_aliases` needs an `actions` array".into()))?;

    let mut out = Vec::new();
    for action in actions {
        let obj = action
            .as_object()
            .ok_or_else(|| KausError::BadRequest("each alias action must be an object".into()))?;
        let (kind, spec) = obj
            .iter()
            .next()
            .ok_or_else(|| KausError::BadRequest("an alias action names nothing".into()))?;

        let index = spec.get("index").and_then(|v| v.as_str());
        let alias = spec.get("alias").and_then(|v| v.as_str());
        // Elasticsearch also takes `indices` and `aliases` as arrays.
        let indices: Vec<String> = match spec.get("indices").and_then(|v| v.as_array()) {
            Some(a) => a
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect(),
            None => index.map(|i| vec![i.to_string()]).unwrap_or_default(),
        };
        let aliases: Vec<String> = match spec.get("aliases").and_then(|v| v.as_array()) {
            Some(a) => a
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect(),
            None => alias.map(|a| vec![a.to_string()]).unwrap_or_default(),
        };

        match kind.as_str() {
            "add" | "remove" => {
                if indices.is_empty() || aliases.is_empty() {
                    return Err(KausError::BadRequest(format!(
                        "an alias `{kind}` needs both an index and an alias"
                    )));
                }
                for i in &indices {
                    for a in &aliases {
                        out.push(if kind == "add" {
                            AliasAction::Add {
                                index: i.clone(),
                                alias: a.clone(),
                            }
                        } else {
                            AliasAction::Remove {
                                index: i.clone(),
                                alias: a.clone(),
                            }
                        });
                    }
                }
            }
            "remove_index" => {
                for i in &indices {
                    out.push(AliasAction::RemoveIndex { index: i.clone() });
                }
            }
            other => {
                return Err(KausError::BadRequest(format!(
                    "`{other}` is not an alias action; Kaus takes add, remove and \
                     remove_index"
                )))
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
