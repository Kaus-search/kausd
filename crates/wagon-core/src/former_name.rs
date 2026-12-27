//! What this project was called before it was Wagon, where that still matters.
//!
//! It was Kaus, and its server `kausd`, up to 1.7. A deployment upgraded from
//! one of those has settings in `KAUS_*` variables and index templates on disk
//! with a `kaus` object in them. Neither would fail under a build that only
//! knew the new names. The server would start on defaults, in an empty data
//! directory, and an index made from an old template would lose its placement,
//! so both are read here.

use serde_json::Value;

const OLD_ENV: &str = "KAUS_";
const NEW_ENV: &str = "WAGON_";

/// The key Wagon's own settings live under in an Elasticsearch-shaped body.
pub const EXTENSION_KEY: &str = "wagon";
const OLD_EXTENSION_KEY: &str = "kaus";

/// Copy every `KAUS_*` variable to its `WAGON_*` name, unless that is set.
///
/// Returns the old names it used, for the caller to warn about. Call it before
/// anything starts a thread: changing the environment while another thread
/// reads it is undefined behaviour on most platforms.
pub fn adopt_old_env() -> Vec<String> {
    let found = renamed_env(std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()));
    let mut used = Vec::new();
    for (old, new) in found {
        if let Some(value) = std::env::var_os(&old) {
            std::env::set_var(new, value);
            used.push(old);
        }
    }
    used
}

/// One line saying which old variables were read, if any were.
#[must_use]
pub fn old_env_warning(used: &[String]) -> Option<String> {
    (!used.is_empty()).then(|| {
        format!(
            "reading {} under the old name. KAUS_* variables are WAGON_* now; \
             the old names still work and will stop working in a later release",
            used.join(", ")
        )
    })
}

/// `(old, new)` for each old name whose new one is not present.
fn renamed_env(names: impl Iterator<Item = String>) -> Vec<(String, String)> {
    let names: std::collections::BTreeSet<String> = names.collect();
    names
        .iter()
        .filter_map(|old| {
            let new = format!("{NEW_ENV}{}", old.strip_prefix(OLD_ENV)?);
            (!names.contains(&new)).then(|| (old.clone(), new))
        })
        .collect()
}

/// Wagon's own object in an Elasticsearch-shaped body, under either name.
#[must_use]
pub fn extension(body: &Value) -> Option<&Value> {
    body.get(EXTENSION_KEY)
        .or_else(|| body.get(OLD_EXTENSION_KEY))
}

/// Move a `kaus` object to `wagon`, unless there is one there already.
///
/// For bodies that are merged with others, where two spellings of one key
/// would sit side by side and one of them be ignored.
pub fn rename_extension(body: &mut Value) {
    if let Some(map) = body.as_object_mut() {
        if let Some(old) = map.remove(OLD_EXTENSION_KEY) {
            map.entry(EXTENSION_KEY).or_insert(old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_old_variable_is_read_unless_the_new_one_is_set() {
        let names = ["KAUS_DATA_DIR", "KAUS_ADDR", "WAGON_ADDR", "HOME"];
        assert_eq!(
            renamed_env(names.iter().map(ToString::to_string)),
            [("KAUS_DATA_DIR".to_string(), "WAGON_DATA_DIR".to_string())]
        );
    }

    #[test]
    fn nothing_is_said_when_nothing_old_was_read() {
        assert_eq!(old_env_warning(&[]), None);
        let said = old_env_warning(&["KAUS_ADDR".to_string()]).expect("a warning");
        assert!(said.contains("KAUS_ADDR"), "{said}");
    }

    #[test]
    fn the_extension_is_found_under_either_name() {
        let old = json!({"kaus": {"id_field": "a"}});
        assert_eq!(extension(&old), Some(&json!({"id_field": "a"})));
        let both = json!({"kaus": {"id_field": "a"}, "wagon": {"id_field": "b"}});
        assert_eq!(extension(&both), Some(&json!({"id_field": "b"})));
        assert_eq!(extension(&json!({})), None);
    }

    #[test]
    fn renaming_keeps_the_new_spelling_when_there_are_two() {
        let mut body = json!({"kaus": 1, "wagon": 2});
        rename_extension(&mut body);
        assert_eq!(body, json!({"wagon": 2}));
        let mut body = json!({"kaus": 1});
        rename_extension(&mut body);
        assert_eq!(body, json!({"wagon": 1}));
    }
}
