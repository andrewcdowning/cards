//! The data plane as API Gateway would call it. Each request is a real API Gateway event (HTTP API v2 or REST API v1) as JSON,
//! turned into a request by the same adapter the Lambda runtime uses, served by the same router the local server uses, and the
//! reply is turned back into the JSON API Gateway expects. No AWS account is involved, but everything between the gateway's
//! JSON and our handlers is the real code.

use base64::Engine;
use chuck_data::blob::MemBlobStore;
use chuck_http::api::Plane;
use chuck_lambda::{app, USER_HEADER};
use chuck_testkit::mem::MemStore;
use lambda_http::request::LambdaRequest;
use lambda_http::tower::ServiceExt;
use lambda_http::{Adapter, Context, LambdaEvent};
use serde_json::{json, Value};
use std::sync::Arc;

fn function(planes: &[Plane]) -> axum::Router {
    function_on(planes, None)
}

fn function_on(planes: &[Plane], stage: Option<&str>) -> axum::Router {
    // as main() does: REST APIs put the stage name in the path
    std::env::set_var("AWS_LAMBDA_HTTP_IGNORE_STAGE_IN_PATH", "true");
    app(Arc::new(MemStore::new()), Arc::new(MemBlobStore::default()), planes, stage)
}

/// Who API Gateway says the caller is.
#[derive(Clone, Copy)]
enum Auth<'a> {
    None,
    /// HTTP API, JWT authorizer
    Jwt(&'a str),
    /// HTTP API, Lambda authorizer returning a context
    LambdaCtx(&'a str),
}

struct Req<'a> {
    method: &'a str,
    path: &'a str,
    query: &'a str,
    headers: Vec<(&'a str, &'a str)>,
    body: Option<Vec<u8>>,
}

fn get<'a>(path: &'a str) -> Req<'a> {
    Req { method: "GET", path, query: "", headers: vec![], body: None }
}

fn post_json<'a>(path: &'a str, body: Value) -> Req<'a> {
    Req { method: "POST", path, query: "", headers: vec![("content-type", "application/json")], body: Some(body.to_string().into_bytes()) }
}

/// An HTTP API (payload format 2.0) event.
fn v2(r: &Req, auth: Auth) -> Value {
    v2_on(r, auth, "$default")
}

/// A named stage puts its name at the start of `rawPath`; `$default` does not.
fn v2_on(r: &Req, auth: Auth, stage: &str) -> Value {
    let path = if stage == "$default" { r.path.to_string() } else { format!("/{stage}{}", r.path) };
    let authorizer = match auth {
        Auth::None => json!(null),
        Auth::Jwt(sub) => json!({ "jwt": { "claims": { "sub": sub, "name": format!("{sub} Example"), "iss": "https://idp.example.com" }, "scopes": null } }),
        Auth::LambdaCtx(sub) => json!({ "lambda": { "sub": sub } }),
    };
    let mut headers = serde_json::Map::new();
    for (k, v) in &r.headers {
        headers.insert(k.to_string(), json!(v));
    }
    let (body, b64) = match &r.body {
        Some(b) => (json!(base64::engine::general_purpose::STANDARD.encode(b)), true),
        None => (json!(null), false),
    };
    let mut ctx = json!({
        "accountId": "123456789012", "apiId": "api123", "domainName": "api.example.com", "domainPrefix": "api",
        "http": { "method": r.method, "path": path, "protocol": "HTTP/1.1", "sourceIp": "203.0.113.9", "userAgent": "test" },
        "requestId": "id", "routeKey": "$default", "stage": stage, "time": "12/Mar/2026:19:03:58 +0000", "timeEpoch": 1_773_342_238_000u64
    });
    if !authorizer.is_null() {
        ctx["authorizer"] = authorizer;
    }
    json!({
        "version": "2.0", "routeKey": "$default", "rawPath": path, "rawQueryString": r.query,
        "headers": headers, "requestContext": ctx, "body": body, "isBase64Encoded": b64
    })
}

/// A REST API (proxy format 1.0) event. `path` has no stage in it; only `requestContext.path` does.
fn v1(r: &Req, stage: &str, sub: Option<&str>) -> Value {
    let mut headers = serde_json::Map::new();
    for (k, v) in &r.headers {
        headers.insert(k.to_string(), json!(v));
    }
    let authorizer = sub.map(|s| json!({ "claims": { "sub": s, "name": format!("{s} Example") } })).unwrap_or(json!({}));
    let query: serde_json::Map<String, Value> = r.query.split('&').filter(|p| !p.is_empty()).filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), json!(v))).collect();
    json!({
        "resource": "/{proxy+}", "path": r.path, "httpMethod": r.method, "headers": headers,
        "multiValueHeaders": {}, "queryStringParameters": query, "multiValueQueryStringParameters": {},
        "pathParameters": null, "stageVariables": null,
        "requestContext": {
            "accountId": "123456789012", "resourceId": "x", "stage": stage, "requestId": "id", "resourcePath": "/{proxy+}",
            "httpMethod": r.method, "apiId": "api123", "path": format!("/{stage}{}", r.path), "protocol": "HTTP/1.1",
            "identity": { "sourceIp": "203.0.113.9" }, "authorizer": authorizer
        },
        "body": r.body.as_ref().map(|b| base64::engine::general_purpose::STANDARD.encode(b)), "isBase64Encoded": r.body.is_some()
    })
}

/// What API Gateway receives back.
struct Reply {
    status: u64,
    base64: bool,
    body: Vec<u8>,
    json: Value,
}

async fn invoke(f: &axum::Router, event: Value) -> Reply {
    let req: LambdaRequest = serde_json::from_value(event).expect("a valid API Gateway event");
    let resp = Adapter::from(f.clone()).oneshot(LambdaEvent::new(req, Context::default())).await.unwrap();
    let v = serde_json::to_value(resp).unwrap();
    let base64 = v["isBase64Encoded"].as_bool().unwrap_or(false);
    let raw = v["body"].as_str().unwrap_or("");
    let body = if base64 { base64::engine::general_purpose::STANDARD.decode(raw).unwrap() } else { raw.as_bytes().to_vec() };
    Reply { status: v["statusCode"].as_u64().unwrap(), base64, json: serde_json::from_slice(&body).unwrap_or(Value::Null), body }
}

#[tokio::test]
async fn a_signed_in_caller_can_write_and_read_notes_through_the_gateway() {
    let f = function(&[Plane::Data]);
    let made = invoke(&f, v2(&post_json("/api/notes", json!({ "body": "call the plumber #home" })), Auth::Jwt("alice"))).await;
    assert_eq!(made.status, 201, "{}", String::from_utf8_lossy(&made.body));
    assert_eq!(made.json["tags"], json!(["home"]));
    let list = invoke(&f, v2(&get("/api/notes"), Auth::Jwt("alice"))).await;
    assert_eq!(list.status, 200);
    assert_eq!(list.json["notes"][0]["body"], "call the plumber #home");
}

#[tokio::test]
async fn query_strings_reach_the_handlers_in_both_event_formats() {
    let f = function(&[Plane::Data]);
    for i in 0..3 {
        invoke(&f, v2(&post_json("/api/notes", json!({ "body": format!("n{i}") })), Auth::Jwt("alice"))).await;
    }
    let first = invoke(&f, v2(&Req { query: "limit=2", ..get("/api/notes") }, Auth::Jwt("alice"))).await;
    assert_eq!(first.json["notes"].as_array().unwrap().len(), 2);
    let next = first.json["next"].as_str().expect("a cursor").to_string();
    let q = format!("limit=2&after={next}");
    let second = invoke(&f, v2(&Req { query: &q, ..get("/api/notes") }, Auth::Jwt("alice"))).await;
    assert_eq!(second.json["notes"].as_array().unwrap().len(), 1);
    // the same through a REST API event
    let rest = invoke(&f, v1(&Req { query: "limit=2", ..get("/api/notes") }, "prod", Some("alice"))).await;
    assert_eq!(rest.json["notes"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn people_see_only_their_own_notes_through_the_gateway() {
    let f = function(&[Plane::Data]);
    invoke(&f, v2(&post_json("/api/notes", json!({ "body": "ALICE_SECRET" })), Auth::Jwt("alice"))).await;
    let bob = invoke(&f, v2(&get("/api/notes"), Auth::Jwt("bob"))).await;
    assert_eq!(bob.json["notes"], json!([]));
    let id = invoke(&f, v2(&get("/api/notes"), Auth::Jwt("alice"))).await.json["notes"][0]["id"].as_str().unwrap().to_string();
    let path = format!("/api/notes/{id}");
    let del = Req { method: "DELETE", ..get(&path) };
    assert_eq!(invoke(&f, v2(&del, Auth::Jwt("bob"))).await.status, 404, "bob cannot delete alice's card");
    assert_eq!(invoke(&f, v2(&del, Auth::Jwt("alice"))).await.status, 204);
}

#[tokio::test]
async fn a_caller_the_gateway_did_not_authenticate_is_refused() {
    let f = function(&[Plane::Data]);
    assert_eq!(invoke(&f, v2(&get("/api/notes"), Auth::None)).await.status, 401);
    assert_eq!(invoke(&f, v1(&get("/api/notes"), "prod", None)).await.status, 401);
}

#[tokio::test]
async fn a_client_cannot_choose_its_own_identity() {
    let f = function(&[Plane::Data]);
    invoke(&f, v2(&post_json("/api/notes", json!({ "body": "ALICE_SECRET" })), Auth::Jwt("alice"))).await;
    // no authorizer, but the client sends the header the router reads
    let forged = Req { headers: vec![(USER_HEADER, "alice")], ..get("/api/notes") };
    assert_eq!(invoke(&f, v2(&forged, Auth::None)).await.status, 401);
    // authenticated as bob, claiming to be alice: bob's identity wins
    let r = invoke(&f, v2(&forged, Auth::Jwt("bob"))).await;
    assert_eq!((r.status, r.json["notes"].clone()), (200, json!([])));
}

#[tokio::test]
async fn the_other_authorizer_styles_identify_the_caller_too() {
    let f = function(&[Plane::Data]);
    invoke(&f, v2(&post_json("/api/notes", json!({ "body": "via lambda authorizer" })), Auth::LambdaCtx("carol"))).await;
    let seen = invoke(&f, v1(&get("/api/notes"), "prod", Some("carol"))).await;
    assert_eq!(seen.json["notes"][0]["body"], "via lambda authorizer", "the same account whichever way the gateway names it");
}

#[tokio::test]
async fn a_rest_api_stage_does_not_get_in_the_way() {
    let f = function(&[Plane::Data]);
    let r = invoke(&f, v1(&post_json("/api/notes", json!({ "body": "x" })), "prod", Some("alice"))).await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
}

#[tokio::test]
async fn an_http_api_with_a_named_stage_works_when_the_stage_is_configured() {
    let with = function_on(&[Plane::Data], Some("prod"));
    let r = invoke(&with, v2_on(&post_json("/api/notes", json!({ "body": "x" })), Auth::Jwt("alice"), "prod")).await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    let list = invoke(&with, v2_on(&get("/api/notes"), Auth::Jwt("alice"), "prod")).await;
    assert_eq!(list.json["notes"].as_array().unwrap().len(), 1);
    // still refuses the unauthenticated, under the prefix too
    assert_eq!(invoke(&with, v2_on(&get("/api/notes"), Auth::None, "prod")).await.status, 401);
    // and without the setting a named stage finds nothing, which is why it has to be set
    let without = function(&[Plane::Data]);
    assert_eq!(invoke(&without, v2_on(&get("/api/notes"), Auth::Jwt("alice"), "prod")).await.status, 404);
}

#[tokio::test]
async fn only_the_planes_this_function_serves_answer() {
    let data_only = function(&[Plane::Data]);
    assert_eq!(invoke(&data_only, v2(&get("/api/me"), Auth::Jwt("alice"))).await.status, 404, "control plane lives in another function");
    let admin = invoke(&data_only, v2(&get("/api/admin/users"), Auth::Jwt("alice"))).await.status;
    assert!(admin == 403 || admin == 404, "administration is not available here: {admin}");
    let both = function(&[Plane::Data, Plane::Control]);
    assert_eq!(invoke(&both, v2(&get("/api/me"), Auth::Jwt("alice"))).await.status, 200);
}

fn jpeg() -> Vec<u8> {
    fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0xFF, marker];
        v.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }
    let mut j = vec![0xFF, 0xD8];
    j.extend(seg(0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0"));
    j.extend(seg(0xDB, &[3u8; 65]));
    j.extend(seg(0xC0, &[8, 0x01, 0x2C, 0x03, 0x20, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]));
    j.extend(seg(0xDA, &[3, 1, 0, 2, 0x11, 3, 0x11, 0, 0x3F, 0]));
    j.extend_from_slice(&[0x12, 3, 0xFF, 0xD9]);
    j
}

#[tokio::test]
async fn files_go_in_and_out_as_base64_through_the_gateway() {
    let f = function(&[Plane::Data]);
    let note = invoke(&f, v2(&post_json("/api/notes?media=true", json!({ "body": "" })), Auth::Jwt("alice"))).await;
    let note = note.json["id"].as_str().unwrap().to_string();
    let path = format!("/api/notes/{note}/attachments");
    let up = Req { method: "POST", path: &path, query: "", headers: vec![("content-type", "image/jpeg")], body: Some(jpeg()) };
    let att = invoke(&f, v2(&up, Auth::Jwt("alice"))).await;
    assert_eq!(att.status, 201, "{}", String::from_utf8_lossy(&att.body));
    let media = format!("/api/media/{}", att.json["id"].as_str().unwrap());
    let got = invoke(&f, v2(&get(&media), Auth::Jwt("alice"))).await;
    assert_eq!(got.status, 200);
    assert!(got.base64, "binary replies must be flagged base64 or API Gateway corrupts them");
    assert_eq!(&got.body[..2], &[0xFF, 0xD8], "a JPEG comes back byte for byte");
    assert_eq!(invoke(&f, v2(&get(&media), Auth::Jwt("bob"))).await.status, 404);
}

#[tokio::test]
async fn the_page_and_health_check_are_served_without_signing_in() {
    let f = function(&[Plane::Data]);
    let health = invoke(&f, v2(&get("/healthz"), Auth::None)).await;
    assert_eq!((health.status, health.body.as_slice()), (200, b"ok".as_slice()));
    let page = invoke(&f, v2(&get("/"), Auth::None)).await;
    assert_eq!(page.status, 200);
    assert!(String::from_utf8_lossy(&page.body).contains("<title>Chuck</title>"));
}

/// Not a pass/fail check: prints how long a request takes through the whole gateway path in this process, to compare with
/// the local server. Run with `cargo test -p chuck-lambda --release --test gateway timing -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn timing() {
    let f = function(&[Plane::Data]);
    let n = 2000;
    let t = std::time::Instant::now();
    for i in 0..n {
        invoke(&f, v2(&post_json("/api/notes", json!({ "body": format!("note {i} #t") })), Auth::Jwt("alice"))).await;
    }
    let write = t.elapsed();
    let t = std::time::Instant::now();
    for _ in 0..n {
        invoke(&f, v2(&Req { query: "limit=50", ..get("/api/notes") }, Auth::Jwt("alice"))).await;
    }
    println!("{n} writes: {:?} each; {n} page reads of 50: {:?} each", write / n, t.elapsed() / n);
}
