//! SPIKE: the data plane behind API Gateway and Lambda.
//!
//! This answers one question: can the router that already serves the local server run unchanged as a Lambda function? It
//! does, with two additions that live here and nowhere else:
//!
//! * `GatewayIdentity`: API Gateway authenticates the caller (a JWT authorizer or a Lambda authorizer) and passes the result in
//!   the request context, not in a header. `identity_layer` copies the account id out of that context into a header the
//!   `Authenticator` reads, and removes any copy the client sent. Nothing in the shared crates changes.
//! * `app`: builds the router for the planes this function serves.
//!
//! What this spike does not do, and why that matters, is written up in `docs/specs/lambda-spike.md`.

use axum::extract::Request;
use axum::http::{header::HeaderName, HeaderMap, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use axum::Router;
use cards_control::Store;
use cards_core::model::Identity;
use cards_data::blob::BlobStore;
use cards_http::api::{self, Plane};
use cards_http::auth::{sanitize_name, sanitize_owner, Authenticator};
use lambda_http::request::RequestContext;
use std::sync::Arc;

/// Set by `identity_layer`, read by `GatewayIdentity`. The router never trusts a value a client sent for these.
pub const USER_HEADER: &str = "x-cards-gateway-user";
pub const NAME_HEADER: &str = "x-cards-gateway-name";

/// Who the gateway says is calling. API Gateway has already checked the credentials.
pub struct GatewayIdentity;

impl Authenticator for GatewayIdentity {
    fn authenticate(&self, h: &HeaderMap) -> Option<String> {
        sanitize_owner(h.get(USER_HEADER)?.to_str().ok()?)
    }

    fn identity(&self, h: &HeaderMap) -> Option<Identity> {
        let id = self.authenticate(h)?;
        Some(Identity { id, name: h.get(NAME_HEADER).and_then(|v| v.to_str().ok()).and_then(sanitize_name) })
    }
}

/// The caller's id and display name from the request context, for the authorizer styles API Gateway offers:
///
/// * HTTP API with a JWT authorizer: the token's `sub` claim (and `name`, if present);
/// * HTTP API with a Lambda authorizer: the `sub` (or `principalId`) value it returned in its context;
/// * REST API with a Lambda or Cognito authorizer: `claims.sub`, or the authorizer's `principalId`.
///
/// Anything else, including no authorizer at all, is anonymous.
fn caller(ctx: &RequestContext) -> Option<(String, Option<String>)> {
    fn text(v: &serde_json::Value, key: &str) -> Option<String> {
        v.get(key).and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(String::from)
    }
    match ctx {
        RequestContext::ApiGatewayV2(c) => {
            let a = c.authorizer.as_ref()?;
            if let Some(jwt) = &a.jwt {
                let sub = jwt.claims.get("sub")?.clone();
                return Some((sub, jwt.claims.get("name").cloned()));
            }
            let fields = serde_json::to_value(&a.fields).ok()?;
            let sub = text(&fields, "sub").or_else(|| text(&fields, "principalId"))?;
            Some((sub, text(&fields, "name")))
        }
        RequestContext::ApiGatewayV1(c) => {
            let fields = serde_json::to_value(&c.authorizer.fields).ok()?;
            let claims = fields.get("claims").cloned().unwrap_or_default();
            let sub = text(&claims, "sub").or_else(|| text(&fields, "sub")).or_else(|| text(&fields, "principalId"))?;
            Some((sub, text(&claims, "name").or_else(|| text(&fields, "name"))))
        }
    }
}

/// Replaces whatever identity headers the client sent with what the gateway's authorizer established. Run this outside the
/// router so no request reaches it carrying a client-chosen identity.
pub async fn identity_layer(mut req: Request, next: Next) -> Response {
    for h in [USER_HEADER, NAME_HEADER] {
        req.headers_mut().remove(HeaderName::from_static(h));
    }
    let who = req.extensions().get::<RequestContext>().and_then(caller);
    if let Some((id, name)) = who {
        if let Ok(v) = HeaderValue::from_str(&id) {
            req.headers_mut().insert(HeaderName::from_static(USER_HEADER), v);
        }
        if let Some(Ok(v)) = name.map(|n| HeaderValue::from_str(&n)) {
            req.headers_mut().insert(HeaderName::from_static(NAME_HEADER), v);
        }
    }
    next.run(req).await
}

/// The function's router: the chosen planes, with the gateway's identity.
///
/// `stage` is the API Gateway stage name when it is not `$default`. An HTTP API with a named stage passes paths that start with
/// the stage ("/prod/api/notes"), which no route matches, so the same router is also served under that prefix. (A REST API
/// passes paths without the stage, and `AWS_LAMBDA_HTTP_IGNORE_STAGE_IN_PATH` stops the runtime from adding it back.)
pub fn app(store: Arc<dyn Store>, blobs: Arc<dyn BlobStore>, planes: &[Plane], stage: Option<&str>) -> Router {
    let state = api::AppState::new(store, Arc::new(GatewayIdentity), blobs);
    let router = api::router_for(state, planes);
    let router = match stage.filter(|s| !s.is_empty() && *s != "$default") {
        Some(s) => router.clone().nest(&format!("/{}", s.trim_matches('/')), router),
        None => router,
    };
    router.layer(axum::middleware::from_fn(identity_layer))
}
