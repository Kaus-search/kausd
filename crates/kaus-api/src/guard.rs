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
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use kaus_auth::{AuthError, Authenticator, Identity};
use kaus_core::KausError;
use std::sync::Arc;

/// Put in the request's extensions once a request is through the gate.
#[derive(Clone, Debug)]
pub struct Caller(pub Identity);

pub async fn guard(
    State(auth): State<Arc<Authenticator>>,
    request: Request,
    next: Next,
) -> Response {
    // The open server has no file, no identities and no refusals. Checking
    // this first keeps the cost of the layer at one branch for the people
    // running Kaus on a laptop.
    if auth.is_open() {
        return next.run(request).await;
    }

    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();

    let required = match kaus_auth::request::required(&method, &path) {
        Some(r) => r,
        // A path this build does not serve. 404 rather than 403: refusing it
        // as forbidden would tell a prober that every path they try is one
        // Kaus might have, and the router's own answer is 404 anyway.
        None => {
            return refuse(
                KausError::IndexNotFound(format!("no route for {method} {path}")),
                false,
            )
        }
    };

    if matches!(required, kaus_auth::request::Required::Nothing) {
        return next.run(request).await;
    }
    let kaus_auth::request::Required::Action(action) = required else {
        unreachable!("Required has two variants and Nothing was handled above")
    };

    let header_value = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let who = match auth.authenticate(header_value.as_deref()) {
        Ok(who) => who,
        Err(e) => return refuse(KausError::Unauthenticated(e.to_string()), true),
    };

    if let Err(e) = auth.authorize(&who, &action) {
        // Logged at info: a refusal is an ordinary event on a server with
        // permissions, and the operator wants to see who was refused what
        // without turning on debug logging.
        tracing::info!(who = who.name(), %method, %path, "refused");
        let AuthError::Forbidden { .. } = &e else {
            return refuse(KausError::Unauthenticated(e.to_string()), true);
        };
        return refuse(KausError::Forbidden(e.to_string()), false);
    }

    let mut request = request;
    request.extensions_mut().insert(Caller(who));
    next.run(request).await
}

/// Build the refusal. `challenge` adds `WWW-Authenticate`, which is what
/// tells a client library to try again with credentials rather than give up.
fn refuse(e: KausError, challenge: bool) -> Response {
    let status = StatusCode::from_u16(e.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_vec(&ErrorBody::of(&e)).unwrap_or_else(|_| b"{}".to_vec());
    let mut res = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if challenge {
        res.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Basic realm=\"kaus\", charset=\"UTF-8\""),
        );
    }
    res
}
