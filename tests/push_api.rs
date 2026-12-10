//! Browser push through the HTTP API: signing a device up, who can see or remove what, and the whole way from a due
//! reminder to an encrypted message arriving at a (fake) push service that only the right browser can read.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use cards::admin::reminders::ReminderDispatcher;
use cards::auth::{Authenticator, Identity};
use cards::notify::{Channel, NotifyRecords};
use cards::{api, blob::MemBlobStore};
use cards_webpush::{Vapid, WebPush};
use http_body_util::BodyExt;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::SecretKey;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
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

struct Harness {
    router: axum::Router,
    store: Arc<dyn cards::control::Store>,
}

/// `local`: accept http addresses on this machine, as the fake push service needs; the real channel never does.
fn harness(backend: &str, push: Option<bool>) -> Harness {
    let store = common::store(backend);
    let mut state = api::AppState::new(store.clone(), Arc::new(HeaderUser), Arc::new(MemBlobStore::default()));
    if let Some(local) = push {
        let v = Vapid::generate("mailto:test@example.com");
        state = state.with_webpush(Arc::new(if local { WebPush::allowing_local(v) } else { WebPush::new(v) }));
    }
    Harness { router: api::router(state), store }
}

impl Harness {
    async fn call(&self, method: &str, uri: &str, user: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = Request::builder().method(method).uri(uri).header("content-type", "application/json");
        if let Some(u) = user {
            r = r.header("x-user", u);
        }
        let resp = self.router.clone().oneshot(r.body(Body::from(body.map(|b| b.to_string()).unwrap_or_default())).unwrap()).await.unwrap();
        let (parts, b) = resp.into_parts();
        (parts.status, serde_json::from_slice(&b.collect().await.unwrap().to_bytes()).unwrap_or(Value::Null))
    }
}

struct Browser {
    secret: SecretKey,
    auth: [u8; 16],
}

impl Browser {
    fn new() -> Browser {
        let mut auth = [0u8; 16];
        auth.iter_mut().enumerate().for_each(|(i, b)| *b = (i as u8).wrapping_mul(17).wrapping_add(3));
        Browser { secret: SecretKey::random(&mut rand_core::OsRng), auth }
    }
    /// What `PushSubscription.toJSON()` gives, plus the zone the page adds.
    fn subscription(&self, endpoint: &str, tz: &str) -> Value {
        json!({
            "endpoint": endpoint,
            "keys": { "p256dh": B64.encode(self.secret.public_key().to_encoded_point(false).as_bytes()), "auth": B64.encode(self.auth) },
            "tz": tz
        })
    }
}

async fn key_is_published_only_when_push_runs(backend: &str) {
    let off = harness(backend, None);
    assert_eq!(off.call("GET", "/api/push/key", Some("a"), None).await.0, StatusCode::NOT_FOUND);
    let on = harness(backend, Some(false));
    let (s, v) = on.call("GET", "/api/push/key", Some("a"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(B64.decode(v["key"].as_str().unwrap()).unwrap().len(), 65, "an uncompressed P-256 point");
    assert_eq!(on.call("GET", "/api/push/key", None, None).await.0, StatusCode::UNAUTHORIZED);
}

async fn subscribing_is_validated_and_limited(backend: &str) {
    let h = harness(backend, Some(true));
    let b = Browser::new();
    let ok = b.subscription("http://127.0.0.1:9/p/1", "Europe/London");
    assert_eq!(h.call("POST", "/api/push/subscription", Some("a"), Some(ok.clone())).await.0, StatusCode::NO_CONTENT);
    assert_eq!(h.call("POST", "/api/push/subscription", Some("a"), Some(ok)).await.0, StatusCode::NO_CONTENT, "the same device again replaces it");
    let t = h.store.targets("a").await.unwrap();
    assert_eq!((t.len(), t[0].channel.as_str(), t[0].key.as_str(), t[0].tz.as_str()), (1, "webpush", "http://127.0.0.1:9/p/1", "Europe/London"));

    for (what, body) in [
        ("a time zone that does not exist", b.subscription("http://127.0.0.1:9/p/2", "Mars/Olympus")),
        ("keys that are not a curve point", json!({ "endpoint": "http://127.0.0.1:9/p/2", "keys": { "p256dh": "AAAA", "auth": B64.encode([0u8; 16]) } })),
        ("an auth secret of the wrong size", json!({ "endpoint": "http://127.0.0.1:9/p/2", "keys": { "p256dh": b.subscription("x", "")["keys"]["p256dh"], "auth": "AAAA" } })),
        ("no keys", json!({ "endpoint": "http://127.0.0.1:9/p/2" })),
    ] {
        let (s, _) = h.call("POST", "/api/push/subscription", Some("a"), Some(body)).await;
        assert!(s == StatusCode::BAD_REQUEST || s == StatusCode::UNPROCESSABLE_ENTITY, "{what}: {s}");
    }
    assert_eq!(h.store.targets("a").await.unwrap().len(), 1, "refused requests change nothing");

    // at most ten devices
    for i in 2..=10 {
        assert_eq!(h.call("POST", "/api/push/subscription", Some("a"), Some(b.subscription(&format!("http://127.0.0.1:9/p/{i}"), ""))).await.0, StatusCode::NO_CONTENT);
    }
    assert_eq!(h.call("POST", "/api/push/subscription", Some("a"), Some(b.subscription("http://127.0.0.1:9/p/11", ""))).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(h.call("POST", "/api/push/subscription", Some("a"), Some(b.subscription("http://127.0.0.1:9/p/3", "UTC"))).await.0, StatusCode::NO_CONTENT, "replacing one is not adding one");
    assert_eq!(h.store.targets("a").await.unwrap().len(), 10);

    // without a push service on the server
    let off = harness(backend, None);
    assert_eq!(off.call("POST", "/api/push/subscription", Some("a"), Some(b.subscription("https://8.8.8.8/p", ""))).await.0, StatusCode::NOT_FOUND);
}

async fn the_real_channel_refuses_addresses_inside_the_network(backend: &str) {
    let h = harness(backend, Some(false));
    let b = Browser::new();
    for endpoint in ["http://8.8.8.8/p", "https://127.0.0.1/p", "https://169.254.169.254/latest/meta-data", "https://10.0.0.7/p", "https://[::1]/p", "https://localhost/p"] {
        let (s, _) = h.call("POST", "/api/push/subscription", Some("a"), Some(b.subscription(endpoint, ""))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{endpoint}");
    }
    assert!(h.store.targets("a").await.unwrap().is_empty());
}

async fn nobody_can_see_or_remove_someone_elses_device(backend: &str) {
    let h = harness(backend, Some(true));
    let b = Browser::new();
    let sub = b.subscription("http://127.0.0.1:9/shared", "UTC");
    assert_eq!(h.call("POST", "/api/push/subscription", Some("alice"), Some(sub.clone())).await.0, StatusCode::NO_CONTENT);
    // bob knows the address and tries to remove it
    assert_eq!(h.call("POST", "/api/push/unsubscribe", Some("bob"), Some(json!({ "endpoint": "http://127.0.0.1:9/shared" }))).await.0, StatusCode::NO_CONTENT);
    assert_eq!(h.store.targets("alice").await.unwrap().len(), 1, "alice's device is still signed up");
    // bob signing up the same address gets a separate record and does not replace alice's
    let other = Browser::new();
    assert_eq!(h.call("POST", "/api/push/subscription", Some("bob"), Some(other.subscription("http://127.0.0.1:9/shared", "Asia/Tokyo"))).await.0, StatusCode::NO_CONTENT);
    let (a, bo) = (h.store.targets("alice").await.unwrap(), h.store.targets("bob").await.unwrap());
    assert_eq!((a[0].tz.as_str(), bo[0].tz.as_str()), ("UTC", "Asia/Tokyo"));
    assert_ne!(a[0].data, bo[0].data);
    // an administrator is not special here either
    assert_eq!(h.call("POST", "/api/push/unsubscribe", Some("root"), Some(json!({ "endpoint": "http://127.0.0.1:9/shared" }))).await.0, StatusCode::NO_CONTENT);
    assert_eq!(h.store.targets("alice").await.unwrap().len(), 1);
    // and removing your own works, twice
    for _ in 0..2 {
        assert_eq!(h.call("POST", "/api/push/unsubscribe", Some("alice"), Some(json!({ "endpoint": "http://127.0.0.1:9/shared" }))).await.0, StatusCode::NO_CONTENT);
    }
    assert!(h.store.targets("alice").await.unwrap().is_empty());
    assert_eq!(h.store.targets("bob").await.unwrap().len(), 1);
}

/// A fake push service: records what it is sent, answers 201.
fn fake_push_service() -> (String, Arc<Mutex<Vec<Vec<u8>>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/push/abc", l.local_addr().unwrap());
    let got = Arc::new(Mutex::new(Vec::new()));
    let log = got.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
            loop {
                let n = s.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                    let len = head.lines().find_map(|l| l.strip_prefix("content-length: ")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                    if buf.len() >= i + 4 + len {
                        log.lock().unwrap_or_else(|e| e.into_inner()).push(buf[i + 4..i + 4 + len].to_vec());
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let _ = write!(s, "HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    (url, got)
}

async fn a_due_reminder_reaches_the_signed_up_browser_and_only_that_browser(backend: &str) {
    let (endpoint, received) = fake_push_service();
    let h = harness(backend, Some(true));
    let alice = Browser::new();
    assert_eq!(h.call("POST", "/api/push/subscription", Some("alice"), Some(alice.subscription(&endpoint, "UTC"))).await.0, StatusCode::NO_CONTENT);

    // a reminder that is already due, and a daily one
    let (s, once) = h.call("POST", "/api/notes", Some("alice"), Some(json!({ "body": "call the plumber #home", "remind_at": 100 }))).await;
    assert_eq!(s, StatusCode::CREATED);
    let (_, daily) = h.call("POST", "/api/notes", Some("alice"), Some(json!({ "body": "standup", "remind_at": 200, "repeat": "daily" }))).await;
    // someone else's reminder must not be sent to alice's browser
    h.call("POST", "/api/notes", Some("bob"), Some(json!({ "body": "bob's secret", "remind_at": 100 }))).await;

    // the sender, built the way the server builds it, with the same key the page was given
    let records: Arc<dyn NotifyRecords> = h.store.clone();
    let channel: Arc<dyn Channel> = Arc::new(WebPush::allowing_local(Vapid::generate("mailto:test@example.com")));
    let sender = ReminderDispatcher::new(records, vec![channel]).with_clock(|| 1_000_000);
    let r = sender.tick().await.unwrap();
    assert_eq!((r.due, r.delivered, r.moved_on), (2, 2, 2));

    let bodies: Vec<Value> = received.lock().unwrap().iter().map(|m| serde_json::from_slice(&cards_webpush::decrypt(m, &alice.secret, &alice.auth).unwrap()).unwrap()).collect();
    let texts: Vec<&str> = bodies.iter().map(|b| b["body"].as_str().unwrap()).collect();
    assert_eq!(texts, vec!["call the plumber #home", "standup"], "soonest first, and nothing of bob's");
    assert_eq!(bodies[0]["id"], once["id"]);
    assert_eq!(bodies[0]["title"], "Reminder");
    // another browser cannot read what was sent to alice's
    let eve = Browser::new();
    assert!(cards_webpush::decrypt(&received.lock().unwrap()[0], &eve.secret, &eve.auth).is_err());

    // the reminders moved on: the one-off is done, the daily one is due tomorrow at the same time of day
    let (_, notes) = h.call("GET", "/api/notes", Some("alice"), None).await;
    let find = |id: &Value| notes["notes"].as_array().unwrap().iter().find(|n| n["id"] == *id).unwrap().clone();
    assert_eq!(find(&once["id"])["reminder_done"], true);
    assert_eq!((find(&daily["id"])["reminder_done"].clone(), find(&daily["id"])["remind_at"].clone()), (json!(false), json!(200 + 86_400 * 12)));
    assert_eq!(sender.tick().await.unwrap().delivered, 0, "nothing is sent twice");
    assert_eq!(received.lock().unwrap().len(), 2);
}

on_every_backend!(
    key_is_published_only_when_push_runs,
    subscribing_is_validated_and_limited,
    the_real_channel_refuses_addresses_inside_the_network,
    nobody_can_see_or_remove_someone_elses_device,
    a_due_reminder_reaches_the_signed_up_browser_and_only_that_browser
);
