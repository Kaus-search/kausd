//! Index aliases, for the Elasticsearch-compatible layer.
//!
//! Wagon has no aliases of its own: an index is named once and searched by that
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

use serde::{Deserialize, Serialize};
use wagon_core::{Result, WagonError};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Stored {
    /// alias -> the indices it points at.
    aliases: BTreeMap<String, Vec<String>>,
    /// alias -> the one of those indices that takes the writes.
    ///
    /// Absent from a file written before rollover existed, which is why it
    /// defaults rather than being required: an alias over a single index
    /// needs no write index to be writable, so every file already on disk
    /// keeps meaning exactly what it meant.
    #[serde(default)]
    write_indices: BTreeMap<String, String>,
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
    ///
    /// An alias over several indices has one of them marked as its write
    /// index, and that is where a write goes. Reads still fan out over all of
    /// them; it is only writing that needs one answer, which is why the mark
    /// exists at all.
    pub fn resolve_one(&self, name: &str) -> Result<String> {
        if let Some(index) = self.write_index(name) {
            return Ok(index);
        }
        let mut targets = self.resolve(name);
        match targets.len() {
            1 => Ok(targets.remove(0)),
            n => Err(WagonError::BadRequest(format!(
                "`{name}` is an alias for {n} indices, so there is no one index to \
                 write to. Point it at a single index, name the index directly, or \
                 mark one of them with `\"is_write_index\": true`"
            ))),
        }
    }

    /// The index an alias sends its writes to, if one is marked.
    ///
    /// A mark naming an index the alias no longer points at is ignored rather
    /// than returned: `apply` clears it, but a file hand-edited between
    /// restarts could still carry one, and answering with an index that is not
    /// in the alias would send writes somewhere nothing reads.
    pub fn write_index(&self, alias: &str) -> Option<String> {
        let state = self.state.read().expect("aliases lock");
        let marked = state.write_indices.get(alias)?;
        let targets = state.aliases.get(alias)?;
        targets.iter().find(|t| *t == marked).cloned()
    }

    /// Every alias's write index.
    pub fn write_indices(&self) -> BTreeMap<String, String> {
        self.state
            .read()
            .expect("aliases lock")
            .write_indices
            .clone()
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
                AliasAction::Add {
                    index,
                    alias,
                    is_write_index,
                } => {
                    if alias == index {
                        return Err(WagonError::BadRequest(format!(
                            "an alias cannot have the same name as its index (`{alias}`)"
                        )));
                    }
                    let targets = next.aliases.entry(alias.clone()).or_default();
                    if !targets.contains(index) {
                        targets.push(index.clone());
                    }
                    match is_write_index {
                        // An alias has at most one write index, so marking one
                        // unmarks whichever held it. That is what makes a
                        // rollover a single action rather than two that a
                        // reader could land between.
                        Some(true) => {
                            next.write_indices.insert(alias.clone(), index.clone());
                        }
                        Some(false) if next.write_indices.get(alias) == Some(index) => {
                            next.write_indices.remove(alias);
                        }
                        Some(false) | None => {}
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
        // A mark that no longer names one of the alias's indices is dropped
        // here rather than at each arm above, so that however the targets
        // changed, nothing is left pointing writes at an index the alias does
        // not cover.
        next.write_indices.retain(|alias, index| {
            next.aliases
                .get(alias)
                .is_some_and(|targets| targets.iter().any(|t| t == index))
        });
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
            .map_err(|e| WagonError::Internal(format!("cannot write aliases: {e}")))?;
        // Written beside the target and renamed, so a crash mid-write leaves the
        // previous mapping rather than half of this one.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &body)
            .map_err(|e| WagonError::Internal(format!("cannot write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| WagonError::Internal(format!("cannot rename {}: {e}", tmp.display())))?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasAction {
    Add {
        index: String,
        alias: String,
        /// `Some(true)` makes this the index the alias writes to, `Some(false)`
        /// gives up that mark, and `None` -- what an ordinary `add` sends --
        /// leaves whatever was there alone, so adding a second index to an
        /// alias does not silently move its writes.
        is_write_index: Option<bool>,
    },
    Remove {
        index: String,
        alias: String,
    },
    RemoveIndex {
        index: String,
    },
}

impl AliasAction {
    /// An `add` that says nothing about which index takes the writes.
    pub fn add(index: impl Into<String>, alias: impl Into<String>) -> AliasAction {
        AliasAction::Add {
            index: index.into(),
            alias: alias.into(),
            is_write_index: None,
        }
    }

    /// An `add` that moves the alias's writes onto this index.
    pub fn add_write(index: impl Into<String>, alias: impl Into<String>) -> AliasAction {
        AliasAction::Add {
            index: index.into(),
            alias: alias.into(),
            is_write_index: Some(true),
        }
    }
}

/// Read the `actions` of a `POST /_aliases` body.
pub fn parse_actions(body: &serde_json::Value) -> Result<Vec<AliasAction>> {
    let actions = body
        .get("actions")
        .and_then(|a| a.as_array())
        .ok_or_else(|| WagonError::BadRequest("`_aliases` needs an `actions` array".into()))?;

    let mut out = Vec::new();
    for action in actions {
        let obj = action
            .as_object()
            .ok_or_else(|| WagonError::BadRequest("each alias action must be an object".into()))?;
        let (kind, spec) = obj
            .iter()
            .next()
            .ok_or_else(|| WagonError::BadRequest("an alias action names nothing".into()))?;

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

        // Which index of an alias takes the writes. Only meaningful on `add`,
        // and only when it is said: an `add` that is silent about it must not
        // move the writes of an alias that already has a write index.
        let is_write_index = spec.get("is_write_index").and_then(|v| v.as_bool());
        if is_write_index == Some(true) && indices.len() > 1 {
            return Err(WagonError::BadRequest(
                "`is_write_index` marks the one index an alias writes to, so it \
                 cannot be given for several indices at once"
                    .into(),
            ));
        }

        match kind.as_str() {
            "add" | "remove" => {
                if indices.is_empty() || aliases.is_empty() {
                    return Err(WagonError::BadRequest(format!(
                        "an alias `{kind}` needs both an index and an alias"
                    )));
                }
                for i in &indices {
                    for a in &aliases {
                        out.push(if kind == "add" {
                            AliasAction::Add {
                                index: i.clone(),
                                alias: a.clone(),
                                is_write_index,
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
                return Err(WagonError::BadRequest(format!(
                    "`{other}` is not an alias action; Wagon takes add, remove and \
                     remove_index"
                )))
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
