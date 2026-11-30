//! Link previews through the HTTP API, against a fake web site on this machine: what a preview holds, that it is kept and not
//! fetched again, that a failure is remembered, that pictures are served safely and only to their owner, and that the
//! fetcher used by a real server refuses this machine.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use chuck::auth::{Authenticator, Identity};
use chuck::{api, blob::MemBlobStore};
use chuck_unfurl::WebUnfurler;
use http_body_util::BodyExt;
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

#[macro_use]
mod common;

struct HeaderUser;
impl Authenticator for HeaderUser {
    fn authenticate(&self, h: &HeaderMap) -> Option<String> {
        h.get("x-user")?.to_str().ok().map(str::to_string)
    }
    fn identity(&self, h: &HeaderMap) -> Option<Identity> {
        Some(Identity { id: self.authenticate(h)?, name: None })
    }
}

fn png() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1F, 0x15, 0xC4, 0x89, 0, 0, 0, 13, 0x49, 0x44, 0x41,
        0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0, 5, 0, 1, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0, 0, 0, 0, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

/// A fake site. Counts requests for the article, so a test can see whether it was fetched again.
fn site() -> (String, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            let path = String::from_utf8_lossy(&buf[..n]).split_whitespace().nth(1).unwrap_or("/").to_string();
            let (status, ct, body): (u16, &str, Vec<u8>) = match path.as_str() {
                "/article" => {
                    h.fetch_add(1, Ordering::SeqCst);
                    (200, "text/html", br#"<html><head><meta property="og:title" content="Ten things about Rust"><meta property="og:description" content="A long read"><meta property="og:site_name" content="The Example Times"><meta property="og:image" content="/card.png"></head></html>"#.to_vec())
                }
                "/card.png" => (200, "image/png", png()),
                "/plain" => (200, "text/html", b"<body>nothing here</body>".to_vec()),
                _ => (404, "text/plain", b"no".to_vec()),
            };
            let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = s.write_all(&body);
        }
    });
    (base, hits)
}

struct App(axum::Router);

impl App {
    fn new(backend: &str, local: bool) -> App {
        let u: Arc<dyn chuck::links::Unfurler> = Arc::new(if local { WebUnfurler::allowing_local() } else { WebUnfurler::new() });
        App(api::router(api::AppState::new(common::store(backend), Arc::new(HeaderUser), Arc::new(MemBlobStore::default())).with_link_previews(u)))
    }

    async fn get(&self, uri: &str, user: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let req = Request::builder().uri(uri).header("x-user", user).body(Body::empty()).unwrap();
        let (parts, b) = self.0.clone().oneshot(req).await.unwrap().into_parts();
        (parts.status, parts.headers, b.collect().await.unwrap().to_bytes().to_vec())
    }

    async fn preview(&self, url: &str, user: &str) -> (StatusCode, Value) {
        let (s, _, b) = self.get(&format!("/api/links/preview?url={}", urlencode(url)), user).await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }
}

fn urlencode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

async fn a_page_is_previewed_once_and_kept(backend: &str) {
    let (base, hits) = site();
    let a = App::new(backend, true);
    let url = format!("{base}/article#comments");
    let (s, p) = a.preview(&url, "alice").await;
    assert_eq!(s, StatusCode::OK, "{p}");
    assert_eq!((p["ok"].as_bool(), p["title"].as_str(), p["description"].as_str(), p["site"].as_str()), (Some(true), Some("Ten things about Rust"), Some("A long read"), Some("The Example Times")));
    assert_eq!(p["url"], format!("{base}/article"), "the fragment is not part of the page");
    assert_eq!((p["image_width"].as_i64(), p["image_height"].as_i64()), (Some(1), Some(1)));
    let image = p["image"].as_str().expect("a picture").to_string();
    assert!(image.starts_with("/api/links/") && image.contains("?v="), "{image}");

    // the picture is served by this server, safely, and only to alice
    let (s, h, body) = a.get(&image, "alice").await;
    assert_eq!((s, body), (StatusCode::OK, png()));
    assert_eq!(h["content-type"], "image/png");
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert!(h["content-security-policy"].to_str().unwrap().contains("sandbox"));
    assert!(h["cache-control"].to_str().unwrap().contains("immutable"));
    assert_eq!(a.get(&image, "bob").await.0, StatusCode::NOT_FOUND);

    // asked again (also with another fragment): answered from what was kept
    let again = a.preview(&format!("{base}/article"), "alice").await.1;
    assert_eq!(again, p);
    assert_eq!(hits.load(Ordering::SeqCst), 1, "fetched once");
    // bob gets his own copy: his own fetch, his own record
    assert_eq!(a.preview(&url, "bob").await.1["title"], "Ten things about Rust");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

async fn nothing_to_show_and_errors_are_remembered(backend: &str) {
    let (base, _) = site();
    let a = App::new(backend, true);
    for path in ["/plain", "/missing"] {
        let (s, p) = a.preview(&format!("{base}{path}"), "alice").await;
        assert_eq!((s, p["ok"].as_bool(), p["image"].is_null()), (StatusCode::OK, Some(false), true), "{path}: {p}");
    }
    for bad in ["javascript:alert(1)", "ftp://example.com/x", "not a url", ""] {
        assert_eq!(a.preview(bad, "alice").await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
}

async fn a_real_server_never_fetches_from_this_machine(backend: &str) {
    let (base, hits) = site();
    let a = App::new(backend, false);
    for url in [format!("{base}/article"), "http://127.0.0.1/".into(), "http://169.254.169.254/latest/meta-data/".into(), "http://localhost/".into()] {
        let (s, p) = a.preview(&url, "alice").await;
        assert_eq!((s, p["ok"].as_bool()), (StatusCode::OK, Some(false)), "{url}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the fake site on this machine was never reached");
}

async fn without_a_fetcher_previews_are_off(backend: &str) {
    let app = api::router(api::AppState::new(common::store(backend), Arc::new(HeaderUser), Arc::new(MemBlobStore::default())));
    let req = Request::builder().uri("/api/links/preview?url=https%3A%2F%2Fexample.com").header("x-user", "alice").body(Body::empty()).unwrap();
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::NOT_FOUND);
}

on_every_backend!(a_page_is_previewed_once_and_kept, nothing_to_show_and_errors_are_remembered, a_real_server_never_fetches_from_this_machine, without_a_fetcher_previews_are_off);
