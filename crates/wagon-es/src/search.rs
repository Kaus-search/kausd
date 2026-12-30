//! Elasticsearch search bodies and aggregations to Wagon equivalents.

use std::collections::BTreeMap;

use serde_json::Value;
use wagon_core::query::{Query, ScoreMode};
use wagon_core::search::{Aggregation, SearchRequest, SortKey};
use wagon_core::{Result, WagonError};

use crate::query::{boost_wrap, translate_query_at, Ctx};

fn bad(msg: impl Into<String>) -> WagonError {
    WagonError::Query(msg.into())
}

/// Translate an `_search` body for `index`.
pub fn translate_search(index: &str, body: &Value) -> Result<SearchRequest> {
    translate_search_at(index, body, &Ctx::default())
}

/// Translate a search body against a known instant.
///
/// Taking the instant once, here, is what stops the two bounds of a range --
/// or two different ranges in one query -- resolving `now` to different
/// milliseconds and quietly disagreeing about the window they describe.
/// Every top-level key `translate_search_at` reads.
///
/// Kept beside it, and checked against it by a test that reads this file, so
/// the two cannot drift apart.
pub const SEARCH_BODY_KEYS: &[&str] = &[
    "_source",
    "aggregations",
    "aggs",
    "from",
    "highlight",
    "min_score",
    "post_filter",
    "query",
    "search_after",
    "size",
    "sort",
    "timeout",
    "track_total_hits",
];

/// Top-level keys in a search body that Wagon does not read, in the order given.
///
/// Elasticsearch refuses an unknown key outright. Wagon does not, because that
/// would also refuse every body carrying a field it has not implemented yet,
/// and a migration should not stop on a key nobody depends on. But silence is
/// the wrong other extreme: `{"quary": ...}` is a typo that turns a filtered
/// search into a match_all over the whole index, and the caller sees ten
/// results and no reason to doubt them.
///
/// So the search route reports these under `wagon_notes`, the same way
/// `PUT /{index}` reports a mapping field it could not represent.
pub fn unknown_search_keys(body: &Value) -> Vec<String> {
    let Some(obj) = body.as_object() else {
        return Vec::new();
    };
    obj.keys()
        // `suggest` is read, by `crate::suggest`: it is not part of the search.
        .filter(|k| !SEARCH_BODY_KEYS.contains(&k.as_str()) && *k != "suggest")
        .cloned()
        .collect()
}

/// Keys OpenSearch and Elasticsearch read that decide which documents come back
/// or in what order, with what to do instead. Wagon reads none of them here.
///
/// These are refused where any other unread key is only noted. A caller who
/// leaves `fields` unread misses something it can see is missing; one who
/// leaves `collapse` unread gets ordinary-looking hits that answer a different
/// question.
const REFUSED_BODY_KEYS: &[(&str, &str)] = &[
    (
        "collapse",
        "`POST /v1/indices/{index}/_search` has a `collapse` of its own",
    ),
    ("rescore", "put the second score in a `script_score` query"),
    ("knn", "send `knn` as a clause inside `query`"),
    ("retriever", "send the search it describes as `query`"),
    ("rank", "send one query and score it with `script_score`"),
    ("search_pipeline", "Wagon has no search pipelines"),
    ("indices_boost", "Wagon searches one index at a time"),
    (
        "slice",
        "every slice would return every document; walk the whole result with one scroll",
    ),
    (
        "pit",
        "Wagon holds no point in time; use a scroll for a view that does not move",
    ),
];

/// Refuse what [`REFUSED_BODY_KEYS`] names. An empty one asks for nothing.
fn refuse_unhonoured(body: &Value) -> Result<()> {
    for (key, instead) in REFUSED_BODY_KEYS {
        let asks = match body.get(*key) {
            None | Some(Value::Null) => false,
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(o)) => !o.is_empty(),
            Some(_) => true,
        };
        if asks {
            return Err(bad(format!(
                "`{key}` in a search body is not supported, and leaving it out would \
                 change the answer: {instead}"
            )));
        }
    }
    Ok(())
}

/// Where a query gives one of its clauses a `_name`.
///
/// Elasticsearch answers which of the named clauses each hit matched, under
/// `matched_queries`. Wagon does not, and a caller that reads it would take
/// its absence for "none of them".
pub fn named_clauses(body: &Value) -> Vec<String> {
    fn named(v: &Value) -> bool {
        match v {
            Value::Object(o) => o.iter().any(|(k, v)| k == "_name" || named(v)),
            Value::Array(items) => items.iter().any(named),
            _ => false,
        }
    }
    ["query", "post_filter"]
        .iter()
        .filter(|key| body.get(**key).is_some_and(named))
        .map(|key| format!("{key}._name"))
        .collect()
}

pub fn translate_search_at(index: &str, body: &Value, ctx: &Ctx) -> Result<SearchRequest> {
    let empty = Value::Object(Default::default());
    let body = if body.is_null() { &empty } else { body };

    // A search body has to be an object, and saying so here is not pedantry.
    // Every field below is read with `Value::get`, which answers `None` for
    // any other kind of value -- so a body wrapped in brackets, which is the
    // slip people actually make, loses its `query` without a word and comes
    // back as a match_all over the whole index. The user gets ten documents,
    // HTTP 200, and no sign that the filter they wrote was dropped.
    //
    // Elasticsearch answers that body with a 400 `parsing_exception`, and a
    // wrong answer is worse than an error.
    if !body.is_object() {
        let kind = match body {
            Value::Array(_) => "an array",
            Value::String(_) => "a string",
            Value::Number(_) => "a number",
            Value::Bool(_) => "a boolean",
            _ => "not an object",
        };
        return Err(bad(format!(
            "a search body must be an object, found {kind}. A body wrapped in `[` and `]` is the usual cause; send the object itself"
        )));
    }

    refuse_unhonoured(body)?;

    let query = match body.get("query") {
        Some(q) => translate_query_at(q, ctx)?,
        None => Query::MatchAll,
    };

    // `min_score` drops documents before anything else sees them, so it is
    // part of the query: the hits, the total and the aggregations all narrow.
    let query = match body.get("min_score") {
        None | Some(Value::Null) => query,
        Some(v) => Query::ScriptScore {
            query: Box::new(query),
            expr: "score()".to_string(),
            mode: ScoreMode::Replace,
            min_score: Some(
                v.as_f64()
                    .ok_or_else(|| bad(format!("`min_score` must be a number, found {v}")))?
                    as f32,
            ),
        },
    };

    let post_filter = match body.get("post_filter") {
        None | Some(Value::Null) => None,
        Some(q) => Some(translate_query_at(q, ctx)?),
    };

    // Whether the values fit the sort is checked against the schema, further
    // in; what can be said here is that they are values at all.
    let search_after = match body.get("search_after") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(values)) if !values.is_empty() => values
            .iter()
            .cloned()
            .map(wagon_core::Value::from)
            .collect(),
        Some(other) => {
            return Err(bad(format!(
                "`search_after` must be a list holding one value per sort key, found {other}"
            )))
        }
    };

    let from = uint_field(body, "from", 0)?;
    let size = uint_field(body, "size", 10)?;

    // `_source` is `false`, a list of fields, or an object of includes.
    let source = match body.get("_source") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Bool(true)) => Vec::new(),
        Some(Value::Bool(false)) => vec!["__none__".to_string()],
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Some(Value::Object(o)) => str_list(o.get("includes")),
        Some(other) => return Err(bad(format!("`_source` cannot be {other}"))),
    };

    // `excludes` used to be parsed and thrown away: a caller that asked for a
    // field to be left out got it back, with HTTP 200 and nothing to say the
    // instruction had been dropped.
    let source_exclude = match body.get("_source") {
        Some(Value::Object(o)) => str_list(o.get("excludes")),
        _ => Vec::new(),
    };

    let sort = translate_sort(body.get("sort"))?;
    let aggs = match body.get("aggs").or_else(|| body.get("aggregations")) {
        Some(a) => translate_aggs(a, ctx)?,
        None => BTreeMap::new(),
    };

    // Elasticsearch writes a timeout as `"200ms"` or `"2s"`.
    let timeout_ms = match body.get("timeout") {
        Some(Value::String(s)) => Some(parse_duration_ms(s)?),
        Some(Value::Number(n)) => n.as_u64(),
        _ => None,
    };

    let track_total_hits = match body.get("track_total_hits") {
        Some(Value::Bool(b)) => *b,
        // A number means "count exactly up to here"; Wagon counts exactly or not
        // at all, and counting is the safer reading of a caller who asked.
        Some(Value::Number(_)) => true,
        _ => false,
    };

    let highlight = translate_highlight(body.get("highlight"))?;

    // `script.params` live inside the clause that declares them; a Wagon
    // request carries one flat map. Gather them before the request is built,
    // or every `params.x` in a script reads null.
    let mut script_params: BTreeMap<String, wagon_core::Value> = BTreeMap::new();
    let mut collisions = Vec::new();
    collect_script_params(body, &mut script_params, &mut collisions);
    if !collisions.is_empty() {
        collisions.sort();
        collisions.dedup();
        return Err(bad(format!(
            "two scripts in this request give different values for {}. Wagon \
             compiles one expression for the whole request, so a parameter \
             name means one thing in it; rename one of them",
            collisions.join(", ")
        )));
    }

    Ok(SearchRequest {
        rerank: None,
        index: index.to_string(),
        query,
        from,
        size,
        sort,
        collapse: None,
        aggs,
        source,
        source_exclude,
        params: script_params,
        timeout_ms,
        track_total_hits,
        cursor: None,
        // OpenSearch carries `routing` in the query string rather than the
        // body, so it is attached by the route layer that can see it.
        routing: None,
        highlight,
        search_after,
        post_filter,
    })
}

/// Collect `script.params` from anywhere in a query body.
///
/// Elasticsearch scopes params to the script that declares them. A Wagon
/// request carries one flat map, because an expression is compiled once for
/// the whole request and evaluated per document; there is no per-clause scope
/// to put them in. In practice a search carries one scoring script, so the
/// difference does not arise -- but when two scripts do name the same key,
/// the first one wins and the collision is not silent at the point it
/// matters, because `params_collision` reports it.
///
/// Without this, every `params.x` in a Painless script read null: the script
/// compiled, scored every document the same, and said nothing. A scoring
/// function that silently returns a constant is the worst failure available
/// to a search engine, because the results look ordered and are not.
fn collect_script_params(
    body: &Value,
    out: &mut BTreeMap<String, wagon_core::Value>,
    collisions: &mut Vec<String>,
) {
    match body {
        Value::Object(map) => {
            if let Some(Value::Object(p)) = map.get("script").and_then(|s| s.get("params")) {
                for (k, v) in p {
                    // Wagon has its own Value; a date arrives as epoch
                    // milliseconds either way, so From does the whole job.
                    let converted = wagon_core::Value::from(v.clone());
                    match out.get(k) {
                        Some(existing) if *existing != converted => collisions.push(k.clone()),
                        Some(_) => {}
                        None => {
                            out.insert(k.clone(), converted);
                        }
                    }
                }
            }
            for v in map.values() {
                collect_script_params(v, out, collisions);
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_script_params(v, out, collisions);
            }
        }
        _ => {}
    }
}

/// Elasticsearch's `highlight` block.
///
/// What is accepted is `fields`, `pre_tags`, `post_tags` and `fragment_size`.
/// Everything else Elasticsearch understands -- `number_of_fragments`,
/// `type`, `fragmenter`, `require_field_match`, `highlight_query`, the
/// matrix of boundary options -- is **refused by name**. Accepting and
/// ignoring them is the worse failure: a caller who asks for five fragments
/// and gets one has a bug in their result list and no way to find it from
/// here.
/// A list of field names from `_source`'s object form.
fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `from` and `size`: a number, or a string holding one.
///
/// Elasticsearch coerces `"size": "20"`, and plenty of clients send it that
/// way -- a form value or a templated query arrives as a string. Reading it
/// with `as_u64` alone answers None for the string and falls back to the
/// default, so the caller silently gets ten results after asking for twenty
/// and nothing says why. Coerce what Elasticsearch coerces, and refuse the
/// rest rather than quietly substituting a default.
fn uint_field(body: &Value, name: &str, default: usize) -> Result<usize> {
    match body.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => n.as_u64().map(|v| v as usize).ok_or_else(|| {
            bad(format!(
                "`{name}` must be a non-negative whole number, found {n}"
            ))
        }),
        Some(Value::String(s)) => s.trim().parse::<u64>().map(|v| v as usize).map_err(|_| {
            bad(format!(
                "`{name}` must be a non-negative whole number, found the string {s:?}"
            ))
        }),
        Some(other) => Err(bad(format!(
            "`{name}` must be a non-negative whole number, found {other}"
        ))),
    }
}

fn translate_highlight(v: Option<&Value>) -> Result<Option<wagon_core::search::Highlight>> {
    use wagon_core::search::{Highlight, HighlightField};

    let Some(v) = v else { return Ok(None) };
    let obj = v
        .as_object()
        .ok_or_else(|| bad("`highlight` must be an object".to_string()))?;

    let mut out = Highlight::default();
    for (k, val) in obj {
        match k.as_str() {
            "fields" => {}
            "pre_tags" | "post_tags" => {
                // Elasticsearch takes a list, and cycles it per fragment. One
                // tag is the only form that means one thing.
                let tag = match val {
                    Value::String(s) => s.clone(),
                    Value::Array(a) if a.len() == 1 => a[0]
                        .as_str()
                        .ok_or_else(|| bad(format!("`{k}` must hold a string")))?
                        .to_string(),
                    Value::Array(_) => {
                        return Err(bad(format!(
                            "`{k}` with several tags is not supported: Elasticsearch cycles them per fragment, and Wagon returns one tag pair for every match"
                        )))
                    }
                    other => return Err(bad(format!("`{k}` cannot be {other}"))),
                };
                if k == "pre_tags" {
                    out.pre_tag = tag;
                } else {
                    out.post_tag = tag;
                }
            }
            other => {
                return Err(bad(format!(
                    "`highlight.{other}` is not supported. Wagon understands `fields`, `pre_tags`, `post_tags`, and `fragment_size` within a field"
                )))
            }
        }
    }

    let fields = obj
        .get("fields")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("`highlight` needs a `fields` object".to_string()))?;
    if fields.is_empty() {
        return Err(bad(
            "`highlight.fields` is empty, so nothing would be highlighted".to_string(),
        ));
    }
    for (name, settings) in fields {
        let mut f = HighlightField::default();
        if let Some(o) = settings.as_object() {
            for (k, val) in o {
                match k.as_str() {
                    "fragment_size" => {
                        f.fragment_size = Some(val.as_u64().ok_or_else(|| {
                            bad(format!("`fragment_size` on `{name}` must be a number"))
                        })? as usize)
                    }
                    other => {
                        return Err(bad(format!(
                            "`highlight.fields.{name}.{other}` is not supported. Wagon understands `fragment_size`"
                        )))
                    }
                }
            }
        }
        out.fields.insert(name.clone(), f);
    }
    Ok(Some(out))
}

/// Elasticsearch time values: `500ms`, `30s`, `5m`, `2h`, `1d`. A bare number
/// is milliseconds, which is what Elasticsearch does for a timeout.
pub fn parse_duration_ms(s: &str) -> Result<u64> {
    let t = s.trim();
    let (num, mult) = if let Some(v) = t.strip_suffix("ms") {
        (v, 1)
    } else if let Some(v) = t.strip_suffix('s') {
        (v, 1000)
    } else if let Some(v) = t.strip_suffix('m') {
        (v, 60_000)
    } else if let Some(v) = t.strip_suffix('h') {
        (v, 3_600_000)
    } else if let Some(v) = t.strip_suffix('d') {
        (v, 86_400_000)
    } else {
        (t, 1)
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .ok_or_else(|| bad(format!("cannot read {s:?} as a duration")))
}

/// Elasticsearch's `sort`: a string, an object, or a list of either.
///
/// A document without the field comes last whichever way the sort goes, which
/// is not what `/v1` does: there it is the smallest value there is.
fn translate_sort(v: Option<&Value>) -> Result<Vec<SortKey>> {
    let Some(v) = v else { return Ok(Vec::new()) };
    let items: Vec<&Value> = match v {
        Value::Array(a) => a.iter().collect(),
        other => vec![other],
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::String(f) => out.push(SortKey {
                field: f.clone(),
                desc: false,
                expr: None,
                missing_last: true,
            }),
            Value::Object(o) => {
                for (field, spec) in o {
                    let desc = match spec {
                        Value::String(s) => s.eq_ignore_ascii_case("desc"),
                        Value::Object(so) => {
                            for key in so.keys() {
                                if key != "order" && key != "missing" {
                                    return Err(bad(format!(
                                        "sort on `{field}` has no `{key}`. Wagon reads `order` \
                                         and `missing`: `mode` would change which documents \
                                         come first, so it is refused rather than accepted \
                                         and ignored"
                                    )));
                                }
                            }
                            so.get("order")
                                .and_then(Value::as_str)
                                .map(|s| s.eq_ignore_ascii_case("desc"))
                                .unwrap_or(false)
                        }
                        other => {
                            return Err(bad(format!("cannot read sort direction from {other}")))
                        }
                    };
                    let missing = spec.get("missing").and_then(Value::as_str);
                    if spec.get("missing").is_some()
                        && missing != Some("_last")
                        && (missing != Some("_first") || desc)
                    {
                        return Err(bad(format!(
                            "sort on `{field}`: Wagon puts documents without the field last, \
                             or first in an ascending sort with `\"missing\": \"_first\"`"
                        )));
                    }
                    out.push(SortKey {
                        field: field.clone(),
                        desc,
                        expr: None,
                        missing_last: missing != Some("_first"),
                    });
                }
            }
            other => return Err(bad(format!("cannot read {other} as a sort key"))),
        }
    }
    Ok(out)
}

/// Translate an `aggs` object.
pub fn translate_aggs(v: &Value, ctx: &Ctx) -> Result<BTreeMap<String, Aggregation>> {
    let obj = v
        .as_object()
        .ok_or_else(|| bad("`aggs` must be an object"))?;
    let mut out = BTreeMap::new();
    for (name, spec) in obj {
        out.insert(name.clone(), translate_agg(name, spec, ctx)?);
    }
    Ok(out)
}

/// Every key each aggregation type reads, by type.
///
/// Kept beside `translate_agg` and checked against it by a test that reads
/// this file, so a type added there without a list here fails the build's
/// tests rather than reporting every one of its keys as unknown.
///
/// Some of these keys are read only to refuse them -- `hdr`, `tdigest`,
/// `other_bucket` -- and that is the point:
/// they get a considered error, not a note saying nothing happened.
///
/// `filter` is absent on purpose. Its body is a query clause, and
/// `translate_query_at` already insists on exactly one key naming its type,
/// so an unknown key there is a hard error before this ever runs.
pub const AGG_KEYS: &[(&str, &[&str])] = &[
    ("terms", &["field", "size"]),
    ("cardinality", &["field"]),
    ("value_count", &["field"]),
    ("stats", &["field"]),
    ("min", &["field"]),
    ("max", &["field"]),
    ("avg", &["field"]),
    ("sum", &["field"]),
    ("percentiles", &["field", "percents", "hdr", "tdigest"]),
    ("percentile_ranks", &["field", "values", "hdr", "tdigest"]),
    // `sort`, `from`, `_source` and the rest of Elasticsearch's `top_hits`
    // body are deliberately absent, so `unknown_agg_keys` notes them. They
    // are not merely unread: `sort` in particular would change which
    // documents come back, and a request that asked for the newest and
    // silently got the best-scoring is wrong in a way the caller cannot see.
    // The parser below refuses those two outright rather than noting them.
    ("top_hits", &["size"]),
    (
        "date_histogram",
        &[
            "field",
            "fixed_interval",
            "interval",
            "calendar_interval",
            "time_zone",
            "min_doc_count",
        ],
    ),
    (
        "histogram",
        &[
            "field",
            "fixed_interval",
            "interval",
            "calendar_interval",
            "time_zone",
            "min_doc_count",
        ],
    ),
    ("range", &["field", "ranges"]),
    ("filters", &["filters", "other_bucket", "other_bucket_key"]),
];

/// The keys one entry of a `range` aggregation's `ranges` list is read for.
const RANGE_BUCKET_KEYS: &[&str] = &["key", "from", "to"];

/// Keys inside an `aggs` block that Wagon does not read, as dotted paths.
///
/// The same reasoning as [`unknown_search_keys`], one level down, and the
/// same bug: `{"terms": {"field": "cat", "siz": 1}}` is answered with every
/// bucket instead of one, and `{"from": 10}` misspelt `form` becomes a range
/// open at the bottom. Both look like results rather than mistakes.
///
/// A type this does not know is left alone: `translate_agg` will refuse it
/// with a better message than anything that could be said here.
pub fn unknown_agg_keys(aggs: &Value) -> Vec<String> {
    let mut out = Vec::new();
    walk_aggs(aggs, "", &mut out);
    out
}

fn walk_aggs(aggs: &Value, prefix: &str, out: &mut Vec<String>) {
    let Some(block) = aggs.as_object() else {
        return;
    };
    for (name, spec) in block {
        let Some(spec) = spec.as_object() else {
            continue;
        };
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };

        for (kind, body) in spec {
            if kind == "aggs" || kind == "aggregations" {
                walk_aggs(body, &format!("{path}.{kind}"), out);
                continue;
            }
            // `filter` holds a query, which is validated far more strictly
            // elsewhere; anything else is matched against its type's keys.
            if kind == "filter" {
                continue;
            }
            let Some(known) = AGG_KEYS.iter().find(|(k, _)| k == kind).map(|(_, v)| *v) else {
                continue;
            };
            let Some(body) = body.as_object() else {
                continue;
            };
            for key in body.keys() {
                if !known.contains(&key.as_str()) {
                    out.push(format!("{path}.{kind}.{key}"));
                }
            }
            // One level further for `range`, whose buckets are read field by
            // field and so can lose a bound to a typo in exactly the same way.
            if kind == "range" {
                if let Some(list) = body.get("ranges").and_then(Value::as_array) {
                    for (i, entry) in list.iter().enumerate() {
                        let Some(entry) = entry.as_object() else {
                            continue;
                        };
                        for key in entry.keys() {
                            if !RANGE_BUCKET_KEYS.contains(&key.as_str()) {
                                out.push(format!("{path}.range.ranges[{i}].{key}"));
                            }
                        }
                    }
                }
            }
        }
    }
}

fn translate_agg(name: &str, spec: &Value, ctx: &Ctx) -> Result<Aggregation> {
    let obj = spec
        .as_object()
        .ok_or_else(|| bad(format!("aggregation `{name}` must be an object")))?;
    let sub = obj
        .get("aggs")
        .or_else(|| obj.get("aggregations"))
        .map(|a| translate_aggs(a, ctx))
        .transpose()?
        .unwrap_or_default();
    let (kind, body) = obj
        .iter()
        .find(|(k, _)| k.as_str() != "aggs" && k.as_str() != "aggregations")
        .ok_or_else(|| bad(format!("aggregation `{name}` names no type")))?;

    // Only an aggregation with buckets can hold others. Refused rather than
    // dropped, which would answer without numbers that were asked for.
    const BUCKETS: [&str; 6] = [
        "terms",
        "range",
        "date_histogram",
        "histogram",
        "filter",
        "filters",
    ];
    if !sub.is_empty() && !BUCKETS.contains(&kind.as_str()) {
        return Err(bad(format!(
            "aggregation `{name}`: `{kind}` has no buckets to hold sub-aggregations. Put them \
             beside it, or under one of {}",
            BUCKETS.join(", ")
        )));
    }

    let field = |b: &Value| -> Result<String> {
        b.get("field")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| bad(format!("aggregation `{name}` needs a `field`")))
    };

    match kind.as_str() {
        "terms" => Ok(Aggregation::Terms {
            field: field(body)?,
            size: body.get("size").and_then(Value::as_u64).unwrap_or(10) as usize,
            aggs: sub,
        }),
        "cardinality" => Ok(Aggregation::Cardinality {
            field: field(body)?,
        }),
        "value_count" => Ok(Aggregation::ValueCount {
            field: field(body)?,
        }),
        "top_hits" => {
            // Refused, not noted. Everything else unknown in an aggregation
            // body is reported through `wagon_notes` and ignored, because
            // refusing would break migrations over parameters that only
            // affect presentation. These two choose the documents, so
            // accepting and ignoring them answers a different question than
            // the one asked.
            for (key, what) in [
                ("sort", "orders the documents"),
                ("from", "skips documents"),
            ] {
                if body.get(key).is_some() {
                    return Err(WagonError::BadRequest(format!(
                        "`top_hits` does not support `{key}` yet, and it {what}, \
                         so it is refused rather than ignored. Wagon orders a \
                         bucket's documents by score, the same order a search \
                         with no `sort` uses."
                    )));
                }
            }
            Ok(Aggregation::TopHits {
                size: match body.get("size") {
                    None => 3,
                    Some(v) => v.as_u64().ok_or_else(|| {
                        WagonError::BadRequest(format!(
                            "`top_hits` size must be a whole number, not {v}"
                        ))
                    })? as usize,
                },
            })
        }
        "stats" => Ok(Aggregation::Stats {
            field: field(body)?,
        }),
        "min" | "max" | "avg" | "sum" => Ok(Aggregation::Stats {
            field: field(body)?,
        }),
        "percentiles" | "percentile_ranks" => {
            let numbers = |key: &str| -> Result<Option<Vec<f64>>> {
                let Some(v) = body.get(key) else {
                    return Ok(None);
                };
                v.as_array()
                    .and_then(|list| list.iter().map(Value::as_f64).collect())
                    .map(Some)
                    .ok_or_else(|| bad(format!("`{key}` must be an array of numbers")))
            };
            if body.get("hdr").is_some() || body.get("tdigest").is_some() {
                return Err(bad(
                    "`hdr` and `tdigest` tune Elasticsearch's own sketches. Wagon uses \
                     one sketch with a fixed, published error and nothing to tune, so \
                     accepting these would imply a knob that does not exist"
                        .to_string(),
                ));
            }
            let field = field(body)?;
            if kind == "percentile_ranks" {
                let values = numbers("values")?
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| bad(format!("aggregation `{name}` needs `values` to rank")))?;
                return Ok(Aggregation::PercentileRanks { field, values });
            }
            let percents = numbers("percents")?
                .unwrap_or_else(|| vec![1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0]);
            if let Some(p) = percents.iter().find(|p| !(0.0..=100.0).contains(*p)) {
                return Err(bad(format!("percentile {p} is outside 0 to 100")));
            }
            Ok(Aggregation::Percentiles { field, percents })
        }
        "date_histogram" | "histogram" => {
            let calendar = body
                .get("calendar_interval")
                .map(|v| calendar_unit(name, v))
                .transpose()?;
            let offset_ms = match body.get("time_zone").and_then(Value::as_str) {
                Some(tz) => fixed_offset(tz)?,
                None => 0,
            };
            if kind == "histogram" && (calendar.is_some() || offset_ms != 0) {
                return Err(bad(format!(
                    "aggregation `{name}` is a `histogram`, which is over numbers and has \
                     no calendar or time zone. Use `date_histogram`"
                )));
            }
            if calendar.is_some()
                && (body.get("fixed_interval").is_some() || body.get("interval").is_some())
            {
                return Err(bad(format!(
                    "aggregation `{name}` gives a `calendar_interval` and another interval; \
                     it takes one"
                )));
            }
            if let Some(f) = body.get("interval").and_then(Value::as_f64) {
                // Cut to a whole number it would answer with other buckets.
                if f.fract() != 0.0 {
                    return Err(bad(format!(
                        "aggregation `{name}` has an `interval` of {f}; Wagon's buckets are \
                         a whole number wide"
                    )));
                }
            }
            let interval_ms = match body.get("fixed_interval").and_then(Value::as_str) {
                Some(spec) => parse_fixed_interval(spec)?,
                None if calendar.is_some() => 0,
                None => match body.get("interval") {
                    // `histogram` over a plain number takes a bare numeric
                    // interval; `date_histogram`'s deprecated `interval` took
                    // either. Both arrive here as milliseconds.
                    Some(v) => v
                        .as_f64()
                        .map(|f| f as i64)
                        .or_else(|| v.as_str().and_then(|t| parse_fixed_interval(t).ok()))
                        .ok_or_else(|| {
                            bad(format!(
                                "aggregation `{name}` has an `interval` that is \
                                         neither a number nor a duration"
                            ))
                        })?,
                    None => {
                        return Err(bad(format!(
                            "aggregation `{name}` needs a `fixed_interval`, such as \
                             \"1h\" or \"7d\", or a `calendar_interval`, such as \"month\""
                        )))
                    }
                },
            };
            Ok(Aggregation::DateHistogram {
                field: field(body)?,
                interval_ms,
                calendar,
                offset_ms,
                min_doc_count: body
                    .get("min_doc_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                aggs: sub,
            })
        }
        "range" => {
            let ranges = body
                .get("ranges")
                .and_then(Value::as_array)
                .ok_or_else(|| bad(format!("range aggregation `{name}` needs `ranges`")))?;
            let mut ranges: Vec<_> = ranges
                .iter()
                .map(|r| {
                    let from = r.get("from").and_then(Value::as_f64);
                    let to = r.get("to").and_then(Value::as_f64);
                    // `5.0-20.5`: a client may look its bucket up by this.
                    let side = |v: Option<f64>| v.map_or("*".to_string(), |v| format!("{v:?}"));
                    let key = r.get("key").and_then(Value::as_str).map(str::to_string);
                    wagon_core::search::RangeBucket {
                        key: key.or_else(|| Some(format!("{}-{}", side(from), side(to)))),
                        from,
                        to,
                    }
                })
                .collect();
            // In order of where they start, whatever order they were asked in.
            ranges.sort_by(|a, b| {
                let low = |r: &wagon_core::search::RangeBucket| r.from.unwrap_or(f64::NEG_INFINITY);
                let high = |r: &wagon_core::search::RangeBucket| r.to.unwrap_or(f64::INFINITY);
                low(a).total_cmp(&low(b)).then(high(a).total_cmp(&high(b)))
            });
            Ok(Aggregation::Range {
                field: field(body)?,
                ranges,
                aggs: sub,
            })
        }
        "filter" => Ok(Aggregation::Filter {
            query: Box::new(translate_query_at(body, ctx)?),
            aggs: sub,
        }),
        "filters" => {
            // Elasticsearch spells this two ways. Named:
            //   {"filters": {"filters": {"hot": q1, "cold": q2}}}
            // and anonymous, where position is the only name a bucket has:
            //   {"filters": {"filters": [q1, q2]}}
            // The answer's shape follows: an object for the first, a list
            // for the second.
            let inner = body
                .get("filters")
                .ok_or_else(|| bad(format!("`filters` aggregation `{name}` needs `filters`")))?;
            if body.get("other_bucket").is_some() || body.get("other_bucket_key").is_some() {
                return Err(bad(format!(
                    "`filters` aggregation `{name}`: `other_bucket` is not \
                     supported. The buckets here are independent filters and a \
                     document may be in several, so \"everything else\" is a \
                     `must_not` of all of them -- which is what it would have \
                     to compute, and is clearer written out."
                )));
            }
            let (buckets, anonymous) = match inner {
                Value::Object(map) => (
                    map.iter()
                        .map(|(k, q)| {
                            Ok(wagon_core::search::FilterBucket {
                                key: k.clone(),
                                query: translate_query_at(q, ctx)?,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?,
                    false,
                ),
                Value::Array(list) => (
                    list.iter()
                        .enumerate()
                        .map(|(i, q)| {
                            Ok(wagon_core::search::FilterBucket {
                                key: i.to_string(),
                                query: translate_query_at(q, ctx)?,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?,
                    true,
                ),
                _ => {
                    return Err(bad(format!(
                        "`filters` aggregation `{name}`: `filters` is a map of \
                         named queries or a list of queries"
                    )))
                }
            };
            if buckets.is_empty() {
                return Err(bad(format!(
                    "`filters` aggregation `{name}` names no buckets"
                )));
            }
            Ok(Aggregation::Filters {
                buckets,
                aggs: sub,
                anonymous,
            })
        }
        other => Err(bad(format!(
            "aggregation `{name}`: `{other}` is not implemented"
        ))),
    }
}

/// `function_score` and `script_score`, which both end up as a Wagon expression.
pub fn script_score(kind: &str, body: &Value, ctx: &Ctx) -> Result<Query> {
    let is_function_score = kind == "function_score";
    // A function may be written straight into a `function_score` that has only
    // the one.
    let one = ["script_score", "field_value_factor", "weight"];
    let known: &[&str] = if is_function_score {
        &[
            "query",
            "functions",
            "script_score",
            "field_value_factor",
            "weight",
            "score_mode",
            "boost_mode",
            "max_boost",
            "min_score",
            "boost",
            "_name",
        ]
    } else {
        &["query", "script", "min_score", "boost", "_name"]
    };
    crate::query::only_keys(kind, body, known)?;

    let number = |key: &str| match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(Some)
            .ok_or_else(|| bad(format!("`{key}` must be a number, found {v}"))),
    };

    let boost = number("boost")?.map_or(1.0, |b| b as f32);
    let inner_ctx = if is_function_score {
        ctx.inside(Some(boost))
    } else {
        Ctx {
            outer_boost: 1.0,
            ..ctx.clone()
        }
    };
    let inner = match body.get("query") {
        Some(q) => translate_query_at(q, &inner_ctx)?,
        None => Query::MatchAll,
    };

    let (expr, mode) = if is_function_score {
        let functions = match body.get("functions") {
            Some(Value::Array(list)) => {
                if let Some(beside) = one.iter().find(|k| body.get(**k).is_some()) {
                    return Err(bad(format!(
                        "`function_score` has `functions` and `{beside}` beside them; put it in \
                         the list"
                    )));
                }
                list.clone()
            }
            Some(other) => return Err(bad(format!("`functions` must be a list, found {other}"))),
            None => {
                let single: serde_json::Map<String, Value> = one
                    .iter()
                    .filter_map(|k| Some((k.to_string(), body.get(*k)?.clone())))
                    .collect();
                if single.is_empty() {
                    return Err(bad(format!(
                        "`{kind}` says nothing about a score: it has no `functions`, no \
                         `script_score`, no `field_value_factor` and no `weight`"
                    )));
                }
                vec![Value::Object(single)]
            }
        };
        let score_mode = body
            .get("score_mode")
            .and_then(Value::as_str)
            .unwrap_or("multiply");
        let mut expr = crate::functions::functions_to_expr(&functions, score_mode, ctx)?;
        // A cap on what the functions are worth, before the query's score
        // joins them.
        if let Some(cap) = number("max_boost")? {
            expr = format!("min({expr}, {cap:?})");
        }
        // Multiplying is Elasticsearch's default, where a `script_score`
        // replaces. Taking the wrong one would quietly throw away the text
        // relevance the query computed, or quietly keep it when it was meant
        // to be replaced.
        let mode = match body.get("boost_mode").and_then(Value::as_str) {
            None | Some("multiply") => ScoreMode::Multiply,
            Some("replace") => ScoreMode::Replace,
            Some("sum") => ScoreMode::Sum,
            Some("min") => ScoreMode::Min,
            Some("max") => ScoreMode::Max,
            Some("avg") => {
                expr = format!("((score() + {expr}) / 2.0)");
                ScoreMode::Replace
            }
            Some(other) => {
                return Err(bad(format!(
                    "boost_mode `{other}` is not one of multiply, replace, sum, avg, min and max"
                )))
            }
        };
        (expr, mode)
    } else {
        let script = body
            .get("script")
            .ok_or_else(|| bad(format!("`{kind}` needs a `script`")))?;
        (
            crate::functions::script_to_expr(kind, script)?,
            ScoreMode::Replace,
        )
    };

    let min_score = number("min_score")?.map(|f| f as f32);
    // Where the score is only multiplied, it is all the same whether a boost
    // comes before or after. Elsewhere a `function_score` starts from the
    // boosted score, a boost of a clause around it included, which is then taken
    // back off here because that clause applies it.
    let after = !is_function_score
        || (mode == ScoreMode::Multiply && min_score.is_none() && !expr.contains("score()"))
        || ctx.outer_boost == 0.0;
    if !after {
        return Ok(boost_wrap(
            Query::ScriptScore {
                query: Box::new(boost_wrap(inner, Some(ctx.outer_boost * boost))),
                expr,
                mode,
                min_score,
            },
            Some(1.0 / ctx.outer_boost),
        ));
    }
    // The bar is for the boosted score, and is held up against the plain one.
    let min_score = min_score.map(|min| match ctx.outer_boost * boost {
        0.0 if min > 0.0 => f32::MAX,
        0.0 => 0.0,
        by => min / by,
    });
    Ok(boost_wrap(
        Query::ScriptScore {
            query: Box::new(inner),
            expr,
            mode,
            min_score,
        },
        Some(boost),
    ))
}

/// A `calendar_interval`: one of a unit, by its name or as `1M`.
fn calendar_unit(name: &str, v: &Value) -> Result<wagon_core::date::CalendarUnit> {
    use wagon_core::date::CalendarUnit::*;
    Ok(match v.as_str().unwrap_or_default() {
        "minute" | "1m" => Minute,
        "hour" | "1h" => Hour,
        "day" | "1d" => Day,
        "week" | "1w" => Week,
        "month" | "1M" => Month,
        "quarter" | "1q" => Quarter,
        "year" | "1y" => Year,
        _ => {
            return Err(bad(format!(
                "aggregation `{name}` has the `calendar_interval` {v}; it is one minute, hour, \
                 day, week, month, quarter or year. For several of a unit use `fixed_interval`"
            )))
        }
    })
}

/// A `time_zone` that is one offset all year round, in milliseconds.
///
/// A named zone is refused and not looked up: most have two offsets, and
/// using either for the whole range would shift half of the buckets.
pub(crate) fn fixed_offset(tz: &str) -> Result<i64> {
    if matches!(tz, "UTC" | "Z" | "GMT" | "Etc/UTC") {
        return Ok(0);
    }
    wagon_core::date::parse_offset(tz).ok_or_else(|| {
        bad(format!(
            "`time_zone` {tz:?} is not supported: Wagon takes `UTC` or a fixed offset such \
             as \"+05:30\", and carries no table of when a named zone changes its clocks"
        ))
    })
}

/// `30s`, `5m`, `1h`, `7d` -- Elasticsearch's `fixed_interval` spelling, in
/// milliseconds.
///
/// `w`, `M`, `q` and `y` are absent on purpose. Elasticsearch rejects them in
/// `fixed_interval` too, because they are calendar units: a month is not a
/// fixed number of milliseconds, and accepting `1M` as 30 days would answer a
/// different question from the one asked, without saying so.
fn parse_fixed_interval(spec: &str) -> Result<i64> {
    let spec = spec.trim();
    let split = spec.find(|c: char| !c.is_ascii_digit()).ok_or_else(|| {
        bad(format!(
            "interval {spec:?} has no unit; try \"30s\" or \"1h\""
        ))
    })?;
    let (n, unit) = spec.split_at(split);
    let n: i64 = n
        .parse()
        .map_err(|_| bad(format!("interval {spec:?} does not start with a number")))?;
    if n <= 0 {
        return Err(bad(format!("interval {spec:?} must be positive")));
    }
    let ms = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" | "M" | "q" | "y" => {
            return Err(bad(format!(
                "interval {spec:?} uses a calendar unit. A week is fixed but a month \
                 and a year are not, and Elasticsearch refuses all of them in \
                 `fixed_interval` for the same reason. Say it in days or hours"
            )))
        }
        other => {
            return Err(bad(format!(
                "interval {spec:?} has an unknown unit {other:?}; use ms, s, m, h or d"
            )))
        }
    };
    n.checked_mul(ms)
        .ok_or_else(|| bad(format!("interval {spec:?} overflows")))
}

#[cfg(test)]
mod search_tests {
    use super::*;

    // ---- durations ------------------------------------------------------
    //
    // `timeout` and `scroll` both come in as Elasticsearch duration strings,
    // from a user, in a query body. Every unit and every way of getting it
    // wrong, because the error is the only thing that tells them which.

    #[test]
    fn every_duration_unit_converts() {
        assert_eq!(parse_duration_ms("250ms").unwrap(), 250);
        assert_eq!(parse_duration_ms("30s").unwrap(), 30_000);
        assert_eq!(parse_duration_ms("5m").unwrap(), 300_000);
        assert_eq!(parse_duration_ms("2h").unwrap(), 7_200_000);
        assert_eq!(parse_duration_ms("1d").unwrap(), 86_400_000);
    }

    #[test]
    fn ms_is_tried_before_m_so_milliseconds_are_not_read_as_minutes() {
        // `strip_suffix("ms")` has to come first: tried the other way round,
        // "250ms" strips the `s`, leaves "250m", and a 250 millisecond
        // timeout silently becomes four hours.
        assert_eq!(parse_duration_ms("250ms").unwrap(), 250);
        assert_ne!(
            parse_duration_ms("250ms").unwrap(),
            parse_duration_ms("250m").unwrap()
        );
    }

    #[test]
    fn a_bare_number_is_milliseconds() {
        assert_eq!(parse_duration_ms("500").unwrap(), 500);
        assert_eq!(parse_duration_ms("0").unwrap(), 0);
    }

    #[test]
    fn surrounding_space_is_allowed_on_both_sides_of_the_number() {
        assert_eq!(parse_duration_ms("  30s ").unwrap(), 30_000);
        assert_eq!(parse_duration_ms(" 42 ").unwrap(), 42);
    }

    #[test]
    fn a_duration_that_cannot_be_read_says_so_and_quotes_the_input() {
        for bad_input in ["", "s", "-5s", "1.5s", "abc", "30 s x", "30y"] {
            let err = parse_duration_ms(bad_input).unwrap_err().to_string();
            assert!(
                err.contains("duration"),
                "{bad_input:?} gave an unhelpful error: {err}"
            );
        }
    }

    #[test]
    fn a_duration_that_would_overflow_is_refused_rather_than_wrapping() {
        // u64::MAX days is not a number of milliseconds. `checked_mul` is
        // what stands between that and a wrapped-around timeout.
        let err = parse_duration_ms(&format!("{}d", u64::MAX))
            .unwrap_err()
            .to_string();
        assert!(err.contains("duration"), "error was: {err}");
    }

    // ---- fixed intervals ------------------------------------------------

    #[test]
    fn every_fixed_interval_unit_converts() {
        assert_eq!(parse_fixed_interval("90ms").unwrap(), 90);
        assert_eq!(parse_fixed_interval("30s").unwrap(), 30_000);
        assert_eq!(parse_fixed_interval("15m").unwrap(), 900_000);
        assert_eq!(parse_fixed_interval("1h").unwrap(), 3_600_000);
        assert_eq!(parse_fixed_interval("7d").unwrap(), 604_800_000);
    }

    #[test]
    fn a_calendar_unit_is_refused_with_the_reason() {
        // A month is not a fixed length, so `fixed_interval` cannot take one.
        // Elasticsearch refuses these too; the error has to explain that
        // rather than look like a typo.
        for unit in ["1w", "1M", "1q", "1y"] {
            let err = parse_fixed_interval(unit).unwrap_err().to_string();
            assert!(
                err.contains("calendar"),
                "{unit:?} should explain itself: {err}"
            );
        }
    }

    #[test]
    fn an_interval_with_no_unit_is_refused_with_an_example() {
        // Bare digits are ambiguous here in a way a timeout is not: a bucket
        // width of "30" could be seconds or milliseconds and the difference
        // is a thousandfold.
        let err = parse_fixed_interval("30").unwrap_err().to_string();
        assert!(err.contains("no unit"), "error was: {err}");
        assert!(
            err.contains("30s") || err.contains("1h"),
            "needs an example: {err}"
        );
    }

    #[test]
    fn a_zero_or_negative_interval_is_refused() {
        // A zero-width bucket is an infinite loop waiting to happen.
        let err = parse_fixed_interval("0s").unwrap_err().to_string();
        assert!(err.contains("positive"), "error was: {err}");

        // "-5s" has a non-digit at position 0, so it is caught as not
        // starting with a number rather than as non-positive. Either way
        // it must not parse.
        assert!(parse_fixed_interval("-5s").is_err());
    }

    #[test]
    fn an_unknown_interval_unit_lists_the_ones_that_work() {
        let err = parse_fixed_interval("5x").unwrap_err().to_string();
        assert!(err.contains("unknown unit"), "error was: {err}");
        assert!(err.contains("ms"), "should list the units: {err}");
    }

    #[test]
    fn an_interval_that_would_overflow_is_refused() {
        let err = parse_fixed_interval(&format!("{}d", i64::MAX))
            .unwrap_err()
            .to_string();
        // Either it does not fit in an i64 at all, or the multiply overflows.
        assert!(
            err.contains("overflow") || err.contains("number"),
            "error was: {err}"
        );
    }

    // ---- the search body ------------------------------------------------

    #[test]
    fn an_empty_body_is_a_match_all_search() {
        let req = translate_search("books", &serde_json::json!({})).unwrap();
        assert_eq!(req.index, "books");
    }

    #[test]
    fn size_and_from_come_through() {
        let req = translate_search(
            "books",
            &serde_json::json!({"size": 25, "from": 50, "query": {"match_all": {}}}),
        )
        .unwrap();
        assert_eq!(req.size, 25);
        assert_eq!(req.from, 50);
    }

    #[test]
    fn a_body_wrapped_in_brackets_is_refused_rather_than_silently_widened() {
        // This body used to come back as a match_all over the whole index:
        // `Value::get` answers None on an array, so the query was dropped and
        // the caller got documents that do not match, with HTTP 200.
        let wrapped = serde_json::json!([{"query": {"term": {"id": "x"}}}]);
        let err = translate_search("books", &wrapped).unwrap_err().to_string();
        assert!(err.contains("must be an object"), "error was: {err}");
        assert!(err.contains("array"), "say what was found: {err}");
        assert!(err.contains("`[`"), "name the likely cause: {err}");

        for (body, want) in [
            (serde_json::json!("search"), "string"),
            (serde_json::json!(7), "number"),
            (serde_json::json!(true), "boolean"),
        ] {
            let err = translate_search("books", &body).unwrap_err().to_string();
            assert!(err.contains(want), "{body} gave: {err}");
        }
    }

    #[test]
    fn size_and_from_are_coerced_from_a_string_the_way_elasticsearch_does() {
        // A form value or a templated query arrives as a string. This used to
        // fall through `as_u64` to the default, so asking for twenty results
        // silently returned ten.
        let req =
            translate_search("books", &serde_json::json!({"size": "20", "from": "40"})).unwrap();
        assert_eq!(req.size, 20);
        assert_eq!(req.from, 40);

        // Surrounding space is tolerated, as it is for durations.
        let req = translate_search("books", &serde_json::json!({"size": " 7 "})).unwrap();
        assert_eq!(req.size, 7);
    }

    #[test]
    fn a_size_that_is_not_a_whole_number_is_refused_not_defaulted() {
        // Each of these used to become `size: 10` without a word.
        for body in [
            serde_json::json!({"size": "twenty"}),
            serde_json::json!({"size": -5}),
            serde_json::json!({"size": 2.5}),
            serde_json::json!({"size": true}),
            serde_json::json!({"size": []}),
        ] {
            let err = translate_search("books", &body).unwrap_err().to_string();
            assert!(
                err.contains("`size`") && err.contains("whole number"),
                "{body} gave: {err}"
            );
        }
    }

    #[test]
    fn size_and_from_keep_their_defaults_when_absent_or_null() {
        let req = translate_search("books", &serde_json::json!({})).unwrap();
        assert_eq!((req.size, req.from), (10, 0));

        let req =
            translate_search("books", &serde_json::json!({"size": null, "from": null})).unwrap();
        assert_eq!((req.size, req.from), (10, 0));
    }

    #[test]
    fn the_known_key_list_matches_what_the_translator_actually_reads() {
        // The list is only useful while it is true. This reads the source of
        // `translate_search_at` and pulls out every key it looks up, so adding
        // a `body.get("search_after")` without adding it to SEARCH_BODY_KEYS
        // fails here instead of producing a false note for every caller who
        // uses it.
        let src = include_str!("search.rs");
        let start = src
            .find("pub fn translate_search_at")
            .expect("the function is in this file");
        let end = src[start..]
            .find("\n}\n")
            .map(|i| start + i)
            .expect("the function ends");
        let body = &src[start..end];

        let mut found: Vec<String> = Vec::new();
        for (pat, open) in [("body.get(\"", '"'), ("uint_field(body, \"", '"')] {
            let mut rest = body;
            while let Some(i) = rest.find(pat) {
                rest = &rest[i + pat.len()..];
                if let Some(j) = rest.find(open) {
                    found.push(rest[..j].to_string());
                }
            }
        }
        found.sort();
        found.dedup();
        assert!(!found.is_empty(), "the scan found nothing; it has broken");

        let mut known: Vec<String> = SEARCH_BODY_KEYS.iter().map(|s| s.to_string()).collect();
        known.sort();
        assert_eq!(
            found, known,
            "SEARCH_BODY_KEYS and the keys translate_search_at reads have drifted"
        );
    }

    #[test]
    fn the_keys_that_choose_documents_are_translated() {
        let req = translate_search(
            "books",
            &serde_json::json!({
                "min_score": 2,
                "post_filter": {"term": {"colour": "red"}},
                "sort": [{"price": "asc"}, {"id": "asc"}],
                "search_after": [9.5, "b7"],
            }),
        )
        .unwrap();
        assert!(
            matches!(&req.query, Query::ScriptScore { min_score: Some(m), .. } if *m == 2.0),
            "{:?}",
            req.query
        );
        assert!(req.post_filter.is_some());
        assert_eq!(
            req.search_after,
            vec![
                wagon_core::Value::F64(9.5),
                wagon_core::Value::Str("b7".into())
            ]
        );
        for body in [
            serde_json::json!({"min_score": "high"}),
            serde_json::json!({"search_after": []}),
            serde_json::json!({"search_after": 3}),
            serde_json::json!({"post_filter": {"no_such_query": {}}}),
        ] {
            assert!(translate_search("books", &body).is_err(), "{body}");
        }
    }

    #[test]
    fn a_misspelt_top_level_key_is_reported_rather_than_ignored() {
        // `quary` is not `query`, and without a note this body is a match_all
        // over the whole index that looks like a successful search.
        let body = serde_json::json!({"quary": {"term": {"id": "x"}}});
        assert_eq!(unknown_search_keys(&body), vec!["quary".to_string()]);

        // Several at once, and the known ones stay quiet.
        let body = serde_json::json!({
            "query": {"match_all": {}},
            "size": 5,
            "aggs": {},
            "sort": [],
            "_source": false,
            "timeout": "1s",
            "from": 0,
            "highlight": {},
            "track_total_hits": true,
            "aggregations": {},
            "min_score": 1.0,
            "post_filter": {},
            "search_after": [1],
            "suggest": {},
            "collapse": {},
            "rescore": {}
        });
        let mut got = unknown_search_keys(&body);
        got.sort();
        assert_eq!(got, vec!["collapse".to_string(), "rescore".to_string()]);
    }

    #[test]
    fn a_body_wagon_fully_understands_produces_no_note() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({"query": {"match_all": {}}}),
            serde_json::json!({"size": 1, "from": 2}),
        ] {
            assert!(
                unknown_search_keys(&body).is_empty(),
                "{body} should produce no note"
            );
        }
        // And a non-object never reaches here, but must not panic if it does.
        assert!(unknown_search_keys(&Value::Null).is_empty());
        assert!(unknown_search_keys(&serde_json::json!([1])).is_empty());
    }

    /// The source of `translate_agg`, for the two drift tests below.
    fn translate_agg_source() -> &'static str {
        let src = include_str!("search.rs");
        let start = src
            .find("fn translate_agg(")
            .expect("the function is in this file");
        let end = src[start..]
            .find("\n}\n")
            .map(|i| start + i)
            .expect("the function ends");
        &src[start..end]
    }

    #[test]
    fn every_aggregation_type_translate_agg_handles_has_a_key_list() {
        // A new type added to the match without a line in AGG_KEYS would have
        // every one of its keys reported as unknown, on every request that
        // used it. That is a worse failure than the one this guards against,
        // so it fails here instead.
        let body = translate_agg_source();
        let arms = body
            .split("match kind.as_str() {")
            .nth(1)
            .expect("the match is there");

        let mut handled: Vec<String> = Vec::new();
        for line in arms.lines() {
            let line = line.trim();
            // Arms look like `"terms" => {` or `"min" | "max" | "avg" => {`.
            let Some(head) = line.split("=>").next() else {
                continue;
            };
            if !head.trim_start().starts_with('"') || !line.contains("=>") {
                continue;
            }
            for part in head.split('|') {
                let part = part.trim();
                if let Some(name) = part.strip_prefix('"').and_then(|p| p.strip_suffix('"')) {
                    handled.push(name.to_string());
                }
            }
        }
        handled.sort();
        handled.dedup();
        assert!(!handled.is_empty(), "the scan found no arms; it has broken");

        // `filter` carries a query rather than a key set.
        let exempt = ["filter"];
        let listed: Vec<&str> = AGG_KEYS.iter().map(|(k, _)| *k).collect();

        for kind in &handled {
            if exempt.contains(&kind.as_str()) {
                continue;
            }
            assert!(
                listed.contains(&kind.as_str()),
                "`{kind}` is handled by translate_agg but has no AGG_KEYS entry"
            );
        }
        for kind in &listed {
            assert!(
                handled.iter().any(|h| h == kind),
                "AGG_KEYS lists `{kind}`, which translate_agg does not handle"
            );
        }
    }

    #[test]
    fn every_key_in_the_list_is_one_the_translator_really_reads() {
        // Guards the other direction: a key invented here, or left behind
        // after the code stopped reading it, would silence a real typo.
        let body = translate_agg_source();
        for (kind, keys) in AGG_KEYS {
            for key in *keys {
                assert!(
                    body.contains(&format!("\"{key}\"")),
                    "AGG_KEYS says `{kind}` reads `{key}`, which does not appear in translate_agg"
                );
            }
        }
        for key in RANGE_BUCKET_KEYS {
            assert!(
                body.contains(&format!("\"{key}\"")),
                "RANGE_BUCKET_KEYS says `{key}` is read, which does not appear in translate_agg"
            );
        }
    }

    #[test]
    fn a_misspelt_aggregation_parameter_is_reported() {
        // The bug: this used to answer with every bucket rather than one, and
        // say nothing about why.
        let aggs = serde_json::json!({"byCat": {"terms": {"field": "cat", "siz": 1}}});
        assert_eq!(unknown_agg_keys(&aggs), vec!["byCat.terms.siz".to_string()]);

        // A correct one is silent.
        let aggs = serde_json::json!({"byCat": {"terms": {"field": "cat", "size": 1}}});
        assert!(unknown_agg_keys(&aggs).is_empty());
    }

    #[test]
    fn a_typo_in_a_range_bound_is_reported_with_its_position() {
        // `form` is not `from`, and the bucket silently loses its lower bound
        // -- which widens the bucket rather than emptying it, so the numbers
        // look plausible.
        let aggs = serde_json::json!({
            "prices": {"range": {"field": "n", "ranges": [
                {"to": 10},
                {"form": 10, "to": 20}
            ]}}
        });
        assert_eq!(
            unknown_agg_keys(&aggs),
            vec!["prices.range.ranges[1].form".to_string()]
        );
    }

    #[test]
    fn sub_aggregations_are_walked_and_named_by_their_path() {
        let aggs = serde_json::json!({
            "byCat": {
                "terms": {"field": "cat"},
                "aggs": {"total": {"sum": {"feild": "n"}}}
            }
        });
        assert_eq!(
            unknown_agg_keys(&aggs),
            vec!["byCat.aggs.total.sum.feild".to_string()]
        );
    }

    #[test]
    fn keys_a_type_reads_only_to_refuse_are_not_called_unknown() {
        // `hdr` and `other_bucket` each get a considered
        // error from the translator. Reporting them as "had no effect" would
        // be the opposite of true.
        for aggs in [
            serde_json::json!({"p": {"percentiles": {"field": "n", "hdr": {}}}}),
            serde_json::json!({"f": {"filters": {"filters": {}, "other_bucket": true}}}),
        ] {
            assert!(
                unknown_agg_keys(&aggs).is_empty(),
                "{aggs} should be left to the translator's own error"
            );
        }
    }

    #[test]
    fn a_filter_aggregation_is_left_to_the_query_translator() {
        // Its body is a query clause, where an unknown key is already a hard
        // error naming the clause -- a better message than a note.
        let aggs = serde_json::json!({"hot": {"filter": {"term": {"cat": "a"}}, "aggs": {}}});
        assert!(unknown_agg_keys(&aggs).is_empty());
    }

    #[test]
    fn an_unknown_aggregation_type_is_left_alone_for_the_same_reason() {
        // `translate_agg` refuses it by name, which says more than a list of
        // its keys would.
        let aggs = serde_json::json!({"x": {"nosuchagg": {"whatever": 1}}});
        assert!(unknown_agg_keys(&aggs).is_empty());
    }

    #[test]
    fn a_malformed_aggs_block_produces_no_note_rather_than_panicking() {
        for aggs in [
            serde_json::json!([1, 2]),
            serde_json::json!("terms"),
            serde_json::Value::Null,
            serde_json::json!({"x": 5}),
            serde_json::json!({"x": {"terms": "cat"}}),
        ] {
            assert!(unknown_agg_keys(&aggs).is_empty(), "{aggs}");
        }
    }

    #[test]
    fn a_bool_with_a_misspelt_clause_name_is_refused_not_widened() {
        // `mst` is one letter from `must`. Every list came out empty, and a
        // `bool` with nothing in it matches the whole index -- so this used
        // to answer 200 with every document.
        let body = serde_json::json!({
            "query": {"bool": {"mst": [{"term": {"id": "1"}}]}}
        });
        let err = translate_search("books", &body).unwrap_err().to_string();
        assert!(err.contains("`bool` has no `mst`"), "error was: {err}");
        assert!(
            err.contains("`must`"),
            "it should list what is accepted: {err}"
        );

        // The real spellings all still work, together.
        let body = serde_json::json!({"query": {"bool": {
            "must": [{"term": {"id": "1"}}],
            "should": [{"term": {"id": "2"}}],
            "filter": [{"term": {"id": "1"}}],
            "must_not": [{"term": {"id": "3"}}],
            "minimum_should_match": 1,
            "boost": 2.0
        }}});
        translate_search("books", &body).expect("a well-spelled bool");
    }

    #[test]
    fn elasticsearchs_own_bool_parameters_are_not_mistaken_for_typos() {
        // `_name` and `adjust_pure_negative` are real, and a client that
        // sends one is not making a mistake. Neither changes which documents
        // match, so they are accepted rather than refused.
        let body = serde_json::json!({"query": {"bool": {
            "must": [{"term": {"id": "1"}}],
            "_name": "by_id",
            "adjust_pure_negative": true
        }}});
        translate_search("books", &body).expect("real Elasticsearch parameters");
    }

    #[test]
    fn the_other_compound_clauses_are_equally_strict() {
        for (body, want) in [
            (
                serde_json::json!({"dis_max": {"queries": [], "tie_braker": 0.3}}),
                "`dis_max` has no `tie_braker`",
            ),
            (
                serde_json::json!({"constant_score": {"fliter": {"match_all": {}}}}),
                "`constant_score` has no `fliter`",
            ),
            (
                serde_json::json!({"boosting": {"positive": {"match_all": {}},
                                                "negative": {"match_all": {}},
                                                "negatve_boost": 0.2}}),
                "`boosting` has no `negatve_boost`",
            ),
        ] {
            let err = translate_search("books", &serde_json::json!({"query": body}))
                .unwrap_err()
                .to_string();
            assert!(err.contains(want), "wanted {want:?}, got: {err}");
        }
    }

    #[test]
    fn a_sort_parameter_that_would_be_ignored_is_refused() {
        // `mode` says which value of a multi-value field is compared. Wagon
        // does not read it, and accepting it would answer a different question
        // in the same order-sensitive shape -- which is hard to spot in a
        // result list.
        for key in ["mode", "unmapped_type", "numeric_type"] {
            let body = serde_json::json!({"sort": [{"n": {"order": "desc", key: "_first"}}]});
            let err = translate_search("books", &body).unwrap_err().to_string();
            assert!(
                err.contains(&format!("has no `{key}`")),
                "{key} gave: {err}"
            );
            assert!(err.contains("which documents come first"), "{err}");
        }
    }

    #[test]
    fn the_sort_forms_that_work_still_work() {
        for body in [
            serde_json::json!({"sort": "n"}),
            serde_json::json!({"sort": ["n", "id"]}),
            serde_json::json!({"sort": [{"n": "desc"}]}),
            serde_json::json!({"sort": [{"n": {"order": "desc"}}, {"id": "asc"}]}),
            serde_json::json!({"sort": [{"n": {}}]}),
        ] {
            translate_search("books", &body).unwrap_or_else(|e| panic!("{body} -> {e}"));
        }

        // And the direction is actually read, not merely tolerated.
        let req = translate_search(
            "books",
            &serde_json::json!({"sort": [{"n": {"order": "desc"}}]}),
        )
        .unwrap();
        assert!(req.sort[0].desc);
        let req = translate_search(
            "books",
            &serde_json::json!({"sort": [{"n": {"order": "asc"}}]}),
        )
        .unwrap();
        assert!(!req.sort[0].desc);
    }

    #[test]
    fn source_excludes_is_read_rather_than_parsed_and_dropped() {
        // It used to be parsed and thrown away: a caller that asked for a
        // field to be left out got it back, with HTTP 200 and nothing to say
        // the instruction had been ignored.
        let req = translate_search(
            "books",
            &serde_json::json!({"_source": {"excludes": ["secret"]}}),
        )
        .unwrap();
        assert_eq!(req.source_exclude, vec!["secret".to_string()]);
        assert!(req.source.is_empty(), "nothing was narrowed, only removed");
    }

    #[test]
    fn includes_and_excludes_are_both_carried() {
        let req = translate_search(
            "books",
            &serde_json::json!({"_source": {
                "includes": ["title", "secret"],
                "excludes": ["secret"]
            }}),
        )
        .unwrap();
        assert_eq!(req.source, vec!["title".to_string(), "secret".to_string()]);
        assert_eq!(req.source_exclude, vec!["secret".to_string()]);
    }

    #[test]
    fn the_other_source_spellings_carry_no_exclusions() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({"_source": true}),
            serde_json::json!({"_source": false}),
            serde_json::json!({"_source": "title"}),
            serde_json::json!({"_source": ["title"]}),
            serde_json::json!({"_source": {"includes": ["title"]}}),
        ] {
            let req = translate_search("books", &body).unwrap();
            assert!(req.source_exclude.is_empty(), "{body}");
        }
    }

    #[test]
    fn a_null_body_is_still_a_match_all_and_not_an_error() {
        // `GET /index/_search` with no body at all arrives as null, and that
        // is a legitimate search for everything -- the check above must not
        // catch it.
        let req = translate_search("books", &Value::Null).unwrap();
        assert_eq!(req.index, "books");
        assert_eq!(req.size, 10);
    }
}
