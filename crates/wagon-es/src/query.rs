//! Elasticsearch query DSL to Wagon [`Query`].
//!
//! The DSL is internally tagged by position: `{"match": {"title": "hello"}}`
//! means the clause kind, the field and the value, in that nesting order, and
//! each kind plays by slightly different rules about whether the leaf is a bare
//! value or an object of options. That shape is why this file is mostly careful
//! unwrapping rather than interesting logic.

use serde_json::Value;
use wagon_core::query::{
    FieldBoost, Fuzziness, MinimumShouldMatch, MultiMatchKind, Query, TextOptions, ZeroTerms,
};
use wagon_core::schema::{FieldType, IndexSchema};
use wagon_core::{Result, WagonError};

use crate::datemath::{looks_like_math, resolve_in, Bound};

/// What a translation needs to know beyond the clause itself.
#[derive(Debug, Clone)]
pub struct Ctx {
    /// The instant the request began, in epoch milliseconds.
    ///
    /// Date math is resolved against this rather than against the clock, so
    /// that the two bounds of one range cannot disagree about when "now" was --
    /// which is also what Elasticsearch does.
    pub now_ms: i64,
    /// The fields of the index that hold dates.
    ///
    /// Elasticsearch reads `"lte": "2024-01-31"` on a date as the end of that
    /// day, and on a keyword as those ten characters. Nothing in the request
    /// says which it is.
    pub dates: Vec<String>,
    /// What the clauses around this one multiply its score by.
    ///
    /// Only a `function_score` asks. Elasticsearch applies a boost from further
    /// out to the score such a clause starts from rather than to its result,
    /// which is not the same thing where the two are added or one is dropped.
    pub(crate) outer_boost: f32,
}

impl Ctx {
    /// For the clauses inside one whose own boost is `boost`.
    pub(crate) fn inside(&self, boost: Option<f32>) -> Ctx {
        Ctx {
            outer_boost: self.outer_boost * boost.unwrap_or(1.0),
            ..self.clone()
        }
    }

    /// The clock now, for a request against this index.
    pub fn of(schema: &IndexSchema) -> Ctx {
        Ctx {
            dates: schema
                .fields
                .iter()
                .filter(|f| matches!(f.ftype, FieldType::Date))
                .map(|f| f.name.clone())
                .collect(),
            ..Ctx::default()
        }
    }

    fn is_date(&self, field: &str) -> bool {
        self.dates.iter().any(|d| d == field)
    }
}

impl Default for Ctx {
    fn default() -> Self {
        Ctx {
            now_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
            dates: Vec::new(),
            outer_boost: 1.0,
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
        "match_all" => {
            options("match_all", body, &[])?;
            Ok(boost_wrap(Query::MatchAll, opt_f32(body, "boost")))
        }
        "match_none" => Ok(Query::MatchNone),
        "term" => term(body, ctx),
        "terms" => terms(body, ctx),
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
            "`nested` has no Wagon equivalent: nested documents match independently \
             of their parent, and flattening would change which documents match. \
             Index the nested documents as their own index and join in the caller",
        )),
        "geo_distance" | "geo_bounding_box" | "geo_shape" | "geo_polygon" => Err(bad(format!(
            "`{kind}` needs geospatial support, which Wagon does not have"
        ))),
        "more_like_this" => Err(bad("`more_like_this` is not implemented")),
        "span_near" | "span_term" | "span_or" | "span_not" | "span_first" => Err(bad(format!(
            "`{kind}` is not implemented; `match_phrase` with `slop` covers the \
             common case of terms near each other"
        ))),
        other => Err(bad(format!("unknown query type `{other}`"))),
    }
}

fn bad(msg: impl Into<String>) -> WagonError {
    WagonError::Query(msg.into())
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

/// Refuse a setting a leaf clause does not have.
///
/// `boost` and `_name` go with every clause and need not be listed. The rest
/// are either honoured, or are here because they cannot change which
/// documents match: `rewrite`, `max_expansions` and `cutoff_frequency` trade
/// completeness for speed where Wagon is always complete, and `lenient` only
/// turns an error into no match.
///
/// Anything else is an error, as it is to Elasticsearch. A setting passed over
/// in silence is a search that answers a different question.
fn options(kind: &str, v: &Value, known: &[&str]) -> Result<()> {
    let Some(obj) = v.as_object() else {
        return Ok(());
    };
    for key in obj.keys().map(String::as_str) {
        if !known.contains(&key) && key != "boost" && key != "_name" {
            let known: Vec<String> = known.iter().map(|k| format!("`{k}`")).collect();
            return Err(bad(format!(
                "`{kind}` has no setting `{key}`. It takes {}",
                match known.len() {
                    0 => "`boost`".to_string(),
                    _ => format!("{} and `boost`", known.join(", ")),
                }
            )));
        }
    }
    Ok(())
}

/// A setting that is a whole number, or a string holding one.
fn opt_u32(kind: &str, v: &Value, key: &str) -> Result<Option<u32>> {
    let n = match v.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => s.trim().parse().ok(),
        Some(other) => other.as_u64().and_then(|n| u32::try_from(n).ok()),
    };
    n.map(Some).ok_or_else(|| {
        bad(format!(
            "`{key}` of `{kind}` must be a whole number from 0, found {}",
            v[key]
        ))
    })
}

/// A setting that is true or false, or a string saying so.
fn opt_bool(kind: &str, v: &Value, key: &str) -> Result<Option<bool>> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(Value::String(s)) if s == "true" => Ok(Some(true)),
        Some(Value::String(s)) if s == "false" => Ok(Some(false)),
        Some(other) => Err(bad(format!(
            "`{key}` of `{kind}` must be true or false, found {other}"
        ))),
    }
}

/// `analyzer`, `zero_terms_query` and what shapes a fuzzy match.
fn text_options(kind: &str, v: &Value) -> Result<TextOptions> {
    let analyzer = match v.get("analyzer") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => {
            return Err(bad(format!(
                "`analyzer` of `{kind}` must be the name of one, found {other}"
            )))
        }
    };
    let zero_terms_query = match v.get("zero_terms_query") {
        None | Some(Value::Null) => ZeroTerms::None,
        Some(Value::String(s)) if s.eq_ignore_ascii_case("none") => ZeroTerms::None,
        Some(Value::String(s)) if s.eq_ignore_ascii_case("all") => ZeroTerms::All,
        Some(other) => {
            return Err(bad(format!(
                "`zero_terms_query` of `{kind}` is \"none\" or \"all\", found {other}"
            )))
        }
    };
    Ok(TextOptions {
        analyzer,
        zero_terms_query,
        prefix_length: opt_u32(kind, v, "prefix_length")?.unwrap_or(0),
        transpositions: opt_bool(kind, v, "fuzzy_transpositions")?,
    })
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

/// What `"AUTO"` means to Elasticsearch and OpenSearch: none under three letters,
/// one edit up to five, two from six.
const AUTO: Fuzziness = Fuzziness::Auto { low: 3, high: 6 };

/// Elasticsearch's `fuzziness`: a number, or `"AUTO"`, or `"AUTO:a,b"`.
fn fuzziness(v: &Value) -> Result<Option<Fuzziness>> {
    let f = match v.get("fuzziness") {
        None | Some(Value::Null) => return Ok(None),
        Some(f) => f,
    };
    let text = match f {
        Value::String(s) => s.trim().to_ascii_uppercase(),
        other => other.to_string(),
    };
    let parsed = match text.strip_prefix("AUTO") {
        Some("") => Some(AUTO),
        Some(tiers) => tiers
            .strip_prefix(':')
            .and_then(|t| t.split_once(','))
            .and_then(|(low, high)| {
                let (low, high) = (low.trim().parse().ok()?, high.trim().parse().ok()?);
                (low <= high).then_some(Fuzziness::Auto { low, high })
            }),
        // `1.0` is how some clients write a whole number.
        None => match text.parse::<f64>() {
            Ok(n) if n == 0.0 || n == 1.0 || n == 2.0 => Some(Fuzziness::Exact(n as u8)),
            _ => None,
        },
    };
    parsed.map(Some).ok_or_else(|| {
        bad(format!(
            "fuzziness {f} is not 0, 1, 2, \"AUTO\" or \"AUTO:low,high\""
        ))
    })
}

/// `minimum_should_match`, still to be resolved against a count of clauses.
fn minimum_should_match(v: &Value) -> Result<Option<MinimumShouldMatch>> {
    match v.get("minimum_should_match") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => s.parse().map(Some).map_err(bad),
        Some(other) => other
            .as_i64()
            .map(|n| Some(MinimumShouldMatch::Count(n)))
            .ok_or_else(|| {
                bad(format!(
                    "minimum_should_match must be a number or a percentage, got {other}"
                ))
            }),
    }
}

fn term(body: &Value, ctx: &Ctx) -> Result<Query> {
    let (field, v) = single_field(body, "term")?;
    options("term", v, &["value", "case_insensitive"])?;
    let value = leaf(v, "value");
    let q = match on_a_date(field, value, ctx)? {
        Some(during) => during,
        None => Query::Term {
            field: field.to_string(),
            value: value.clone().into(),
            // Elasticsearch's `term` takes this, and so do `prefix`, `wildcard`
            // and `regexp` here; `term` was the one that read it and threw it
            // away.
            case_insensitive: opt_bool("term", v, "case_insensitive")?.unwrap_or(false),
        },
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

/// A date written as text, looked for as a term, is all of the time it names:
/// `"2024-01-31"` finds what happened on that day and not only at midnight.
fn on_a_date(field: &str, value: &Value, ctx: &Ctx) -> Result<Option<Query>> {
    let Value::String(s) = value else {
        return Ok(None);
    };
    if !ctx.is_date(field) {
        return Ok(None);
    }
    let end = |bound| -> Result<Option<wagon_core::Value>> {
        let ms = resolve_in(s, ctx.now_ms, bound, 0)?;
        Ok(Some(wagon_core::Value::I64(ms)))
    };
    Ok(Some(Query::Range {
        field: field.to_string(),
        gte: end(Bound::Lower)?,
        gt: None,
        lte: end(Bound::Upper)?,
        lt: None,
    }))
}

fn terms(body: &Value, ctx: &Ctx) -> Result<Query> {
    let obj = body
        .as_object()
        .ok_or_else(|| bad("`terms` must be an object"))?;
    // `boost` sits beside the field inside `terms`, unlike every other clause.
    let mut fields = obj.iter().filter(|(k, _)| *k != "boost" && *k != "_name");
    let (field, v) = fields.next().ok_or_else(|| bad("`terms` names no field"))?;
    if let Some((second, _)) = fields.next() {
        return Err(bad(format!(
            "`terms` takes one field, and this one has `{field}` and `{second}`"
        )));
    }
    let values = v
        .as_array()
        .ok_or_else(|| bad("`terms` takes an array of values"))?;
    let q = if ctx.is_date(field) && values.iter().any(Value::is_string) {
        let each: Result<Vec<Query>> = values
            .iter()
            .map(|x| {
                Ok(on_a_date(field, x, ctx)?.unwrap_or_else(|| Query::Terms {
                    field: field.to_string(),
                    values: vec![x.clone().into()],
                }))
            })
            .collect();
        Query::ConstScore {
            query: Box::new(Query::Bool {
                must: Vec::new(),
                should: each?,
                filter: Vec::new(),
                must_not: Vec::new(),
                minimum_should_match: None,
            }),
            boost: None,
        }
    } else {
        Query::Terms {
            field: field.to_string(),
            values: values.iter().map(|x| x.clone().into()).collect(),
        }
    };
    Ok(boost_wrap(q, opt_f32(body, "boost")))
}

/// Date formats the date reader takes as they are.
const ISO_FORMATS: &[&str] = &[
    "strict_date_optional_time",
    "strict_date_optional_time_nanos",
    "date_optional_time",
    "epoch_millis",
    "iso8601",
    "strict_date_time",
    "date_time",
    "strict_date_time_no_millis",
    "date_time_no_millis",
    "strict_date",
    "date",
    "strict_year_month_day",
    "year_month_day",
    "strict_year_month",
    "year_month",
    "strict_year",
    "year",
    "yyyy",
    "yyyy-MM",
    "yyyy-MM-dd",
    "uuuu-MM-dd",
    "yyyy-MM-dd HH:mm",
    "yyyy-MM-dd HH:mm:ss",
    "yyyy-MM-dd HH:mm:ss.SSS",
    "yyyy-MM-dd'T'HH:mm",
    "yyyy-MM-dd'T'HH:mm:ss",
    "yyyy-MM-dd'T'HH:mm:ss.SSS",
    "yyyy-MM-dd'T'HH:mm:ssZ",
    "yyyy-MM-dd'T'HH:mm:ss'Z'",
    "yyyy-MM-dd'T'HH:mm:ssXXX",
    "yyyy-MM-dd'T'HH:mm:ss.SSSZ",
    "yyyy-MM-dd'T'HH:mm:ss.SSS'Z'",
    "yyyy-MM-dd'T'HH:mm:ss.SSSXXX",
];

fn range(body: &Value, ctx: &Ctx) -> Result<Query> {
    let (field, v) = single_field(body, "range")?;
    options(
        "range",
        v,
        &[
            "gte",
            "gt",
            "lte",
            "lt",
            "from",
            "to",
            "include_lower",
            "include_upper",
            "format",
            "time_zone",
            "relation",
        ],
    )?;
    if let Some(relation) = opt_str(v, "relation") {
        if !relation.eq_ignore_ascii_case("intersects") {
            return Err(bad(format!(
                "`relation` {relation:?} compares two ranges, and `{field}` holds single values"
            )));
        }
    }
    let seconds = match opt_str(v, "format") {
        Some("epoch_second") => true,
        Some(format) => {
            if let Some(other) = format
                .split("||")
                .find(|f| !ISO_FORMATS.contains(&f.trim()))
            {
                return Err(bad(format!(
                    "`format` {other:?} is not one a `range` can read here. Wagon reads ISO 8601 \
                     dates and epoch milliseconds, and `epoch_second` where it is the only format"
                )));
            }
            false
        }
        None => false,
    };
    let offset_ms = match opt_str(v, "time_zone") {
        Some(tz) => crate::search::fixed_offset(tz)?,
        None => 0,
    };
    let is_date = ctx.is_date(field) || v.get("format").is_some() || v.get("time_zone").is_some();

    // `gte` and `lt` take the first millisecond of a rounded unit; `lte` and
    // `gt` take the last. Passing the wrong one silently moves the range.
    let get = |k: &str, bound: Bound| -> Result<Option<wagon_core::Value>> {
        let raw = match v.get(k) {
            None | Some(Value::Null) => return Ok(None),
            Some(raw) => raw,
        };
        let math = raw.as_str().filter(|s| looks_like_math(s));
        if seconds && math.is_none() {
            let n = match raw {
                Value::String(s) => s.trim().parse::<i64>().ok(),
                other => other.as_i64(),
            };
            return n
                .and_then(|n| n.checked_mul(1000))
                .map(|ms| Some(wagon_core::Value::I64(ms)))
                .ok_or_else(|| bad(format!("`{k}` is {raw}, which is not a time in seconds")));
        }
        match raw.as_str() {
            Some(s) if is_date || math.is_some() => {
                let ms = resolve_in(s, ctx.now_ms, bound, offset_ms)?;
                Ok(Some(wagon_core::Value::I64(ms)))
            }
            _ => Ok(Some(wagon_core::Value::from(raw.clone()))),
        }
    };
    let [mut gte, mut gt, mut lte, mut lt] = [
        get("gte", Bound::Lower)?,
        get("gt", Bound::Upper)?,
        get("lte", Bound::Upper)?,
        get("lt", Bound::Lower)?,
    ];
    // The spelling from before `gte`, which some clients still write.
    if opt_bool("range", v, "include_lower")?.unwrap_or(true) {
        gte = gte.or(get("from", Bound::Lower)?);
    } else {
        gt = gt.or(get("from", Bound::Upper)?);
    }
    if opt_bool("range", v, "include_upper")?.unwrap_or(true) {
        lte = lte.or(get("to", Bound::Upper)?);
    } else {
        lt = lt.or(get("to", Bound::Lower)?);
    }
    let q = Query::Range {
        field: field.to_string(),
        gte,
        gt,
        lte,
        lt,
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

fn exists(body: &Value) -> Result<Query> {
    options("exists", body, &["field"])?;
    let field = opt_str(body, "field")
        .ok_or_else(|| bad("`exists` needs a `field`"))?
        .to_string();
    Ok(boost_wrap(Query::Exists { field }, opt_f32(body, "boost")))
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
    options(
        "match",
        v,
        &[
            "query",
            "operator",
            "minimum_should_match",
            "analyzer",
            "fuzziness",
            "prefix_length",
            "fuzzy_transpositions",
            "zero_terms_query",
            "max_expansions",
            "fuzzy_rewrite",
            "lenient",
            "cutoff_frequency",
            "auto_generate_synonyms_phrase_query",
        ],
    )?;
    Ok(Query::Match {
        field: field.to_string(),
        text: query_text(v, "match")?,
        operator: opt_str(v, "operator").map(|s| s.to_ascii_lowercase()),
        fuzziness: fuzziness(v)?,
        boost: opt_f32(v, "boost"),
        minimum_should_match: minimum_should_match(v)?,
        options: text_options("match", v)?,
    })
}

fn match_phrase(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "match_phrase")?;
    options(
        "match_phrase",
        v,
        &["query", "slop", "analyzer", "zero_terms_query"],
    )?;
    Ok(Query::Phrase {
        field: field.to_string(),
        text: query_text(v, "match_phrase")?,
        slop: opt_u32("match_phrase", v, "slop")?.unwrap_or(0),
        boost: opt_f32(v, "boost"),
        options: text_options("match_phrase", v)?,
    })
}

fn match_phrase_prefix(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "match_phrase_prefix")?;
    options(
        "match_phrase_prefix",
        v,
        &[
            "query",
            "slop",
            "analyzer",
            "zero_terms_query",
            "max_expansions",
        ],
    )?;
    no_slop("match_phrase_prefix", v)?;
    Ok(Query::PhrasePrefix {
        field: field.to_string(),
        text: query_text(v, "match_phrase_prefix")?,
        boost: opt_f32(v, "boost"),
        options: text_options("match_phrase_prefix", v)?,
    })
}

fn no_slop(kind: &str, v: &Value) -> Result<()> {
    match opt_u32(kind, v, "slop")? {
        None | Some(0) => Ok(()),
        Some(_) => Err(bad(format!(
            "`{kind}` cannot take a `slop` here: the words before the one being typed have to be \
             together. `match_phrase` takes one"
        ))),
    }
}

fn match_bool_prefix(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "match_bool_prefix")?;
    options(
        "match_bool_prefix",
        v,
        &[
            "query",
            "operator",
            "minimum_should_match",
            "analyzer",
            "fuzziness",
            "prefix_length",
            "fuzzy_transpositions",
            "max_expansions",
            "fuzzy_rewrite",
        ],
    )?;
    Ok(Query::MatchBoolPrefix {
        field: field.to_string(),
        text: query_text(v, "match_bool_prefix")?,
        operator: opt_str(v, "operator").map(|s| s.to_ascii_lowercase()),
        fuzziness: fuzziness(v)?,
        minimum_should_match: minimum_should_match(v)?,
        boost: opt_f32(v, "boost"),
        options: text_options("match_bool_prefix", v)?,
    })
}

fn multi_match(body: &Value) -> Result<Query> {
    options(
        "multi_match",
        body,
        &[
            "query",
            "fields",
            "type",
            "operator",
            "minimum_should_match",
            "tie_breaker",
            "analyzer",
            "slop",
            "fuzziness",
            "prefix_length",
            "fuzzy_transpositions",
            "zero_terms_query",
            "max_expansions",
            "fuzzy_rewrite",
            "lenient",
            "cutoff_frequency",
            "auto_generate_synonyms_phrase_query",
        ],
    )?;
    let text = query_text(body, "multi_match")?;
    let one;
    let fields = match body.get("fields") {
        Some(Value::Array(fields)) => fields,
        Some(field @ Value::String(_)) => {
            one = vec![field.clone()];
            &one
        }
        _ => return Err(bad("`multi_match` needs `fields`")),
    };
    let fields: Result<Vec<FieldBoost>> = fields
        .iter()
        .map(|f| {
            let s = f
                .as_str()
                .ok_or_else(|| bad("`multi_match` fields must be strings"))?;
            // "title^3" is Elasticsearch's per-field boost, and `FieldBoost`
            // reads the same syntax natively. One parser, because this one
            // used to be `parse().unwrap_or(1.0)`: "title^tow" came through
            // as the unboosted field and the request looked accepted.
            s.parse::<FieldBoost>().map_err(bad)
        })
        .collect();

    // A tie breaker makes the fields compete, which is what every type but two
    // does. Those two add the fields up, which is the absence of one.
    let ty = opt_str(body, "type").unwrap_or("best_fields");
    let given = opt_f32(body, "tie_breaker");
    let best = Some(given.unwrap_or(0.0));
    let (kind, tie_breaker) = match ty {
        "best_fields" => (MultiMatchKind::Match, best),
        "most_fields" => (MultiMatchKind::Match, given),
        "cross_fields" => (MultiMatchKind::CrossFields, best),
        "phrase" => (MultiMatchKind::Phrase, best),
        "phrase_prefix" => (MultiMatchKind::PhrasePrefix, best),
        "bool_prefix" => (MultiMatchKind::BoolPrefix, given),
        other => {
            return Err(bad(format!(
                "multi_match type `{other}` is not implemented"
            )))
        }
    };
    let fuzziness = fuzziness(body)?;
    // Refused by Elasticsearch too.
    if fuzziness.is_some() && matches!(ty, "cross_fields" | "phrase" | "phrase_prefix") {
        return Err(bad(format!(
            "`fuzziness` cannot be used with a multi_match of type `{ty}`"
        )));
    }
    if kind == MultiMatchKind::PhrasePrefix {
        no_slop("multi_match of type `phrase_prefix`", body)?;
    }

    let q = Query::MultiMatch {
        fields: fields?,
        text,
        kind,
        slop: match kind {
            MultiMatchKind::Phrase => opt_u32("multi_match", body, "slop")?.unwrap_or(0),
            _ => 0,
        },
        operator: opt_str(body, "operator").map(|s| s.to_ascii_lowercase()),
        fuzziness,
        tie_breaker,
        minimum_should_match: minimum_should_match(body)?,
        options: text_options("multi_match", body)?,
    };
    Ok(boost_wrap(q, opt_f32(body, "boost")))
}

fn prefix(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "prefix")?;
    options(
        "prefix",
        v,
        &["value", "prefix", "case_insensitive", "rewrite"],
    )?;
    let value = leaf(v, "prefix")
        .as_str()
        .ok_or_else(|| bad("`prefix` needs a string value"))?
        .to_string();
    let q = Query::Prefix {
        field: field.to_string(),
        value,
        case_insensitive: opt_bool("prefix", v, "case_insensitive")?.unwrap_or(false),
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

fn wildcard(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "wildcard")?;
    options(
        "wildcard",
        v,
        &["value", "wildcard", "case_insensitive", "rewrite"],
    )?;
    let pattern = leaf(v, "wildcard")
        .as_str()
        .or_else(|| leaf(v, "value").as_str())
        .ok_or_else(|| bad("`wildcard` needs a string pattern"))?
        .to_string();
    let q = Query::Wildcard {
        field: field.to_string(),
        pattern,
        case_insensitive: opt_bool("wildcard", v, "case_insensitive")?.unwrap_or(false),
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

fn regexp(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "regexp")?;
    options(
        "regexp",
        v,
        &[
            "value",
            "flags",
            "flags_value",
            "max_determinized_states",
            "case_insensitive",
            "rewrite",
        ],
    )?;
    let pattern = leaf(v, "value")
        .as_str()
        .ok_or_else(|| bad("`regexp` needs a string pattern"))?
        .to_string();
    if let Some(operator) = lucene_operator(&pattern, opt_str(v, "flags")) {
        return Err(bad(format!(
            "`regexp` on `{field}`: `{operator}` is an operator of Lucene's own in this pattern, \
             which Wagon does not have. For the character itself write `\\{operator}`"
        )));
    }
    let q = Query::Regexp {
        field: field.to_string(),
        // Escaped, these two are the edges of a word to the engine that reads
        // the pattern here, and characters to Lucene.
        pattern: escaped_angles_plain(&pattern),
        case_insensitive: opt_bool("regexp", v, "case_insensitive")?.unwrap_or(false),
    };
    Ok(boost_wrap(q, opt_f32(v, "boost")))
}

fn escaped_angles_plain(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(angle @ ('<' | '>')) => out.push(angle),
            next => {
                out.push(c);
                out.extend(next);
            }
        }
    }
    out
}

/// The first of Lucene's own regular expression operators in a pattern.
///
/// Elsewhere these are characters like any other. Taken for that here, the
/// pattern would find other documents than it does in OpenSearch.
fn lucene_operator(pattern: &str, flags: Option<&str>) -> Option<char> {
    let on = |name: &str| {
        flags.is_none_or(|f| {
            f.split('|')
                .any(|f| f.eq_ignore_ascii_case(name) || f.eq_ignore_ascii_case("ALL"))
        })
    };
    let mut in_class = false;
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        let operator = match c {
            '\\' => {
                chars.next();
                false
            }
            '[' => {
                in_class = true;
                false
            }
            ']' => {
                in_class = false;
                false
            }
            _ if in_class => false,
            '"' => true,
            '~' => on("COMPLEMENT"),
            '<' => on("INTERVAL"),
            '&' => on("INTERSECTION"),
            '@' => on("ANYSTRING"),
            '#' => on("EMPTY"),
            _ => false,
        };
        if operator {
            return Some(c);
        }
    }
    None
}

fn fuzzy(body: &Value) -> Result<Query> {
    let (field, v) = single_field(body, "fuzzy")?;
    options(
        "fuzzy",
        v,
        &[
            "value",
            "fuzziness",
            "prefix_length",
            "transpositions",
            "fuzzy_transpositions",
            "max_expansions",
            "rewrite",
        ],
    )?;
    let value = leaf(v, "value")
        .as_str()
        .ok_or_else(|| bad("`fuzzy` needs a string value"))?
        .to_string();
    let q = Query::Fuzzy {
        field: field.to_string(),
        value,
        // `fuzzy` is `AUTO` where it does not say; `match` is not fuzzy.
        fuzziness: Some(fuzziness(v)?.unwrap_or(AUTO)),
        // The name this clause has for it is `transpositions`; the other is
        // what `match` calls the same thing.
        transpositions: opt_bool("fuzzy", v, "transpositions")?.or(opt_bool(
            "fuzzy",
            v,
            "fuzzy_transpositions",
        )?),
        prefix_length: opt_u32("fuzzy", v, "prefix_length")?.unwrap_or(0),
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
pub(crate) fn only_keys(kind: &str, body: &Value, known: &[&str]) -> Result<()> {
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
    let ctx = &ctx.inside(opt_f32(body, "boost"));
    let should = clauses(body.get("should"), ctx)?;
    let must = clauses(body.get("must"), ctx)?;
    let filter = clauses(body.get("filter"), ctx)?;
    let must_not = clauses(body.get("must_not"), ctx)?;
    // Resolved here, because this is where the clause count is known.
    // With nothing but `must_not` there is nothing to count either, and the
    // option says nothing.
    let countable = !(must.is_empty() && should.is_empty() && filter.is_empty());
    let required = minimum_should_match(body)?
        .filter(|_| countable)
        .map(|m| m.resolve(should.len()));
    let empty = must.is_empty() && filter.is_empty() && must_not.is_empty() && should.is_empty();
    // More than there are is not all of them: it cannot be met. The clauses
    // have been translated all the same, so what is wrong in them is said.
    if required.is_some_and(|n| n > should.len()) && !empty {
        return Ok(Query::MatchNone);
    }
    let q = Query::Bool {
        must,
        should,
        filter,
        must_not,
        // None at all is the same as not saying: one, unless something else
        // has to match.
        minimum_should_match: required.filter(|n| *n > 0).map(|n| n as i32),
    };
    Ok(boost_wrap(q, opt_f32(body, "boost")))
}

fn dis_max(body: &Value, ctx: &Ctx) -> Result<Query> {
    only_keys(
        "dis_max",
        body,
        &["queries", "tie_breaker", "boost", "_name"],
    )?;
    let ctx = &ctx.inside(opt_f32(body, "boost"));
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
    // No boost reaches a clause whose score is thrown away.
    let ctx = &Ctx {
        outer_boost: 1.0,
        ..ctx.clone()
    };
    Ok(Query::ConstScore {
        query: Box::new(translate_query_at(inner, ctx)?),
        boost: opt_f32(body, "boost"),
    })
}

/// `boosting`: keep the positive clause, demote anything also matching `negative`.
///
/// Two clauses a document can match only one of: the positive without the
/// negative, and the positive with it at `negative_boost` times the score.
/// That is Elasticsearch's own arithmetic.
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
    let negative_boost = opt_f32(body, "negative_boost")
        .filter(|b| *b >= 0.0)
        .ok_or_else(|| bad("`boosting` needs a `negative_boost` of 0 or more"))?;
    let ctx = &ctx.inside(opt_f32(body, "boost"));
    let positive = translate_query_at(positive, ctx)?;
    let negative = translate_query_at(negative, ctx)?;
    let bool_of = |should, must, filter, must_not| Query::Bool {
        must,
        should,
        filter,
        must_not,
        minimum_should_match: None,
    };
    let demoted = Query::Boost {
        query: Box::new(bool_of(
            vec![],
            vec![positive.clone()],
            vec![negative.clone()],
            vec![],
        )),
        boost: negative_boost,
    };
    let kept = bool_of(vec![], vec![positive], vec![], vec![negative]);
    let q = bool_of(vec![kept, demoted], vec![], vec![], vec![]);
    Ok(boost_wrap(q, opt_f32(body, "boost")))
}

fn ids(body: &Value) -> Result<Query> {
    options("ids", body, &["values"])?;
    let values = body
        .get("values")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("`ids` needs `values`"))?
        .iter()
        .map(|x| x.clone().into())
        .collect();
    let q = Query::Terms {
        field: "_id".to_string(),
        values,
    };
    Ok(boost_wrap(q, opt_f32(body, "boost")))
}

/// `rank_feature`: rank by a stored number rather than by text.
///
/// Elasticsearch has a field type for this; Wagon expresses the same idea with a
/// fast field or a counter read from an expression, which is more general -- the
/// saturation and logarithm functions are the same ones. The translation is
/// therefore to a `script_score` over the equivalent expression.
fn rank_feature(body: &Value) -> Result<Query> {
    options(
        "rank_feature",
        body,
        &["field", "saturation", "log", "sigmoid", "linear"],
    )?;
    let field = opt_str(body, "field").ok_or_else(|| bad("`rank_feature` needs a `field`"))?;
    let boost = opt_f32(body, "boost").unwrap_or(1.0);
    let expr = if let Some(sat) = body.get("saturation") {
        // Elasticsearch derives a pivot nobody gave from the indexed data, and
        // there is no number to put in its place that ranks the same.
        let pivot = opt_f32(sat, "pivot")
            .ok_or_else(|| bad("`rank_feature` `saturation` needs a `pivot`"))?;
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

pub(crate) fn boost_wrap(q: Query, boost: Option<f32>) -> Query {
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
/// Elasticsearch also takes a top-level `knn` beside `query`. Wagon implements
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
    options(
        "knn",
        body,
        &[
            "field",
            "query_vector",
            "vector",
            "query_vector_builder",
            "k",
            "num_candidates",
            "filter",
        ],
    )?;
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
             vector. Wagon does not run models; send the vector"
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
    let q = match obj.get("filter") {
        None => knn,
        Some(f) => {
            let filters = match f {
                Value::Array(a) => a
                    .iter()
                    .map(|q| translate_query_at(q, ctx))
                    .collect::<Result<Vec<_>>>()?,
                other => vec![translate_query_at(other, ctx)?],
            };
            Query::Bool {
                must: vec![knn],
                should: vec![],
                must_not: vec![],
                filter: filters,
                minimum_should_match: None,
            }
        }
    };
    Ok(boost_wrap(q, opt_f32(body, "boost")))
}
