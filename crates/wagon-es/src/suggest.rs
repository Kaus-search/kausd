//! The `suggest` section of a search: `term` suggesters, in and out.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use wagon_core::suggest::{SuggestMode, SuggestSort, Suggested, TermSuggest};
use wagon_core::{Result, WagonError};

/// What a `suggest` section asks for, and the paths of the options in it that
/// change nothing here.
pub type Suggesters = (BTreeMap<String, TermSuggest>, Vec<String>);

/// Whether a body asks for suggestions and nothing else. Elasticsearch runs no
/// query for one, so its hits are empty and not the whole index.
pub fn suggest_only(body: &Value) -> bool {
    body.get("suggest").is_some()
        && ["query", "aggs", "aggregations", "knn"]
            .iter()
            .all(|k| body.get(k).is_none())
}

pub fn translate(suggest: &Value) -> Result<Suggesters> {
    let entries = suggest
        .as_object()
        .ok_or_else(|| bad("`suggest` must be an object of named suggesters"))?;
    // One text for every suggester that brings none of its own.
    let shared = match entries.get("text") {
        None => None,
        Some(t) => Some(
            t.as_str()
                .ok_or_else(|| bad("`suggest.text` must be a string"))?,
        ),
    };
    let mut specs = BTreeMap::new();
    let mut ignored = Vec::new();
    for (name, body) in entries.iter().filter(|(name, _)| *name != "text") {
        let spec = one(name, body, shared, &mut ignored)?;
        specs.insert(name.clone(), spec);
    }
    Ok((specs, ignored))
}

fn bad(why: impl Into<String>) -> WagonError {
    WagonError::BadRequest(why.into())
}

fn one(
    name: &str,
    body: &Value,
    shared: Option<&str>,
    ignored: &mut Vec<String>,
) -> Result<TermSuggest> {
    let bad = |why: String| bad(format!("suggester `{name}`: {why}"));
    let entries = body
        .as_object()
        .ok_or_else(|| bad("must be an object".into()))?;
    if entries.contains_key("completion") {
        return Err(bad(
            "`completion` is not supported. Map the field as `search_as_you_type` and \
             search it with a `multi_match` of type `bool_prefix`"
                .into(),
        ));
    }
    if entries.contains_key("phrase") {
        return Err(bad(
            "`phrase` is not supported. A `term` suggester corrects each word of the \
             same text, with the offsets to put them back"
                .into(),
        ));
    }
    let term = entries
        .get("term")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("names no `term` suggester".into()))?;
    let text = match entries.get("text") {
        Some(t) => t
            .as_str()
            .ok_or_else(|| bad("`text` must be a string".into()))?,
        None => shared.ok_or_else(|| bad("has no `text`, and neither has `suggest`".into()))?,
    };
    ignored.extend(
        entries
            .keys()
            .filter(|k| !["term", "text"].contains(&k.as_str()))
            .map(|k| format!("suggest.{name}.{k}")),
    );

    let string = |key: &str, v: &Value| {
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| bad(format!("`{key}` must be a string")))
    };
    // A number may arrive as a string, as it may everywhere else.
    let number = |key: &str, v: &Value| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| bad(format!("`{key}` must be a whole number")))
    };
    let field = term
        .get("field")
        .ok_or_else(|| bad("names no `field`".into()))?;
    let mut spec = TermSuggest::new(string("field", field)?, text);
    for (key, v) in term {
        match key.as_str() {
            "field" => {}
            "size" => spec.size = number(key, v)?,
            "prefix_length" => spec.prefix_length = number(key, v)?,
            "min_word_length" => spec.min_word_length = number(key, v)?,
            "max_edits" => {
                // Out of a `u8` is out of range too, and refused as that.
                spec.max_edits = u8::try_from(number(key, v)?).unwrap_or(u8::MAX);
            }
            "accuracy" => {
                spec.accuracy = v
                    .as_f64()
                    .ok_or_else(|| bad("`accuracy` must be a number".into()))?;
            }
            "suggest_mode" => {
                spec.mode = match string(key, v)?.as_str() {
                    "missing" => SuggestMode::Missing,
                    "popular" => SuggestMode::Popular,
                    "always" => SuggestMode::Always,
                    other => {
                        return Err(bad(format!(
                            "`suggest_mode` is `missing`, `popular` or `always`, not `{other}`"
                        )))
                    }
                };
            }
            "sort" => {
                spec.sort = match string(key, v)?.as_str() {
                    "score" => SuggestSort::Score,
                    "frequency" => SuggestSort::Frequency,
                    other => {
                        return Err(bad(format!(
                            "`sort` is `score` or `frequency`, not `{other}`"
                        )))
                    }
                };
            }
            // How hard each shard should look before giving up. Nothing here
            // gives up, so there is nothing to tell it.
            "shard_size" | "max_inspections" => {}
            other => ignored.push(format!("suggest.{name}.term.{other}")),
        }
    }
    Ok(spec)
}

/// The `suggest` section of a response.
///
/// Offsets are in UTF-16 units, which is what Elasticsearch counts in and what
/// a caller cutting a Java or JavaScript string has to have.
pub fn render(
    specs: &BTreeMap<String, TermSuggest>,
    found: &BTreeMap<String, Vec<Suggested>>,
) -> Value {
    let units = |s: &str| s.encode_utf16().count();
    let mut out = serde_json::Map::new();
    for (name, words) in found {
        let text = specs.get(name).map_or("", |s| s.text.as_str());
        let entries: Vec<Value> = words
            .iter()
            .map(|w| {
                let before = text.get(..w.start_offset).unwrap_or("");
                let within = text.get(w.start_offset..w.end_offset).unwrap_or("");
                json!({
                    "text": w.text,
                    "offset": units(before),
                    "length": units(within),
                    "options": w.options,
                })
            })
            .collect();
        out.insert(name.clone(), Value::Array(entries));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_text_reaches_the_suggesters_without_one() {
        let (specs, ignored) = translate(&json!({
            "text": "serach engin",
            "a": {"term": {"field": "title"}},
            "b": {"text": "own", "term": {
                "field": "body", "suggest_mode": "popular", "sort": "frequency",
                "size": "3", "max_edits": 1, "string_distance": "ngram", "shard_size": 10
            }}
        }))
        .expect("translate");
        assert_eq!(specs["a"], TermSuggest::new("title", "serach engin"));
        assert_eq!(specs["b"].text, "own");
        assert_eq!(specs["b"].size, 3);
        assert_eq!(specs["b"].mode, SuggestMode::Popular);
        // It would change the order, so the caller hears that it did not.
        assert_eq!(ignored, ["suggest.b.term.string_distance"]);
    }

    #[test]
    fn what_cannot_be_answered_is_refused_by_name() {
        for (body, why) in [
            (json!({"a": {"term": {"field": "t"}}}), "no `text`"),
            (json!({"a": {"text": "x", "term": {}}}), "no `field`"),
            (json!({"a": {"text": "x"}}), "no `term`"),
            (
                json!({"a": {"prefix": "x", "completion": {"field": "t"}}}),
                "search_as_you_type",
            ),
            (
                json!({"a": {"text": "x", "phrase": {"field": "t"}}}),
                "`phrase`",
            ),
            (
                json!({"a": {"text": "x", "term": {"field": "t", "suggest_mode": "x"}}}),
                "popular",
            ),
        ] {
            let e = translate(&body).expect_err("accepted").to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    #[test]
    fn offsets_count_what_elasticsearch_counts() {
        let specs = BTreeMap::from([("a".to_string(), TermSuggest::new("t", "é😀 serach"))]);
        let found = BTreeMap::from([(
            "a".to_string(),
            vec![Suggested {
                text: "serach".into(),
                start_offset: 7,
                end_offset: 13,
                options: Vec::new(),
            }],
        )]);
        let out = render(&specs, &found);
        assert_eq!(out["a"][0]["offset"], 4);
        assert_eq!(out["a"][0]["length"], 6);
    }
}
