//! Rollover conditions: when one index has had enough, and what the next is
//! called.
//!
//! An index that grows without bound is the slow failure behind most
//! time-series deployments: queries get slower in a way no single change
//! explains, and the only fix left is deleting data from the middle of a live
//! index. Rollover is the arrangement that avoids it -- write through an
//! alias, and when the index behind it crosses a line, start another one and
//! move the alias. Every log shipper and every retention policy in the
//! Elasticsearch world is built on it.
//!
//! The deciding is here, apart from the HTTP route, because it is the part
//! worth testing on its own: a condition that is evaluated wrongly rolls over
//! an empty index every minute, or never rolls over at all, and both look
//! like nothing is happening.

use serde_json::Value;
use wagon_core::{Result, WagonError};

/// What the caller asked to be true before the index is rolled.
///
/// Elasticsearch rolls over when **any** condition is met, not all of them,
/// which is what makes `{"max_age": "7d", "max_size": "50gb"}` mean "weekly,
/// or sooner if it gets big".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Conditions {
    pub max_docs: Option<u64>,
    pub max_age_ms: Option<u64>,
    pub max_size_bytes: Option<u64>,
    /// Each condition's response key, in the order they were given. The
    /// values are kept as the caller wrote them -- `"7d"`, not `604800000` --
    /// because that is what Elasticsearch echoes and what a reader of the
    /// response is trying to match against the request it sent.
    labels: Vec<(&'static str, String)>,
}

/// What the index being rolled is actually like.
///
/// `age_ms` and `size_bytes` are optional because they are not always
/// knowable: an in-memory engine has no directory to measure, and not every
/// filesystem records when one was created. An unknown measurement makes its
/// condition false rather than true -- rolling over on the strength of a
/// number nobody has is how an empty index gets replaced every minute.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Measured {
    pub docs: u64,
    pub age_ms: Option<u64>,
    pub size_bytes: Option<u64>,
}

impl Conditions {
    /// Read the `conditions` object of a rollover body.
    ///
    /// A condition Wagon does not implement is refused by name rather than
    /// ignored: a caller that asked to roll at `max_primary_shard_size` and
    /// was quietly given `max_docs` behaviour has an index that grows forever
    /// and a request that returned 200.
    pub fn parse(body: &Value) -> Result<Conditions> {
        let Some(raw) = body.get("conditions") else {
            return Ok(Conditions::default());
        };
        let obj = raw.as_object().ok_or_else(|| {
            WagonError::BadRequest(
                "`conditions` must be an object, such as {\"max_docs\": 1000000}".into(),
            )
        })?;

        let mut out = Conditions::default();
        for (key, value) in obj {
            match key.as_str() {
                "max_docs" => {
                    let n = value.as_u64().ok_or_else(|| {
                        WagonError::BadRequest(
                            "`max_docs` must be a whole number of documents".into(),
                        )
                    })?;
                    out.max_docs = Some(n);
                    out.labels.push(("max_docs", n.to_string()));
                }
                "max_age" => {
                    let raw = as_scalar(value).ok_or_else(|| {
                        WagonError::BadRequest(
                            "`max_age` must be a time value, such as \"7d\"".into(),
                        )
                    })?;
                    out.max_age_ms = Some(wagon_es::search::parse_duration_ms(&raw)?);
                    out.labels.push(("max_age", raw));
                }
                "max_size" => {
                    let raw = as_scalar(value).ok_or_else(|| {
                        WagonError::BadRequest(
                            "`max_size` must be a size value, such as \"5gb\"".into(),
                        )
                    })?;
                    out.max_size_bytes = Some(parse_bytes(&raw)?);
                    out.labels.push(("max_size", raw));
                }
                other => {
                    return Err(WagonError::BadRequest(format!(
                        "`{other}` is not a rollover condition Wagon evaluates; it \
                         takes max_docs, max_age and max_size"
                    )))
                }
            }
        }
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.max_docs.is_none() && self.max_age_ms.is_none() && self.max_size_bytes.is_none()
    }

    /// Each condition and whether the index has met it, in Elasticsearch's
    /// `"[max_docs: 1000]"` spelling, which is the key tooling reads.
    pub fn evaluate(&self, m: &Measured) -> Vec<(String, bool)> {
        self.labels
            .iter()
            .map(|(name, written)| {
                let met = match *name {
                    "max_docs" => self.max_docs.is_some_and(|limit| m.docs >= limit),
                    "max_age" => match (self.max_age_ms, m.age_ms) {
                        (Some(limit), Some(age)) => age >= limit,
                        _ => false,
                    },
                    "max_size" => match (self.max_size_bytes, m.size_bytes) {
                        (Some(limit), Some(size)) => size >= limit,
                        _ => false,
                    },
                    _ => false,
                };
                (format!("[{name}: {written}]"), met)
            })
            .collect()
    }

    /// Whether the index should roll. No conditions at all means roll now,
    /// which is what Elasticsearch does and what a manual rollover is.
    pub fn met(&self, m: &Measured) -> bool {
        self.is_empty() || self.evaluate(m).iter().any(|(_, met)| *met)
    }
}

/// A number written as a JSON number or as a string, which is how
/// Elasticsearch's time and size values arrive from different clients.
fn as_scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Elasticsearch byte values: `1024`, `500kb`, `5gb`. Bare is bytes, and the
/// units are powers of 1024, as they are there.
pub fn parse_bytes(s: &str) -> Result<u64> {
    let t = s.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(v) = t.strip_suffix("kb") {
        (v, 1024u64)
    } else if let Some(v) = t.strip_suffix("mb") {
        (v, 1024 * 1024)
    } else if let Some(v) = t.strip_suffix("gb") {
        (v, 1024 * 1024 * 1024)
    } else if let Some(v) = t.strip_suffix("tb") {
        (v, 1024u64.pow(4))
    } else if let Some(v) = t.strip_suffix("pb") {
        (v, 1024u64.pow(5))
    } else if let Some(v) = t.strip_suffix('b') {
        (v, 1)
    } else {
        (t.as_str(), 1)
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .ok_or_else(|| {
            WagonError::BadRequest(format!(
                "cannot read {s:?} as a size; write it as a number of bytes or \
                 with a unit, such as \"5gb\""
            ))
        })
}

/// The name of the index that follows this one.
///
/// Elasticsearch derives it by incrementing a zero-padded counter on the end,
/// keeping the width, so `logs-000001` becomes `logs-000002` and the names go
/// on sorting in the order they were created. An index whose name has no such
/// counter has no successor to derive, and inventing one would scatter a
/// series across two naming schemes, so that is an error naming the way out.
pub fn next_index_name(current: &str) -> Result<String> {
    let stem = current.trim_end_matches(|c: char| c.is_ascii_digit());
    let digits = current.len() - stem.len();
    if digits == 0 || !stem.ends_with('-') {
        return Err(WagonError::BadRequest(format!(
            "`{current}` does not end in a counter like `-000001`, so there is \
             no next name to derive from it. Name the new index in the path: \
             POST /<alias>/_rollover/<new-index>"
        )));
    }
    let n: u64 = current[current.len() - digits..].parse().map_err(|_| {
        WagonError::BadRequest(format!("`{current}` ends in a counter Wagon cannot read"))
    })?;
    let next = n.checked_add(1).ok_or_else(|| {
        WagonError::BadRequest(format!("`{current}` is the last name in its series"))
    })?;
    // The width is kept while the counter fits it, and grows rather than
    // wrapping when it does not: `logs-999999` goes to `logs-1000000`, which
    // still sorts after everything before it.
    Ok(format!("{stem}{next:0width$}", width = digits))
}

/// How much disk an index is using, as the sum of the files under it.
///
/// `None` when there is nothing to measure: an in-memory engine, or an index
/// whose directory is not there. Deliberately not cached -- it is read once
/// per rollover call, which is rare, and a cached size is a wrong size.
pub fn index_bytes(data_dir: Option<&std::path::Path>, index: &str) -> Option<u64> {
    let dir = data_dir?.join("indices").join(index);
    let mut total = 0u64;
    let mut stack = vec![dir];
    let mut seen_any = false;
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        seen_any = true;
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(_) => total += entry.metadata().map(|m| m.len()).unwrap_or(0),
                Err(_) => {}
            }
        }
    }
    seen_any.then_some(total)
}

/// How long ago an index was created, from the timestamp the filesystem
/// recorded for its directory.
///
/// `None` where that is not knowable -- an in-memory engine, a filesystem that
/// does not keep a creation time, or a clock that has gone backwards since.
/// A `max_age` condition over an unknown age is false, never true.
pub fn index_age_ms(data_dir: Option<&std::path::Path>, index: &str) -> Option<u64> {
    let dir = data_dir?.join("indices").join(index);
    let created = std::fs::metadata(dir).ok()?.created().ok()?;
    created
        .elapsed()
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
}

#[cfg(test)]
mod tests;
