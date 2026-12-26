//! `settings.analysis`: the analyzers an OpenSearch index defines for itself.
//!
//! A Kaus analyzer is a base chain with two things that can be added to it,
//! stop words and synonyms. OpenSearch's is any tokenizer with any filters in
//! any order. Most real definitions are the first kind written in the second
//! kind's notation, and those are translated. The rest are left alone, each
//! with the reason, and the field that names one says so in its note.

use std::collections::BTreeMap;

use kaus_core::schema::AnalyzerDef;
use serde_json::{Map, Value};

/// What a body's `settings.analysis` came to.
#[derive(Debug, Default)]
pub(super) struct Analysis {
    pub analyzers: Vec<AnalyzerDef>,
    /// Name to why, for the ones that did not translate.
    pub refused: BTreeMap<String, String>,
}

impl Analysis {
    pub fn defines(&self, name: &str) -> bool {
        self.analyzers.iter().any(|a| a.name == name)
    }
}

pub(super) fn from_settings(body: &Value) -> Analysis {
    let settings = body.get("settings");
    let analysis = settings.and_then(|s| {
        s.get("analysis")
            .or_else(|| s.get("index").and_then(|i| i.get("analysis")))
    });
    let mut out = Analysis::default();
    let Some(analyzers) = analysis
        .and_then(|a| a.get("analyzer"))
        .and_then(Value::as_object)
    else {
        return out;
    };
    let empty = Map::new();
    let filters = analysis
        .and_then(|a| a.get("filter"))
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    for (name, spec) in analyzers {
        match analyzer(name, spec, filters) {
            Ok(def) => out.analyzers.push(def),
            Err(why) => {
                out.refused.insert(name.clone(), why);
            }
        }
    }
    out
}

fn is_language(name: &str) -> bool {
    kaus_analysis::STEMMING_ANALYZERS
        .iter()
        .any(|(n, _)| *n == name)
}

fn analyzer(name: &str, spec: &Value, filters: &Map<String, Value>) -> Result<AnalyzerDef, String> {
    if kaus_analysis::BUILTIN_ANALYZERS.contains(&name) || is_language(name) {
        return Err(format!(
            "`{name}` is a built-in analyzer and cannot be redefined; give this one a \
             name of its own"
        ));
    }
    // OpenSearch reads a definition with no `type` as `custom`.
    let ty = spec.get("type").and_then(Value::as_str).unwrap_or("custom");
    let mut def = AnalyzerDef {
        name: name.to_string(),
        base: ty.to_string(),
        synonyms: Vec::new(),
        stopwords: Vec::new(),
    };
    if ty == "standard" || is_language(ty) {
        only_keys(spec, &["type", "stopwords"])?;
        def.stopwords = stopwords(spec.get("stopwords"))?;
        return Ok(def);
    }
    if ty != "custom" {
        return Err(format!("there is no `{ty}` analyzer here to build it on"));
    }

    only_keys(spec, &["type", "tokenizer", "filter", "char_filter"])?;
    if spec
        .get("char_filter")
        .is_some_and(|c| !names(c).is_some_and(|n| n.is_empty()))
    {
        return Err("character filters are not supported".into());
    }
    match spec.get("tokenizer").and_then(Value::as_str) {
        Some("standard") => {}
        Some(other) => return Err(format!("the `{other}` tokenizer is not supported")),
        None => return Err("it names no tokenizer".into()),
    }
    def.base = "standard".into();

    let listed = match spec.get("filter") {
        None => Vec::new(),
        Some(f) => names(f).ok_or("its `filter` is not a list of names")?,
    };
    let mut lowercased = false;
    let mut stemmed = false;
    for filter in listed {
        // A name the index defines wins over the built-in of the same name.
        let own = filters.get(filter);
        let kind = own
            .map(|f| f.get("type").and_then(Value::as_str).unwrap_or(""))
            .unwrap_or(filter);
        let nothing = Value::Null;
        let options = own.unwrap_or(&nothing);
        match kind {
            "lowercase" => {
                only_keys(options, &["type"])?;
                lowercased = true;
            }
            "stop" => {
                only_keys(options, &["type", "stopwords", "ignore_case"])?;
                if !lowercased || stemmed {
                    return Err(format!(
                        "`{filter}` removes stop words, which happens here after \
                         lowercasing and before stemming and nowhere else"
                    ));
                }
                def.stopwords.extend(match options.get("stopwords") {
                    // The filter's default, unlike the `standard` analyzer's.
                    None => vec!["_english_".to_string()],
                    some => stopwords(some)?,
                });
            }
            "stemmer" | "snowball" | "porter_stem" => {
                only_keys(options, &["type", "language", "name"])?;
                let language = options
                    .get("language")
                    .or_else(|| options.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("english")
                    .to_lowercase();
                if !is_language(&language) {
                    return Err(format!("there is no `{language}` stemmer"));
                }
                if !lowercased || stemmed {
                    return Err(format!(
                        "`{filter}` stems, which happens here once and after lowercasing"
                    ));
                }
                def.base = language;
                stemmed = true;
            }
            "synonym" | "synonym_graph" => {
                only_keys(options, &["type", "synonyms", "expand", "lenient"])?;
                def.synonyms.extend(synonyms(filter, options)?);
            }
            other => return Err(format!("the `{other}` token filter is not supported")),
        }
    }
    if !lowercased {
        return Err("it does not lowercase, and every analyzer here does".into());
    }
    Ok(def)
}

/// Refuse an option nobody here reads. An analyzer that is nearly the one that
/// was asked for goes on to index every document slightly wrongly.
fn only_keys(spec: &Value, known: &[&str]) -> Result<(), String> {
    match spec
        .as_object()
        .and_then(|o| o.keys().find(|k| !known.contains(&k.as_str())))
    {
        Some(key) => Err(format!("its `{key}` option is not supported")),
        None => Ok(()),
    }
}

/// One name, or a list of them. OpenSearch takes either wherever it takes one.
fn names(v: &Value) -> Option<Vec<&str>> {
    match v {
        Value::String(s) => Some(vec![s]),
        Value::Array(items) => items.iter().map(Value::as_str).collect(),
        _ => None,
    }
}

fn stopwords(v: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(v) = v else {
        return Ok(Vec::new());
    };
    let words = names(v).ok_or("its `stopwords` is not a list of words")?;
    Ok(words
        .into_iter()
        // `"stopwords": "a, the"` is how one string holds several.
        .flat_map(|w| w.split(','))
        .map(str::trim)
        .filter(|w| !w.is_empty() && *w != "_none_")
        .map(str::to_string)
        .collect())
}

fn synonyms(filter: &str, options: &Value) -> Result<Vec<Vec<String>>, String> {
    let rules = options
        .get("synonyms")
        .and_then(names)
        .ok_or_else(|| format!("`{filter}` lists no `synonyms`"))?;
    // `expand: false` maps every word of a group to its first, which is not
    // the same as every word finding every other.
    if options.get("expand").and_then(Value::as_bool) == Some(false) {
        return Err(format!("`{filter}` sets `expand` to false"));
    }
    let mut out = Vec::new();
    for rule in rules {
        let rule = rule.trim();
        if rule.is_empty() || rule.starts_with('#') {
            continue;
        }
        if rule.contains("=>") {
            return Err(format!(
                "`{filter}` has the one-way rule `{rule}`; synonyms here are groups whose \
                 words all match each other"
            ));
        }
        let words: Vec<String> = rule.split(',').map(|w| w.trim().to_string()).collect();
        if let Some(phrase) = words.iter().find(|w| w.contains(char::is_whitespace)) {
            return Err(format!(
                "`{filter}` has a synonym of several words, `{phrase}`, and only single \
                 words are supported"
            ));
        }
        out.push(words);
    }
    Ok(out)
}
