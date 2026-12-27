//! The frame format, with no sockets in it.
//!
//! Kept apart from the listener so the encoding can be tested the way it is
//! actually hard to get right -- byte by byte, against truncated and lying
//! inputs -- without a TCP connection in the way.
//!
//! # The frame
//!
//! ```text
//! u32 BE length     bytes of payload that follow, not counting these four
//! payload           `length` bytes
//! ```
//!
//! Length-prefixed rather than delimited. A delimiter means scanning every
//! byte of every body for it and escaping it where it occurs naturally, and
//! document bodies are arbitrary JSON, so the delimiter would occur. A length
//! means one read of four bytes, one allocation of the right size, and one
//! read of the rest.
//!
//! # The request payload
//!
//! ```text
//! u8   version      1
//! u8   kind         0 = request
//! u64  BE id        chosen by the client; echoed in the response
//! u16  BE len + bytes   method, ASCII, e.g. POST
//! u16  BE len + bytes   target: path and optional ?query, e.g. /v1/indices/posts/_search
//! u16  BE count     headers
//!   u16 BE len + bytes  name
//!   u16 BE len + bytes  value
//! u32  BE len + bytes   body
//! ```
//!
//! # The response payload
//!
//! ```text
//! u8   version      1
//! u8   kind         1 = response, 2 = connection error
//! u64  BE id        the request's id; 0 for a connection error, which
//!                   belongs to no request
//! u16  BE status    the HTTP status code, unchanged
//! u16  BE count     headers, then name/value as above
//! u32  BE len + bytes   body
//! ```
//!
//! # Why the body is opaque bytes
//!
//! The obvious alternative was to carry the request and response bodies as
//! MessagePack or bincode rather than the JSON they are over HTTP, since
//! every type involved is already a serde type. It was rejected: the handlers
//! parse JSON out of a byte slice, so a MessagePack body would have to be
//! transcoded to JSON before a handler could see it, and transcoding costs
//! more than the framing this transport exists to remove. It would also be a
//! second, differently-behaved representation of a document -- JSON has one
//! number type and MessagePack has nine -- and "the socket rounded my float
//! differently" is not a bug anyone should have to find.
//!
//! So the body on the wire is exactly the bytes an HTTP client would have put
//! in its body, and exactly the bytes the handler would have received. The
//! only thing this transport removes is HTTP's own framing, which is the only
//! thing it set out to remove.

use bytes::Bytes;

/// Bumped only for a change that an old client would misread. A new frame
/// kind does not need one: an unknown kind is already refused by name.
pub const PROTOCOL_VERSION: u8 = 1;

pub const KIND_REQUEST: u8 = 0;
pub const KIND_RESPONSE: u8 = 1;
/// A refusal that belongs to the connection rather than to any one request:
/// the frame could not be parsed, so there is no request id to answer. The
/// server sends one and then closes, because a client that cannot frame one
/// request cannot be assumed to have framed the next one correctly either.
pub const KIND_CONNECTION_ERROR: u8 = 2;

/// 64 MiB, which is a large bulk body and nothing a search will ever be.
///
/// It is a cap on what one client can make the server allocate before it has
/// proved anything about itself, so it is deliberately not generous. A client
/// that needs more should send more requests, which is what this transport is
/// cheap at.
pub const DEFAULT_MAX_FRAME_BYTES: u32 = 64 * 1024 * 1024;

/// Everything that can be wrong with the bytes of a frame.
///
/// All of these mean the same thing operationally -- the stream is no longer
/// trustworthy -- but they are separate variants because the message a client
/// author reads while writing their first client is the whole value of having
/// them at all.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WireError {
    #[error("the frame ends in the middle of the {0}")]
    Truncated(&'static str),
    #[error("protocol version {0}: this server speaks version {PROTOCOL_VERSION}")]
    Version(u8),
    #[error("frame kind {0} is not a request (requests are kind {KIND_REQUEST})")]
    Kind(u8),
    #[error("the {0} is not valid UTF-8")]
    NotUtf8(&'static str),
    #[error("the {what} declares {declared} bytes but {available} are left in the frame")]
    Overrun {
        what: &'static str,
        declared: u64,
        available: u64,
    },
    #[error("{0} bytes are left over after the request: the frame says more than it should")]
    Trailing(usize),
    #[error(
        "the frame declares {declared} bytes, over this server's limit of {limit}. \
         Send a smaller request, or raise --socket-max-frame-bytes"
    )]
    TooLarge { declared: u32, limit: u32 },
}

/// A request as it arrived, before it is turned into an `http::Request`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireRequest {
    pub id: u64,
    pub method: String,
    /// Path and optional query, e.g. `/v1/indices/posts/_search?refresh=true`.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

/// Read over a byte slice, refusing rather than panicking when it runs out.
///
/// Written by hand rather than with a parser crate because the whole format
/// is six field types, and a dependency whose failure modes I would then have
/// to learn is a worse trade than forty lines.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, at: 0 }
    }

    fn left(&self) -> usize {
        self.bytes.len() - self.at
    }

    fn take(&mut self, n: usize, what: &'static str) -> Result<&'a [u8], WireError> {
        if self.left() < n {
            return Err(WireError::Truncated(what));
        }
        let out = &self.bytes[self.at..self.at + n];
        self.at += n;
        Ok(out)
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, WireError> {
        Ok(self.take(1, what)?[0])
    }

    fn u16(&mut self, what: &'static str) -> Result<u16, WireError> {
        let b = self.take(2, what)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self, what: &'static str) -> Result<u32, WireError> {
        let b = self.take(4, what)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self, what: &'static str) -> Result<u64, WireError> {
        let b = self.take(8, what)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// A u16-prefixed string. The length is checked against what is left
    /// before anything is allocated, so a frame claiming a 65535-byte index
    /// name inside twelve bytes costs nothing.
    fn string16(&mut self, what: &'static str) -> Result<String, WireError> {
        let len = self.u16(what)? as usize;
        if self.left() < len {
            return Err(WireError::Overrun {
                what,
                declared: len as u64,
                available: self.left() as u64,
            });
        }
        let raw = self.take(len, what)?;
        String::from_utf8(raw.to_vec()).map_err(|_| WireError::NotUtf8(what))
    }
}

/// Parse a request payload. The length prefix has already been consumed and
/// checked by the caller; this sees exactly the declared bytes.
pub fn decode_request(payload: &[u8]) -> Result<WireRequest, WireError> {
    let mut r = Reader::new(payload);

    let version = r.u8("version")?;
    if version != PROTOCOL_VERSION {
        return Err(WireError::Version(version));
    }
    let kind = r.u8("kind")?;
    if kind != KIND_REQUEST {
        return Err(WireError::Kind(kind));
    }

    let id = r.u64("request id")?;
    let method = r.string16("method")?;
    let target = r.string16("target")?;

    let count = r.u16("header count")? as usize;
    let mut headers = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        let name = r.string16("header name")?;
        let value = r.string16("header value")?;
        headers.push((name, value));
    }

    let body_len = r.u32("body length")? as usize;
    if r.left() < body_len {
        return Err(WireError::Overrun {
            what: "body",
            declared: body_len as u64,
            available: r.left() as u64,
        });
    }
    let body = Bytes::copy_from_slice(r.take(body_len, "body")?);

    // A frame with bytes left over is a client whose encoder and whose idea
    // of the format have come apart. Accepting it would mean the next frame
    // boundary is wherever this one said it was, which is how a desynchronised
    // stream turns into a request nobody sent.
    if r.left() != 0 {
        return Err(WireError::Trailing(r.left()));
    }

    Ok(WireRequest {
        id,
        method,
        target,
        headers,
        body,
    })
}

/// Build a complete frame -- length prefix included -- for a response.
///
/// One `Vec` holding the whole frame, so the connection writes it with one
/// syscall. A prefix written separately from its payload is two writes, and
/// with `TCP_NODELAY` on that is two packets for every answer.
pub fn encode_response(
    kind: u8,
    id: u64,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(16 + body.len() + headers.len() * 32);
    payload.push(PROTOCOL_VERSION);
    payload.push(kind);
    payload.extend_from_slice(&id.to_be_bytes());
    payload.extend_from_slice(&status.to_be_bytes());

    // A header whose name or value does not fit in u16 is dropped rather than
    // truncated: a truncated header value is a lie, and nothing Wagon returns
    // needs one that long.
    let kept: Vec<&(String, String)> = headers
        .iter()
        .filter(|(n, v)| n.len() <= u16::MAX as usize && v.len() <= u16::MAX as usize)
        .collect();
    payload.extend_from_slice(&(kept.len() as u16).to_be_bytes());
    for (name, value) in kept {
        payload.extend_from_slice(&(name.len() as u16).to_be_bytes());
        payload.extend_from_slice(name.as_bytes());
        payload.extend_from_slice(&(value.len() as u16).to_be_bytes());
        payload.extend_from_slice(value.as_bytes());
    }

    payload.extend_from_slice(&(body.len() as u32).to_be_bytes());
    payload.extend_from_slice(body);

    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    frame
}

/// The last frame a connection gets when its stream can no longer be trusted.
///
/// The body is the same `{"error": {...}}` envelope an HTTP client would get,
/// so a client has one error shape to handle rather than two.
pub fn encode_connection_error(status: u16, kind: &str, message: &str) -> Vec<u8> {
    let body = serde_json::json!({"error": {"type": kind, "message": message}});
    let body = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    encode_response(
        KIND_CONNECTION_ERROR,
        0,
        status,
        &[("content-type".to_string(), "application/json".to_string())],
        &body,
    )
}

/// Build a request frame. Lives here rather than in the tests because a
/// client has to write one, and a reference implementation that is compiled
/// and exercised is worth more than the same code in a comment.
pub fn encode_request(req: &WireRequest) -> Vec<u8> {
    let mut payload = Vec::with_capacity(32 + req.body.len());
    payload.push(PROTOCOL_VERSION);
    payload.push(KIND_REQUEST);
    payload.extend_from_slice(&req.id.to_be_bytes());
    push_string16(&mut payload, &req.method);
    push_string16(&mut payload, &req.target);
    payload.extend_from_slice(&(req.headers.len() as u16).to_be_bytes());
    for (name, value) in &req.headers {
        push_string16(&mut payload, name);
        push_string16(&mut payload, value);
    }
    payload.extend_from_slice(&(req.body.len() as u32).to_be_bytes());
    payload.extend_from_slice(&req.body);

    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    frame
}

fn push_string16(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// A decoded response, for clients and for tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireResponse {
    pub kind: u8,
    pub id: u64,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

impl WireResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Parse a response payload, the mirror of [`decode_request`].
pub fn decode_response(payload: &[u8]) -> Result<WireResponse, WireError> {
    let mut r = Reader::new(payload);
    let version = r.u8("version")?;
    if version != PROTOCOL_VERSION {
        return Err(WireError::Version(version));
    }
    let kind = r.u8("kind")?;
    let id = r.u64("request id")?;
    let status = r.u16("status")?;
    let count = r.u16("header count")? as usize;
    let mut headers = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        let name = r.string16("header name")?;
        let value = r.string16("header value")?;
        headers.push((name, value));
    }
    let body_len = r.u32("body length")? as usize;
    if r.left() < body_len {
        return Err(WireError::Overrun {
            what: "body",
            declared: body_len as u64,
            available: r.left() as u64,
        });
    }
    let body = Bytes::copy_from_slice(r.take(body_len, "body")?);
    Ok(WireResponse {
        kind,
        id,
        status,
        headers,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_request() -> WireRequest {
        WireRequest {
            id: 7,
            method: "POST".to_string(),
            target: "/v1/indices/posts/_search?refresh=true".to_string(),
            headers: vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("authorization".to_string(), "Basic abc".to_string()),
            ],
            body: Bytes::from_static(br#"{"query":{"match_all":{}}}"#),
        }
    }

    /// The payload of a frame, dropping the four-byte prefix.
    fn payload(frame: &[u8]) -> &[u8] {
        &frame[4..]
    }

    #[test]
    fn a_request_survives_the_round_trip() {
        let req = a_request();
        let frame = encode_request(&req);
        let declared = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        assert_eq!(declared, frame.len() - 4, "the prefix counts the payload");
        assert_eq!(decode_request(payload(&frame)).unwrap(), req);
    }

    #[test]
    fn a_response_survives_the_round_trip() {
        let headers = vec![("content-type".to_string(), "application/json".to_string())];
        let frame = encode_response(KIND_RESPONSE, 9, 404, &headers, b"{\"error\":{}}");
        let got = decode_response(payload(&frame)).unwrap();
        assert_eq!(got.kind, KIND_RESPONSE);
        assert_eq!(got.id, 9);
        assert_eq!(got.status, 404);
        assert_eq!(got.header("Content-Type"), Some("application/json"));
        assert_eq!(&got.body[..], b"{\"error\":{}}");
    }

    #[test]
    fn an_empty_body_and_no_headers_round_trip() {
        let req = WireRequest {
            id: 0,
            method: "GET".to_string(),
            target: "/healthz".to_string(),
            headers: vec![],
            body: Bytes::new(),
        };
        let frame = encode_request(&req);
        assert_eq!(decode_request(payload(&frame)).unwrap(), req);
    }

    #[test]
    fn every_truncation_is_refused_rather_than_panicking() {
        let frame = encode_request(&a_request());
        let full = payload(&frame);
        // Every prefix of a valid payload, one byte at a time. Any of these
        // panicking is an unauthenticated client crashing a connection task.
        for n in 0..full.len() {
            let err = decode_request(&full[..n]);
            assert!(
                err.is_err(),
                "a {n}-byte prefix of the payload was accepted"
            );
        }
        assert!(decode_request(full).is_ok());
    }

    #[test]
    fn a_wrong_version_is_refused_by_name() {
        let mut frame = encode_request(&a_request());
        frame[4] = 9;
        assert_eq!(decode_request(payload(&frame)), Err(WireError::Version(9)));
    }

    #[test]
    fn a_response_frame_sent_as_a_request_is_refused() {
        let mut frame = encode_request(&a_request());
        frame[5] = KIND_RESPONSE;
        assert_eq!(
            decode_request(payload(&frame)),
            Err(WireError::Kind(KIND_RESPONSE))
        );
    }

    #[test]
    fn a_length_that_lies_about_what_follows_is_refused() {
        // Say the method is 600 bytes long in a frame that has nowhere near
        // 600 bytes left. Without the check this is an allocation the client
        // chose and the server paid for.
        let mut payload = vec![PROTOCOL_VERSION, KIND_REQUEST];
        payload.extend_from_slice(&1u64.to_be_bytes());
        payload.extend_from_slice(&600u16.to_be_bytes());
        payload.extend_from_slice(b"POST");
        let err = decode_request(&payload).unwrap_err();
        assert!(
            matches!(err, WireError::Overrun { what: "method", .. }),
            "{err}"
        );
    }

    #[test]
    fn a_body_longer_than_the_frame_is_refused() {
        let mut req = a_request();
        req.body = Bytes::from_static(b"abc");
        let mut frame = encode_request(&req);
        // The body length is the last four bytes before the body itself.
        let n = frame.len();
        frame[n - 7..n - 3].copy_from_slice(&4_000_000_000u32.to_be_bytes());
        let err = decode_request(payload(&frame)).unwrap_err();
        assert!(
            matches!(err, WireError::Overrun { what: "body", .. }),
            "{err}"
        );
    }

    #[test]
    fn bytes_after_the_request_are_refused() {
        let mut frame = encode_request(&a_request());
        frame.extend_from_slice(b"and then some");
        assert_eq!(
            decode_request(payload(&frame)),
            Err(WireError::Trailing(13))
        );
    }

    #[test]
    fn a_method_that_is_not_utf8_is_refused() {
        let mut payload = vec![PROTOCOL_VERSION, KIND_REQUEST];
        payload.extend_from_slice(&1u64.to_be_bytes());
        payload.extend_from_slice(&2u16.to_be_bytes());
        payload.extend_from_slice(&[0xff, 0xfe]);
        assert_eq!(decode_request(&payload), Err(WireError::NotUtf8("method")));
    }

    #[test]
    fn a_header_count_larger_than_the_frame_does_not_preallocate_for_it() {
        // 65535 headers declared, none present. `with_capacity` is capped so
        // this is a refusal rather than a two-megabyte allocation.
        let mut payload = vec![PROTOCOL_VERSION, KIND_REQUEST];
        payload.extend_from_slice(&1u64.to_be_bytes());
        payload.extend_from_slice(&4u16.to_be_bytes());
        payload.extend_from_slice(b"POST");
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.extend_from_slice(b"/");
        payload.extend_from_slice(&u16::MAX.to_be_bytes());
        assert!(decode_request(&payload).is_err());
    }

    #[test]
    fn a_connection_error_carries_the_same_envelope_http_uses() {
        let frame = encode_connection_error(413, "bad_request", "too big");
        let got = decode_response(&frame[4..]).unwrap();
        assert_eq!(got.kind, KIND_CONNECTION_ERROR);
        assert_eq!(got.id, 0, "a connection error answers no request");
        assert_eq!(got.status, 413);
        let v: serde_json::Value = serde_json::from_slice(&got.body).unwrap();
        assert_eq!(v["error"]["type"], "bad_request");
        assert_eq!(v["error"]["message"], "too big");
    }
}
