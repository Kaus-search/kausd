//! Elasticsearch query DSL to Kaus [`Query`].
//!
//! The DSL is internally tagged by position: `{"match": {"title": "hello"}}`
//! means the clause kind, the field and the value, in that nesting order, and
//! each kind plays by slightly different rules about whether the leaf is a bare
//! value or an object of options. That shape is why this file is mostly careful
//! unwrapping rather than interesting logic.

use kaus_core::query::{FieldBoost, Fuzziness, Query};
use kaus_core::{KausError, Result};
use serde_json::Value;

/// What a translation needs to know beyond the clause itself.
#[derive(Debug, Clone, Copy)]
pub struct Ctx {
    /// The instant the request began, in epoch milliseconds.
    ///
    /// Date math is resolved against this rather than against the clock, so
    /// that the two bounds of one range cannot disagree about when "now" was --
    /// which is also what Elasticsearch does.
    pub now_ms: i64,
}

impl Default for Ctx {
    fn default() -> Self {
        Ctx {
            now_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        }
    }
}

/// Translate one Elasticsearch query clause.
pub fn translate_query(v: &Value) -> Result<Query> {
    translate_query_at(v, &Ctx::default())
}

/// Translate one clause against a known instant.
pub fn translate_query_at(v: &Value, ctx: &Ctx) -> Result<Query> {
    let obj = v
        .as_object()
        .ok_or_else(|| bad("a query clause must be an object"))?;
    if obj.len() != 1 {
        return Err(bad(format!(
            "a query clause must have exactly one key naming its type, found {}. \
             Elasticsearch requires this too; several keys here usually means a \
             `bool` was meant",
            obj.len()
        )));
    }
    let (kind, body) = obj.iter().next().expect("checked above");
    match kind.as_str() {
        "match_all" => Ok(Query::MatchAll),
        "match_none" => Ok(Query::MatchNone),
        "term" => term(body),
        "terms" => terms(body),
        "knn" => knn(body, ctx),
        "range" => range(body, ctx),
        "exists" => exists(body),
        "match" => match_query(body),
        "match_phrase" => match_phrase(body),
        "match_phrase_prefix" => match_phrase_prefix(body),
        "match_bool_prefix" => match_bool_prefix(body),
        "multi_match" => multi_match(body),
        "prefix" => prefix(body),
        "wildcard" => wildcard(body),
        "regexp" => regexp(body),
        "fuzzy" => fuzzy(body),
        "bool" => boolean(body, ctx),
        "dis_max" => dis_max(body, ctx),
        "constant_score" => constant_score(body, ctx),
        "boosting" => boosting(body, ctx),
        "ids" => ids(body),
        "function_score" | "script_score" => crate::search::script_score(kind, body, ctx),
        "rank_feature" => rank_feature(body),
        "nested" => Err(bad(
            "`nested` has no Kaus equivalent: nested documents match independently \
             of their parent, and flattening would change which documents match. \
             Index the nested documents as their own index and join in the caller",
        )),
        "geo_distance" | "geo_bounding_box" | "geo_shape" | "geo_polygon" => Err(bad(format!(
            "`{kind}` needs geospatial support, which Kaus does not have"
        ))),
        "more_like_this" => Err(bad("`more_like_this` is not implemented")),
        "span_near" | "span_term" | "span_or" | "span_not" | "span_first" => Err(bad(format!(
            "`{kind}` is not implemented; `match_phrase` with `slop` covers the \
             common case of terms near each other"
        ))),
        other => Err(bad(format!("unknown query type `{other}`"))),
    }
}

fn bad(msg: impl Into<String>) -> KausError {
    KausError::Query(msg.into())
}

/// `{"field": <value>}` or `{"field": {"value": <value>, ...}}`.
///
/// Both spellings are legal Elasticsearch for several clause kinds, so every
/// leaf goes through here rather than each caller re-deciding.
fn single_field<'a>(body: &'a Value, kind: &str) -> Result<(&'a str, &'a Value)> {
    let obj = body
        .as_object()
        .ok_or_else(|| bad(format!("`{kind}` must be an object keyed by field name")))?;
    let mut it = obj.iter();
    let (field, value) = it
        .next()
        .ok_or_else(|| bad(format!("`{kind}` names no field")))?;
    if it.next().is_some() {
        return Err(bad(format!(
            "`{kind}` takes one field; Elasticsearch ignores the rest silently, \
             which is worse than saying so"
        )));
    }
    Ok((field.as_str(), value))
}

/// The leaf value, whether written bare or wrapped in `{"value": ...}`.
fn leaf<'a>(v: &'a Value, key: &str) -> &'a Value {
    match v {
        Value::Object(o) => o.get(key).or_else(|| o.get("value")).unwrap_or(v),
        other => other,
    }
}

fn opt_f32(v: &Value, key: &str) -> Option<f32> {
    v.get(key).and_then(Value::as_f64).map(|f| f as f32)
}

fn opt_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Elasticsearch's `fuzziness`: a number, or `"AUTO"`, or `"AUTO:a,b"`.
fn fuzziness(v: &Value) -> Result<Option<Fuzziness>> {
    let Some(f) = v.get("fuzziness") else {
        return Ok(None);
    };
    match f {
        Value::Number(n) => Ok(Some(Fuzziness::Exact(n.as_u64().unwrap_or(0) as u8))),
        Value::String(s)
            if s.eq_ignore_ascii_case("auto") || s.to_ascii_uppercase().starts_with("AUTO") =>
        {
            Ok(Some(Fuzziness::default()))
        }
        Value::String(s) => s
            .parse::<u8>()
            .map(|d| Some(Fuzziness::Exact(d)))
            .map_err(|_| bad(format!("fuzziness {s:?} is neither a number nor AUTO"))),
        other => Err(bad(format!(
            "fuzziness must be a number or AUTO, got {other}"
        ))),
    }
}

/// `minimum_should_match`, resolved against the number of optional clauses.
///
/// Elasticsearch writes this four ways: a count, a negative count meaning "all
/// but this many", a percentage, and a negative percentage. Kaus takes a plain
/// count, and all four reduce to one -- exactly, not approximately -- as soon as
/// the clause count is known, which it is here.
///
/// The rounding is Elasticsearch's own: a percentage is multiplied out and
/// rounded **down**, and the result is clamped to what the clauses allow.
/// `"100%"` of three clauses is three; `"75%"` of three is two, not three.
fn minimum_should_match(v: &Value, clauses: usize) -> Result<Option<i32>> {
    let Some(m) = v.get("minimum_should_match") else {
        return Ok(None);
    };
    let total = clauses as i64;
    let resolved = match m {
        Value::Number(n) => {
            let n = n.as_i64().unwrap_or(0);
            if n < 0 {
                total + n
            } else {
                n
            }
        }
        Value::String(s) => {
            let t = s.trim();
            match t.strip_suffix('%') {
                Some(pct) => {
                    let pct: f64 = pct.trim().parse().map_err(|_| {
                        bad(format!("minimum_should_match {s:?} is not a percentage"))
                    })?;
                    // Rounded down, which is what Elasticsearch does and what
                    // makes `"75%"` of three clauses two rather than three.
                    let share = (total as f64 * pct.abs() / 100.0).floor() as i64;
                    if pct < 0.0 {
                        total - share
                    } else {
                        share
                    }
                }
                None => t
                    .parse::<i64>()
                    .map(|n| if n < 0 { total + n } else { n })
                    .map_err(|_| bad(format!("minimum_should_match {s:?} is not a number")))?,
            }
        }
        other => {
            return Err(bad(format!(
                "minimum_should_match must be a number or a percentage, got {other}"
            )))
        }
    };
    // Asking for more clauses than exist matches nothing, and for fewer than
    // none is meaningless; Elasticsearch clamps both.
    Ok(Some(resolved.clamp(0, total) as i32))
}

fn term(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "term")?;
    let q = Query::Term {
        field: field.to_string(),
        value: leaf(v, "value").clone().into(),
        // Elasticsearch's `term` takes this, and so do `prefix`, `wildcard`
        // and `regexp` here; `term` was the one that read it and threw it
        // away.
        case_insensitive: v
            .get("case_insensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

fn terms(body: &Value) -> Result<Query> {
    let obj = body
        .as_object()
        .ok_or_else(|| bad("`terms` must be an object"))?;
    // `boost` sits beside the field inside `terms`, unlike every other clause.
    let (field, v) = obj
        .iter()
        .find(|(k, _)| k.as_str() != "boost")
        .ok_or_else(|| bad("`terms` names no field"))?;
    let values = v
        .as_array()
        .ok_or_else(|| bad("`terms` takes an array of values"))?
        .iter()
        .map(|x| x.clone().into())
        .collect();
    let q = Query::Terms {
        field: field.to_string(),
        values,
    };
    Ok(boost_wrap(
        q,
        body.get("boost").and_then(Value::as_f64).map(|f| f as f32),
    ))
}

fn range(body: &Value, ctx: &Ctx) -> Result<Query> {
    let (field, v) = single_field(body, "range")?;
    // `gte` and `lt` take the first millisecond of a rounded unit; `lte` and
    // `gt` take the last. Passing the wrong one silently moves the range.
    let get = |k: &str, bound: crate::datemath::Bound| -> Result<Option<kaus_core::Value>> {
        let Some(raw) = v.get(k) else {
            return Ok(None);
        };
        if let Value::String(s) = raw {
            if crate::datemath::looks_like_math(s) {
                let ms = crate::datemath::resolve(s, ctx.now_ms, bound)?;
                return Ok(Some(kaus_core::Value::I64(ms)));
            }
        }
        Ok(Some(kaus_core::Value::from(raw.clone())))
    };
    use crate::datemath::Bound::{Lower, Upper};
    let q = Query::Range {
        field: field.to_string(),
        gte: get("gte", Lower)?.or(get("from", Lower)?),
        gt: get("gt", Upper)?,
        lte: get("lte", Upper)?.or(get("to", Upper)?),
        lt: get("lt", Lower)?,
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

fn exists(body: &Value) -> Result<Query> {
    let field = opt_str(body, "field")
        .ok_or_else(|| bad("`exists` needs a `field`"))?
        .to_string();
    Ok(Query::Exists { field })
}

/// The text of a clause's `query`, which Elasticsearch lets be any scalar.
///
/// `{"match": {"n": 5}}` is legal and means the same as `"5"`: the analyzer
/// turns the text into terms either way. Refusing a number here would reject
/// queries the source engine accepted, for no gain.
fn query_text(v: &Value, kind: &str) -> Result<String> {
    match leaf(v, "query") {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        other => Err(bad(format!("`{kind}` needs a scalar `query`, got {other}"))),
    }
}

fn match_query(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "match")?;
    let text = query_text(v, "match")?;
    Ok(Query::Match {
        field: field.to_string(),
        text,
        operator: opt_str(v, "operator").map(|s| s.to_ascii_lowercase()),
        fuzziness: fuzziness(v)?,
        boost: opt_f32(v, "boost"),
    })
}

fn match_phrase(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "match_phrase")?;
    let text = query_text(v, "match_phrase")?;
    Ok(Query::Phrase {
        field: field.to_string(),
        text,
        slop: v.get("slop").and_then(Value::as_u64).unwrap_or(0) as u32,
        boost: opt_f32(v, "boost"),
    })
}

fn match_phrase_prefix(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "match_phrase_prefix")?;
    let text = query_text(v, "match_phrase_prefix")?;
    Ok(Query::PhrasePrefix {
        field: field.to_string(),
        text,
        boost: opt_f32(v, "boost"),
    })
}

fn match_bool_prefix(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "match_bool_prefix")?;
    let text = query_text(v, "match_bool_prefix")?;
    let minimum_should_match = token_minimum_should_match(v, &text)?;
    Ok(Query::MatchBoolPrefix {
        field: field.to_string(),
        text,
        operator: opt_str(v, "operator").map(|s| s.to_ascii_lowercase()),
        fuzziness: fuzziness(v)?,
        minimum_should_match,
        boost: opt_f32(v, "boost"),
    })
}

/// `minimum_should_match` where the clauses are the query's own words.
///
/// The real count is however many tokens the analyzer produces, which is not
/// known until the engine analyses the text. The word count is the closest
/// thing available here and is what it comes to for ordinary prose, so a
/// percentage is resolved against that -- and a plain count passes through
/// untouched, since it needs no resolving at all.
fn token_minimum_should_match(v: &Value, text: &str) -> Result<Option<i32>> {
    minimum_should_match(v, text.split_whitespace().count().max(1))
}

fn multi_match(body: &Value) -> Result<Query> {
    let text = query_text(body, "multi_match")?;
    let fields = body
        .get("fields")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("`multi_match` needs `fields`"))?;
    let fields: Result<Vec<FieldBoost>> = fields
        .iter()
        .map(|f| {
            let s = f
                .as_str()
                .ok_or_else(|| bad("`multi_match` fields must be strings"))?;
            // "title^3" is Elasticsearch's per-field boost.
            Ok(match s.split_once('^') {
                Some((name, b)) => FieldBoost {
                    field: name.to_string(),
                    boost: b.parse().unwrap_or(1.0),
                },
                None => FieldBoost {
                    field: s.to_string(),
                    boost: 1.0,
                },
            })
        })
        .collect();

    // `best_fields` is Elasticsearch's default and means dis-max across fields,
    // which is what `tie_breaker` expresses here. `most_fields` and `cross_fields`
    // add instead, which is the absence of a tie breaker.
    let ty = opt_str(body, "type").unwrap_or("best_fields");
    let tie_breaker = match ty {
        "best_fields" | "phrase" | "phrase_prefix" => {
            Some(opt_f32(body, "tie_breaker").unwrap_or(0.0))
        }
        "most_fields" | "cross_fields" | "bool_prefix" => opt_f32(body, "tie_breaker"),
        other => {
            return Err(bad(format!(
                "multi_match type `{other}` is not implemented"
            )))
        }
    };

    let q = Query::MultiMatch {
        fields: fields?,
        text,
        operator: opt_str(body, "operator").map(|s| s.to_ascii_lowercase()),
        fuzziness: fuzziness(body)?,
        tie_breaker,
    };
    Ok(boost_wrap(q, opt_f32(body, "boost")))
}

fn prefix(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "prefix")?;
    let value = leaf(v, "value")
        .as_str()
        .ok_or_else(|| bad("`prefix` needs a string value"))?
        .to_string();
    let q = Query::Prefix {
        field: field.to_string(),
        value,
        case_insensitive: v
            .get("case_insensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

fn wildcard(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "wildcard")?;
    let pattern = leaf(v, "wildcard")
        .as_str()
        .or_else(|| leaf(v, "value").as_str())
        .ok_or_else(|| bad("`wildcard` needs a string pattern"))?
        .to_string();
    let q = Query::Wildcard {
        field: field.to_string(),
        pattern,
        case_insensitive: v
            .get("case_insensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

fn regexp(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "regexp")?;
    let pattern = leaf(v, "value")
        .as_str()
        .ok_or_else(|| bad("`regexp` needs a string pattern"))?
        .to_string();
    let q = Query::Regexp {
        field: field.to_string(),
        pattern,
        case_insensitive: v
            .get("case_insensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

fn fuzzy(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "fuzzy")?;
    let value = leaf(v, "value")
        .as_str()
        .ok_or_else(|| bad("`fuzzy` needs a string value"))?
        .to_string();
    let q = Query::Fuzzy {
        field: field.to_string(),
        value,
        fuzziness: fuzziness(v)?,
        transpositions: v.get("fuzzy_transpositions").and_then(Value::as_bool),
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

/// One clause, or an array of them: Elasticsearch accepts either everywhere.
fn clauses(v: Option<&Value>, ctx: &Ctx) -> Result<Vec<Query>> {
    match v {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items.iter().map(|i| translate_query_at(i, ctx)).collect(),
        Some(one) => Ok(vec![translate_query_at(one, ctx)?]),
    }
}

/// Refuse a key a compound clause does not read.
///
/// These clauses hold their operands under named keys, so an unrecognised key
/// is not a harmless extra: it is an operand that was dropped. `{"bool":
/// {"mst": [...]}}` -- one letter from `must` -- used to leave every list
/// empty, and a `bool` with nothing in it matches every document in the
/// index. The caller got the whole index back, with HTTP 200.
///
/// Refusing rather than noting, as the top-level search body does, because
/// this layer is already strict: `translate_query_at` insists a clause carry
/// exactly one key naming its type. A clause whose own parameters were
/// anything goes would be strict in the place that matters less.
///
/// `_name` and `adjust_pure_negative` are listed where Elasticsearch has them
/// so that a real client is not refused for sending one. Neither changes
/// which documents match; see FEATURES.md.
fn only_keys(kind: &str, body: &Value, known: &[&str]) -> Result<()> {
    let Some(obj) = body.as_object() else {
        return Ok(());
    };
    for key in obj.keys() {
        if !known.contains(&key.as_str()) {
            return Err(bad(format!(
                "`{kind}` has no `{key}`. It reads {}. A clause listed under a \
                 name this does not know is dropped, and a `{kind}` that has \
                 lost its operands matches far more than it was meant to",
                known
                    .iter()
                    .map(|k| format!("`{k}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    Ok(())
}

fn boolean(body: &Value, ctx: &Ctx) -> Result<Query> {
    only_keys(
        "bool",
        body,
        &[
            "must",
            "should",
            "filter",
            "must_not",
            "minimum_should_match",
            "boost",
            "_name",
            "adjust_pure_negative",
        ],
    )?;
    let should = clauses(body.get("should"), ctx)?;
    // Resolved here, because this is where the clause count is known.
    let minimum_should_match = minimum_should_match(body, should.len())?;
    let q = Query::Bool {
        must: clauses(body.get("must"), ctx)?,
        should,
        filter: clauses(body.get("filter"), ctx)?,
        must_not: clauses(body.get("must_not"), ctx)?,
        minimum_should_match,
    };
    Ok(boost_wrap(q, opt_f32(body, "boost")))
}

fn dis_max(body: &Value, ctx: &Ctx) -> Result<Query> {
    only_keys(
        "dis_max",
        body,
        &["queries", "tie_breaker", "boost", "_name"],
    )?;
    Ok(Query::DisMax {
        queries: clauses(body.get("queries"), ctx)?,
        tie_breaker: opt_f32(body, "tie_breaker"),
        boost: opt_f32(body, "boost"),
    })
}

fn constant_score(body: &Value, ctx: &Ctx) -> Result<Query> {
    only_keys("constant_score", body, &["filter", "boost", "_name"])?;
    let inner = body
        .get("filter")
        .ok_or_else(|| bad("`constant_score` needs a `filter`"))?;
    Ok(Query::ConstScore {
        query: Box::new(translate_query_at(inner, ctx)?),
        boost: opt_f32(body, "boost"),
    })
}

/// `boosting`: keep the positive clause, demote anything also matching `negative`.
///
/// Expressed as a `should` over the positive clause and a negatively-boosted
/// copy of the negative one. Elasticsearch multiplies the score of a matching
/// negative by `negative_boost`; Kaus has no multiplicative demotion, so this is
/// the nearest honest arrangement and it is documented as such rather than
/// presented as exact.
fn boosting(body: &Value, ctx: &Ctx) -> Result<Query> {
    only_keys(
        "boosting",
        body,
        &["positive", "negative", "negative_boost", "boost", "_name"],
    )?;
    let positive = body
        .get("positive")
        .ok_or_else(|| bad("`boosting` needs a `positive` clause"))?;
    let negative = body
        .get("negative")
        .ok_or_else(|| bad("`boosting` needs a `negative` clause"))?;
    let negative_boost = opt_f32(body, "negative_boost").unwrap_or(0.5);
    Ok(Query::Bool {
        must: vec![translate_query_at(positive, ctx)?],
        should: vec![Query::Boost {
            query: Box::new(translate_query_at(negative, ctx)?),
            boost: negative_boost,
        }],
        filter: Vec::new(),
        must_not: Vec::new(),
        minimum_should_match: Some(0),
    })
}

fn ids(body: &Value) -> Result<Query> {
    let values = body
        .get("values")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("`ids` needs `values`"))?
        .iter()
        .map(|x| x.clone().into())
        .collect();
    Ok(Query::Terms {
        field: "_id".to_string(),
        values,
    })
}

/// `rank_feature`: rank by a stored number rather than by text.
///
/// Elasticsearch has a field type for this; Kaus expresses the same idea with a
/// fast field or a counter read from an expression, which is more general -- the
/// saturation and logarithm functions are the same ones. The translation is
/// therefore to a `script_score` over the equivalent expression.
fn rank_feature(body: &Value) -> Result<Query> {
    let field = opt_str(body, "field").ok_or_else(|| bad("`rank_feature` needs a `field`"))?;
    let boost = opt_f32(body, "boost").unwrap_or(1.0);
    let expr = if let Some(sat) = body.get("saturation") {
        let pivot = opt_f32(sat, "pivot")
            .map(|p| p.to_string())
            .unwrap_or_else(|| format!("field(\"{field}\")"));
        format!("{boost} * saturation(field(\"{field}\"), {pivot})")
    } else if let Some(log) = body.get("log") {
        let scaling = opt_f32(log, "scaling_factor")
            .ok_or_else(|| bad("`rank_feature` `log` needs a `scaling_factor`"))?;
        format!("{boost} * log_feature(field(\"{field}\"), {scaling})")
    } else if let Some(sig) = body.get("sigmoid") {
        let pivot =
            opt_f32(sig, "pivot").ok_or_else(|| bad("`rank_feature` `sigmoid` needs a `pivot`"))?;
        let exponent = opt_f32(sig, "exponent")
            .ok_or_else(|| bad("`rank_feature` `sigmoid` needs an `exponent`"))?;
        format!("{boost} * sigmoid(field(\"{field}\"), {pivot}, {exponent})")
    } else if body.get("linear").is_some() {
        format!("{boost} * linear(field(\"{field}\"))")
    } else {
        // Elasticsearch's default function is saturation with a pivot it derives
        // from the data. There is no way to derive it here, so rather than invent
        // one the caller is asked to say which they meant.
        return Err(bad(format!(
            "`rank_feature` on `{field}` names no function. Give `saturation`, \
             `log`, `sigmoid` or `linear`: Elasticsearch's default pivot is derived \
             from the indexed data, which cannot be reproduced here, and guessing \
             it would quietly change your ranking"
        )));
    };
    Ok(Query::ScriptScore {
        query: Box::new(Query::Exists {
            field: field.to_string(),
        }),
        expr,
        mode: Default::default(),
        min_score: None,
    })
}

fn boost_wrap(q: Query, boost: Option<f32>) -> Query {
    match boost {
        Some(b) if (b - 1.0).abs() > f32::EPSILON => Query::Boost {
            query: Box::new(q),
            boost: b,
        },
        _ => q,
    }
}

/// `{"knn": {"field": "embedding", "query_vector": [...], "k": 10}}`
///
/// Elasticsearch also takes a top-level `knn` beside `query`. Kaus implements
/// the clause only: a top-level block cannot sit inside a `bool` or be wrapped
/// by `script_score`, and those are the two places a filtered, counter-aware
/// vector search has to be. See `docs/adr/0004-vector-search.md`.
fn knn(body: &Value, ctx: &Ctx) -> Result<Query> {
    let obj = body
        .as_object()
        .ok_or_else(|| bad("`knn` takes an object"))?;
    let field = obj
        .get("field")
        .and_then(|v| v.as_str())
        .ok_or_else(|| bad("`knn` needs a `field`"))?
        .to_string();
    let raw = obj
        .get("query_vector")
        .or_else(|| obj.get("vector"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| bad("`knn` needs a `query_vector` array"))?;
    let mut vector = Vec::with_capacity(raw.len());
    for (i, x) in raw.iter().enumerate() {
        let n = x
            .as_f64()
            .ok_or_else(|| bad(format!("`query_vector` has a non-number at position {i}")))?;
        vector.push(n as f32);
    }
    // `k` and `num_candidates` are two knobs on an approximate search: how
    // many to return, and how hard to look. This used to be refused, on the
    // grounds that an exhaustive search has nothing for the second to tune.
    // A segment with an HNSW graph now does: it is that search's `ef`. A
    // segment without one is still exhaustive and still ignores it, which is
    // the honest behaviour -- the knob trades recall for speed, and there is
    // no recall to trade when the answer is already exact.
    let num_candidates = match obj.get("num_candidates") {
        None => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| bad("`num_candidates` must be a number"))?
                .min(10_000) as usize,
        ),
    };
    if obj.contains_key("query_vector_builder") {
        return Err(bad(
            "`query_vector_builder` asks the server to call a model to make the \
             vector. Kaus does not run models; send the vector"
                .to_string(),
        ));
    }
    let k = obj
        .get("k")
        .and_then(|v| v.as_u64())
        .unwrap_or(10)
        .min(10_000) as usize;
    let knn = Query::Knn {
        field,
        vector,
        k,
        num_candidates,
    };
    // `filter` inside the ES clause means "rank only these", which is a
    // `bool` with the filter beside the knn.
    match obj.get("filter") {
        None => Ok(knn),
        Some(f) => {
            let filters = match f {
                Value::Array(a) => a
                    .iter()
                    .map(|q| translate_query_at(q, ctx))
                    .collect::<Result<Vec<_>>>()?,
                other => vec![translate_query_at(other, ctx)?],
            };
            Ok(Query::Bool {
                must: vec![knn],
                should: vec![],
                must_not: vec![],
                filter: filters,
                minimum_should_match: None,
            })
        }
    }
}
