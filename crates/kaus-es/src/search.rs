//! Elasticsearch search bodies and aggregations to Kaus equivalents.

use std::collections::BTreeMap;

use kaus_core::query::Query;
use kaus_core::search::{Aggregation, SearchRequest, SortKey};
use kaus_core::{KausError, Result};
use serde_json::Value;

use crate::query::{translate_query_at, Ctx};

fn bad(msg: impl Into<String>) -> KausError {
    KausError::Query(msg.into())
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
pub fn translate_search_at(index: &str, body: &Value, ctx: &Ctx) -> Result<SearchRequest> {
    let empty = Value::Object(Default::default());
    let body = if body.is_null() { &empty } else { body };

    let query = match body.get("query") {
        Some(q) => translate_query_at(q, ctx)?,
        None => Query::MatchAll,
    };

    let from = body.get("from").and_then(Value::as_u64).unwrap_or(0) as usize;
    let size = body.get("size").and_then(Value::as_u64).unwrap_or(10) as usize;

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
        Some(Value::Object(o)) => o
            .get("includes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        Some(other) => return Err(bad(format!("`_source` cannot be {other}"))),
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
        // A number means "count exactly up to here"; Kaus counts exactly or not
        // at all, and counting is the safer reading of a caller who asked.
        Some(Value::Number(_)) => true,
        _ => false,
    };

    Ok(SearchRequest {
        index: index.to_string(),
        query,
        from,
        size,
        sort,
        collapse: None,
        aggs,
        source,
        params: BTreeMap::new(),
        timeout_ms,
        track_total_hits,
        cursor: None,
    })
}

fn parse_duration_ms(s: &str) -> Result<u64> {
    let t = s.trim();
    let (num, mult) = if let Some(v) = t.strip_suffix("ms") {
        (v, 1)
    } else if let Some(v) = t.strip_suffix('s') {
        (v, 1000)
    } else if let Some(v) = t.strip_suffix('m') {
        (v, 60_000)
    } else {
        (t, 1)
    };
    num.trim()
        .parse::<u64>()
        .map(|n| n * mult)
        .map_err(|_| bad(format!("cannot read {s:?} as a duration")))
}

/// Elasticsearch's `sort`: a string, an object, or a list of either.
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
                missing_last: false,
            }),
            Value::Object(o) => {
                for (field, spec) in o {
                    let desc = match spec {
                        Value::String(s) => s.eq_ignore_ascii_case("desc"),
                        Value::Object(so) => so
                            .get("order")
                            .and_then(Value::as_str)
                            .map(|s| s.eq_ignore_ascii_case("desc"))
                            .unwrap_or(false),
                        other => {
                            return Err(bad(format!("cannot read sort direction from {other}")))
                        }
                    };
                    out.push(SortKey {
                        field: field.clone(),
                        desc,
                        expr: None,
                        missing_last: false,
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
    // Only `filter` carries sub-aggregations in Kaus. Saying so is better than
    // dropping them, which would return buckets that silently lack their inner
    // numbers.
    let no_sub = |kind: &str| -> Result<()> {
        if sub.is_empty() {
            Ok(())
        } else {
            Err(bad(format!(
                "aggregation `{name}`: Kaus nests sub-aggregations only under                  `filter`, not under `{kind}`"
            )))
        }
    };

    let (kind, body) = obj
        .iter()
        .find(|(k, _)| k.as_str() != "aggs" && k.as_str() != "aggregations")
        .ok_or_else(|| bad(format!("aggregation `{name}` names no type")))?;

    let field = |b: &Value| -> Result<String> {
        b.get("field")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| bad(format!("aggregation `{name}` needs a `field`")))
    };

    match kind.as_str() {
        "terms" => {
            no_sub("terms")?;
            Ok(Aggregation::Terms {
                field: field(body)?,
                size: body.get("size").and_then(Value::as_u64).unwrap_or(10) as usize,
            })
        }
        "cardinality" => {
            no_sub("cardinality")?;
            Ok(Aggregation::Cardinality {
                field: field(body)?,
            })
        }
        "value_count" => Ok(Aggregation::ValueCount {
            field: field(body)?,
        }),
        "stats" => Ok(Aggregation::Stats {
            field: field(body)?,
        }),
        "min" | "max" | "avg" | "sum" => Ok(Aggregation::Stats {
            field: field(body)?,
        }),
        "range" => {
            let ranges = body
                .get("ranges")
                .and_then(Value::as_array)
                .ok_or_else(|| bad(format!("range aggregation `{name}` needs `ranges`")))?;
            let ranges = ranges
                .iter()
                .map(|r| kaus_core::search::RangeBucket {
                    key: r.get("key").and_then(Value::as_str).map(str::to_string),
                    from: r.get("from").and_then(Value::as_f64),
                    to: r.get("to").and_then(Value::as_f64),
                })
                .collect();
            no_sub("range")?;
            Ok(Aggregation::Range {
                field: field(body)?,
                ranges,
            })
        }
        "filter" => Ok(Aggregation::Filter {
            query: Box::new(translate_query_at(body, ctx)?),
            aggs: sub,
        }),
        "filters" => Err(bad(format!(
            "aggregation `{name}`: `filters` is not implemented; one `filter` \
             aggregation per bucket does the same thing"
        ))),
        other => Err(bad(format!(
            "aggregation `{name}`: `{other}` is not implemented"
        ))),
    }
}

/// `function_score` and `script_score`, which both end up as a Kaus expression.
pub fn script_score(kind: &str, body: &Value, ctx: &Ctx) -> Result<Query> {
    let inner = match body.get("query") {
        Some(q) => translate_query_at(q, ctx)?,
        None => Query::MatchAll,
    };

    // `script_score` nests the script directly; `function_score` may hold one
    // `script_score` function, or a list of functions.
    let script = body
        .get("script")
        .or_else(|| body.get("script_score").and_then(|s| s.get("script")))
        .or_else(|| {
            body.get("functions")
                .and_then(Value::as_array)
                .and_then(|fs| fs.first())
                .and_then(|f| f.get("script_score"))
                .and_then(|s| s.get("script"))
        });

    let Some(script) = script else {
        // A function_score with no script is a boost_mode-only rewrite, which is
        // better expressed as a boost than silently ignored.
        return Err(bad(format!(
            "`{kind}` carries no script. Kaus scores with expressions; give a \
             `script` with a `source`, or use `boost` if all you wanted was a \
             multiplier"
        )));
    };

    let source = script
        .get("source")
        .or_else(|| script.get("inline"))
        .and_then(Value::as_str)
        .ok_or_else(|| bad(format!("`{kind}` script needs a `source`")))?;

    let lang = script
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or("painless");
    let expr = match lang {
        "painless" => kaus_painless::compile_to_expr(source)?,
        "expression" | "kaus" => source.to_string(),
        other => {
            return Err(bad(format!(
                "script language `{other}` is not supported; Kaus takes `painless` \
                 or its own `kaus` expressions"
            )))
        }
    };

    let mode = match body.get("boost_mode").and_then(Value::as_str) {
        Some("replace") | None => kaus_core::query::ScoreMode::Replace,
        Some("multiply") => kaus_core::query::ScoreMode::Multiply,
        Some("sum") => kaus_core::query::ScoreMode::Sum,
        Some(other) => {
            return Err(bad(format!(
                "boost_mode `{other}` is not implemented; Kaus has replace, \
                 multiply and sum"
            )))
        }
    };

    Ok(Query::ScriptScore {
        query: Box::new(inner),
        expr,
        mode,
        min_score: body
            .get("min_score")
            .and_then(Value::as_f64)
            .map(|f| f as f32),
    })
}
