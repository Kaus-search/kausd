//! The gate every request passes through.
//!
//! One middleware, in front of every route, that answers two questions in
//! order: who is this, and may they do this. Putting it here rather than in
//! each handler is the whole point -- a handler that forgets to check is a
//! hole, and there is no way to forget a layer that wraps the router.
//!
//! The identity is put into the request's extensions afterwards, so a handler
//! that wants to know who is calling can ask. Nothing is required to.

use crate::error::ErrorBody;
use crate::ratelimit::RateLimiter;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;
use std::sync::Arc;
use wagon_auth::{AuthError, Authenticator, Identity};
use wagon_core::WagonError;

/// Put in the request's extensions once a request is through the gate.
#[derive(Clone, Debug)]
pub struct Caller(pub Identity);

/// What the gate needs. One value, because a middleware carries one state.
#[derive(Clone)]
pub struct Gate {
    pub auth: Arc<Authenticator>,
    pub limiter: Arc<RateLimiter>,
}

pub async fn guard(State(gate): State<Gate>, request: Request, next: Next) -> Response {
    let (auth, limiter) = (&gate.auth, &gate.limiter);

    // Nothing configured: no file, no limit, no refusals. Checking this
    // first keeps the cost of the layer at two loads for the people running
    // Wagon on a laptop.
    if auth.is_open() && limiter.is_off() {
        return next.run(request).await;
    }

    // An open server still rate limits, keyed by address because there are
    // no identities to key by -- but not the probes. A liveness probe that
    // gets a 429 is a healthy pod that Kubernetes kills, and the secured
    // path below has always exempted them (`Required::Nothing`). This
    // branch did not, so `--rate-limit-rps` without `--auth-file` could
    // restart a node for being busy.
    //
    // The route table is consulted only to spot a probe. A path it does not
    // know is still rate limited and still handed to the router, which
    // answers it or 404s it: deciding that here would take the dashboard,
    // which is not in the table, off an open server.
    if auth.is_open() {
        let is_probe = matches!(
            wagon_auth::request::required(request.method().as_str(), request.uri().path()),
            Some(wagon_auth::request::Required::Nothing)
        );
        if !is_probe {
            let key = peer_key(&request);
            if !limiter.allow(&key) {
                return refuse(too_many(&key), false, Some(limiter.retry_after_secs(&key)));
            }
        }
        return next.run(request).await;
    }

    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();

    let required = match wagon_auth::request::required(&method, &path) {
        Some(r) => r,
        // A path this build does not serve. 404 rather than 403: refusing it
        // as forbidden would tell a prober that every path they try is one
        // Wagon might have, and the router's own answer is 404 anyway.
        None => {
            return refuse(
                WagonError::IndexNotFound(format!("no route for {method} {path}")),
                false,
                None,
            )
        }
    };

    if matches!(required, wagon_auth::request::Required::Nothing) {
        return next.run(request).await;
    }
    let wagon_auth::request::Required::Action(action) = required else {
        unreachable!("Required has two variants and Nothing was handled above")
    };

    let header_value = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let who = match auth.authenticate(header_value.as_deref()) {
        Ok(who) => who,
        // Being too busy to verify is not the same as being refused, and a
        // client told 401 would go and fetch new credentials it does not
        // need. 429 tells it the truth: come back.
        Err(AuthError::Busy) => {
            // Not the limiter's 429, and the limiter has nothing to say
            // about it: the verifier is saturated, which clears in however
            // long the hashes in flight take. A second is the shortest
            // honest answer and the one that costs least if it is wrong.
            return refuse(
                WagonError::TooManyRequests(AuthError::Busy.to_string()),
                false,
                Some(1),
            );
        }
        Err(e) => {
            // The one security event worth a line of its own. A burst of
            // these is somebody guessing, and until now it left nothing
            // behind but an HTTP status counter with no name and no
            // address on it. Warn rather than info: an operator who has
            // turned logging down to warnings still wants this.
            tracing::warn!(
                attempted = %wagon_auth::Authenticator::attempted(header_value.as_deref()),
                reason = e.reason(),
                peer = %peer_key(&request),
                %method,
                %path,
                "authentication failed"
            );
            metrics::counter!("wagon_auth_failures_total", "reason" => e.reason()).increment(1);
            return refuse(WagonError::Unauthenticated(e.to_string()), true, None);
        }
    };

    // Keyed by who is calling rather than where from, because behind a load
    // balancer every request shares one address and a per-address bucket
    // would be one bucket for the whole world.
    let key = match &who {
        Identity::User { name, .. } => format!("user:{name}"),
        Identity::Key { id, .. } => format!("key:{id}"),
        Identity::Anonymous { .. } => peer_key(&request),
    };
    if !limiter.allow(&key) {
        tracing::debug!(caller = %key, "rate limited");
        metrics::counter!("wagon_rate_limited_total").increment(1);
        return refuse(too_many(&key), false, Some(limiter.retry_after_secs(&key)));
    }

    if let Err(e) = auth.authorize(&who, &action) {
        // Logged at info: a refusal is an ordinary event on a server with
        // permissions, and the operator wants to see who was refused what
        // without turning on debug logging.
        tracing::info!(who = who.name(), %method, %path, "refused");
        metrics::counter!("wagon_auth_failures_total", "reason" => "forbidden").increment(1);
        let AuthError::Forbidden { .. } = &e else {
            return refuse(WagonError::Unauthenticated(e.to_string()), true, None);
        };
        return refuse(WagonError::Forbidden(e.to_string()), false, None);
    }

    let mut request = request;
    request.extensions_mut().insert(Caller(who));
    next.run(request).await
}

fn too_many(key: &str) -> WagonError {
    WagonError::TooManyRequests(format!(
        "{key} is sending requests faster than this node accepts"
    ))
}

/// Who to charge when there is no identity. `ConnectInfo` is absent when the
/// router is driven directly, as the tests do, and then everyone shares one
/// bucket -- which is the right answer for a process with no sockets.
fn peer_key(request: &Request) -> String {
    request
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|c| format!("addr:{}", c.0.ip()))
        .unwrap_or_else(|| "addr:unknown".to_string())
}

/// Build the refusal. `challenge` adds `WWW-Authenticate`, which is what
/// tells a client library to try again with credentials rather than give up.
///
/// `retry_after` is the number of seconds to put in `Retry-After` on a 429.
/// It comes from whatever refused the request -- the limiter can work out
/// when this caller's bucket next holds a token -- rather than being a
/// constant here, so the header cannot say one thing while the limiter does
/// another.
fn refuse(e: WagonError, challenge: bool, retry_after: Option<u64>) -> Response {
    let status = StatusCode::from_u16(e.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_vec(&ErrorBody::of(&e)).unwrap_or_else(|_| b"{}".to_vec());
    let mut res = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if status == StatusCode::TOO_MANY_REQUESTS {
        // Without this a client has to guess, and the usual guess is "retry
        // immediately", which is the behaviour the limit exists to stop.
        let secs = retry_after.unwrap_or(1);
        if let Ok(value) = header::HeaderValue::from_str(&secs.to_string()) {
            res.headers_mut().insert(header::RETRY_AFTER, value);
        }
    }
    if challenge {
        res.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Basic realm=\"wagon\", charset=\"UTF-8\""),
        );
    }
    res
}
