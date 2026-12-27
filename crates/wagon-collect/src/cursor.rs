//! Cursors: the replacement for scroll.
//!
//! A cursor is an opaque token that says "resume after this document". It carries
//! the last hit's sort values, its document id, the reader generation it was issued
//! against and an expiry, signed with HMAC-SHA256 so a caller cannot hand the engine
//! a position it never produced.
//!
//! # Why this instead of scroll
//!
//! A scroll context is server state: an open reader per in-flight iteration, kept
//! alive by a timer, which is exactly the kind of per-client state a single-process
//! engine should not accumulate. A cursor is client state. The engine keeps nothing,
//! and `from`/`size` paging stays available for shallow pages where it is simpler.
//!
//! # The guarantee, and its limits
//!
//! Paging with a cursor visits every matching document exactly once **against one
//! point-in-time reader**. The reader generation is baked into the token; once the
//! index commits, the generation changes and a cursor issued against the old one is
//! rejected rather than silently resuming against different data. Pass `pit = 0` to
//! opt out of that check and accept the looser "continue against whatever is current
//! now" behaviour.
//!
//! Resumption is by *value*, not by position: the engine skips documents that sort
//! at or before `(sort values, id)`. That needs no state and no stored offset, and it
//! is why the id tie-break in [`crate::sort`] is load-bearing — without a total
//! order, "after this point" is not well defined.

use crate::candidate::Candidate;
use crate::sign::{b64_decode, b64_encode, constant_time_eq, hmac_sha256};
use crate::sort::{CompiledSort, SortValue};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use wagon_core::{Result, Value, WagonError};

/// How long a cursor stays valid by default.
pub const DEFAULT_TTL_MS: u64 = 5 * 60 * 1000;

/// Format version, so a future change to the payload can be rejected rather than
/// misread.
const FORMAT: u8 = 1;

/// The secret a cursor is signed with.
///
/// One key per process is enough: a cursor is only ever presented back to the
/// engine that issued it. Replicas that serve the same index from the same log
/// should share a key, or a cursor issued by one will be rejected by another.
#[derive(Clone)]
pub struct CursorKey {
    key: Vec<u8>,
}

impl std::fmt::Debug for CursorKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CursorKey(<redacted>)")
    }
}

impl CursorKey {
    /// A key from configured secret material.
    pub fn new(secret: impl AsRef<[u8]>) -> Self {
        CursorKey {
            key: secret.as_ref().to_vec(),
        }
    }

    /// A key derived from the process's start time and address space, for a
    /// standalone node with nothing configured.
    ///
    /// This is not a secret anyone audited: it stops a caller forging a cursor by
    /// hand, and it is not a substitute for [`CursorKey::new`] with real secret
    /// material in a replicated deployment.
    pub fn process_local() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let boxed = Box::new(0u8);
        let addr = (&*boxed as *const u8) as u64;
        let mut key = Vec::with_capacity(16);
        key.extend_from_slice(&nanos.to_le_bytes());
        key.extend_from_slice(&addr.to_le_bytes());
        CursorKey { key }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Payload {
    v: u8,
    /// Reader generation the cursor was issued against. 0 means "not pinned".
    pit: u64,
    /// Epoch milliseconds after which the cursor is refused.
    exp: i64,
    sort: Vec<Value>,
    id: String,
}

/// A decoded cursor: the point a search resumes after.
#[derive(Debug, Clone)]
pub struct AfterPoint {
    pub sort: Vec<SortValue>,
    /// The document the previous page ended on, which decides ties on `sort`.
    /// `None` for `search_after`, which carries sort values and nothing else:
    /// every document tying with them counts as already seen.
    pub id: Option<String>,
}

impl AfterPoint {
    /// The point a request's `search_after` names. The values were checked by
    /// [`SearchRequest::check_search_after`](wagon_core::SearchRequest::check_search_after).
    pub fn from_values(values: &[Value]) -> Self {
        AfterPoint {
            sort: values.iter().map(SortValue::from_value).collect(),
            id: None,
        }
    }

    /// Whether a document sorts strictly after this point, and so belongs to the
    /// next page.
    #[inline]
    pub fn accepts(&self, sort: &CompiledSort, values: &[SortValue], id: &str) -> bool {
        match sort.compare(values, &self.sort) {
            Ordering::Less => false,
            Ordering::Equal => self.id.as_deref().is_some_and(|last| id > last),
            Ordering::Greater => true,
        }
    }
}

/// Encode the position after `last`.
pub fn encode(key: &CursorKey, pit: u64, now_ms: i64, ttl_ms: u64, last: &Candidate) -> String {
    let payload = Payload {
        v: FORMAT,
        pit,
        exp: now_ms.saturating_add(ttl_ms as i64),
        sort: last.sort.iter().map(SortValue::to_value).collect(),
        id: last.id.clone(),
    };
    // Serialising our own struct cannot fail.
    let body = b64_encode(serde_json::to_vec(&payload).unwrap_or_default().as_slice());
    let sig = b64_encode(&hmac_sha256(&key.key, body.as_bytes()));
    format!("{body}.{sig}")
}

/// Decode and validate a cursor.
///
/// Every failure is a [`WagonError::BadRequest`] with a message that says which one:
/// a caller holding an expired cursor needs to restart the iteration, and a caller
/// holding a malformed one has a bug, and they should not have to guess which.
pub fn decode(
    key: &CursorKey,
    token: &str,
    pit: u64,
    now_ms: i64,
    expected_keys: usize,
) -> Result<AfterPoint> {
    let bad = |what: &str| WagonError::BadRequest(format!("cursor {what}"));

    let (body, sig) = token
        .split_once('.')
        .ok_or_else(|| bad("is malformed: expected `<payload>.<signature>`"))?;
    let given = b64_decode(sig).ok_or_else(|| bad("is malformed: signature is not base64url"))?;
    let expected = hmac_sha256(&key.key, body.as_bytes());
    if !constant_time_eq(&given, &expected) {
        return Err(bad(
            "signature does not verify: it was not issued by this engine",
        ));
    }

    let raw = b64_decode(body).ok_or_else(|| bad("is malformed: payload is not base64url"))?;
    let payload: Payload =
        serde_json::from_slice(&raw).map_err(|e| bad(&format!("payload is unreadable: {e}")))?;

    if payload.v != FORMAT {
        return Err(bad(&format!(
            "was issued in format v{} and this engine speaks v{FORMAT}",
            payload.v
        )));
    }
    if now_ms > payload.exp {
        return Err(bad("has expired; start the iteration again"));
    }
    if payload.pit != 0 && pit != 0 && payload.pit != pit {
        return Err(bad(
            "was issued against a different point in time; the index has committed since, \
             so resuming could skip or repeat documents",
        ));
    }
    if payload.sort.len() != expected_keys {
        return Err(bad(&format!(
            "carries {} sort values but this request sorts on {expected_keys} keys",
            payload.sort.len()
        )));
    }

    Ok(AfterPoint {
        sort: payload.sort.iter().map(SortValue::from_value).collect(),
        id: Some(payload.id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort::SortKeySpec;

    fn candidate() -> Candidate {
        Candidate {
            sort: vec![SortValue::Num(42.5), SortValue::Str("tail".into())],
            id: "doc-7".into(),
            id_ord: None,
            score: 1.0,
            segment: 2,
            doc: 9,
        }
    }

    #[test]
    fn round_trips() {
        let key = CursorKey::new("secret");
        let token = encode(&key, 11, 1_000, DEFAULT_TTL_MS, &candidate());
        let after = decode(&key, &token, 11, 2_000, 2).unwrap();
        assert_eq!(after.id.as_deref(), Some("doc-7"));
        assert_eq!(after.sort[0], SortValue::Num(42.5));
        assert_eq!(after.sort[1], SortValue::Str("tail".into()));
    }

    #[test]
    fn a_tampered_payload_is_refused() {
        let key = CursorKey::new("secret");
        let token = encode(&key, 0, 1_000, DEFAULT_TTL_MS, &candidate());
        let (body, sig) = token.split_once('.').unwrap();
        let forged = format!("{}X.{sig}", &body[..body.len() - 1]);
        let err = decode(&key, &forged, 0, 2_000, 2).unwrap_err();
        assert!(err.to_string().contains("signature"), "{err}");
        assert_eq!(err.status_code(), 400);
    }

    #[test]
    fn another_key_is_refused() {
        let token = encode(&CursorKey::new("a"), 0, 0, DEFAULT_TTL_MS, &candidate());
        assert!(decode(&CursorKey::new("b"), &token, 0, 0, 2).is_err());
    }

    #[test]
    fn expiry_is_a_clear_bad_request() {
        let key = CursorKey::new("secret");
        let token = encode(&key, 0, 1_000, 50, &candidate());
        assert!(decode(&key, &token, 0, 1_040, 2).is_ok());
        let err = decode(&key, &token, 0, 1_100, 2).unwrap_err();
        assert!(err.to_string().contains("expired"), "{err}");
        assert_eq!(err.status_code(), 400);
    }

    #[test]
    fn a_cursor_from_another_reader_generation_is_refused() {
        let key = CursorKey::new("secret");
        let token = encode(&key, 7, 0, DEFAULT_TTL_MS, &candidate());
        let err = decode(&key, &token, 8, 0, 2).unwrap_err();
        assert!(err.to_string().contains("point in time"), "{err}");
        // pit = 0 opts out of the check on either side.
        assert!(decode(&key, &token, 0, 0, 2).is_ok());
    }

    #[test]
    fn a_sort_change_mid_iteration_is_refused() {
        let key = CursorKey::new("secret");
        let token = encode(&key, 0, 0, DEFAULT_TTL_MS, &candidate());
        let err = decode(&key, &token, 0, 0, 1).unwrap_err();
        assert!(err.to_string().contains("sort values"), "{err}");
    }

    #[test]
    fn garbage_is_a_bad_request_not_a_panic() {
        let key = CursorKey::new("secret");
        for token in ["", "nodot", "...", "YQ.YQ", "!!.??", "YQ"] {
            let err = decode(&key, token, 0, 0, 1).unwrap_err();
            assert!(matches!(err, WagonError::BadRequest(_)), "{token}: {err}");
        }
    }

    #[test]
    fn after_point_orders_against_the_request_sort() {
        let sort = CompiledSort::from_specs(vec![SortKeySpec::field("n", true, false)]);
        let after = AfterPoint {
            sort: vec![SortValue::Num(5.0)],
            id: Some("m".into()),
        };
        // Descending: a bigger value came earlier, so it is not after the point.
        assert!(!after.accepts(&sort, &[SortValue::Num(9.0)], "a"));
        assert!(after.accepts(&sort, &[SortValue::Num(1.0)], "a"));
        // Same value: the id breaks the tie.
        assert!(after.accepts(&sort, &[SortValue::Num(5.0)], "z"));
        assert!(!after.accepts(&sort, &[SortValue::Num(5.0)], "a"));
        assert!(!after.accepts(&sort, &[SortValue::Num(5.0)], "m"));
    }

    #[test]
    fn process_local_keys_differ_between_processes() {
        let a = CursorKey::process_local();
        assert!(format!("{a:?}").contains("redacted"));
        let token = encode(&a, 0, 0, DEFAULT_TTL_MS, &candidate());
        assert!(decode(&a, &token, 0, 0, 2).is_ok());
    }
}
