//! Browser push as a reminder delivery channel: `WebPush` implements `chuck_data::notify::Channel`.
//!
//! The pieces, each of which can be tested without a browser:
//!
//! * `Vapid`: the server's signing key (RFC 8292). Push services use it to know which server is sending, and the browser
//!   is given its public half when it subscribes.
//! * `encrypt`: RFC 8291 message encryption (aes128gcm). Only the subscribed browser can read what is sent, not the push
//!   service in between.
//! * `WebPush::deliver`: one HTTPS POST to the subscription's URL, with the response mapped to `DeliveryError`.
//!
//! A subscription URL is chosen by the client, so the server would POST to whatever address a client names. To keep that
//! from reaching internal services, the URL must be https, and the name must resolve only to public addresses; both are
//! checked when the subscription is accepted and again when connecting (see `PublicOnly`).

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use async_trait::async_trait;
use chuck_data::notify::{Channel, DeliveryError, Message, Target};
use hkdf::Hkdf;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use rand_core::OsRng;
use sha2::Sha256;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

pub const CHANNEL: &str = "webpush";

/// What a push service will accept in one message: 4096 bytes, less 86 for the header, 1 for padding and 16 for the tag.
pub const MAX_PAYLOAD: usize = 3993;
const RECORD_SIZE: u32 = 4096;

// ---------------------------------------------------------------- VAPID

/// The server's identity towards push services.
#[derive(Clone)]
pub struct Vapid {
    key: SigningKey,
    subject: String,
}

impl Vapid {
    pub fn generate(subject: &str) -> Vapid {
        Vapid { key: SigningKey::random(&mut OsRng), subject: subject.to_string() }
    }

    /// From the private key as the base64url text `private_key()` gives.
    pub fn from_private_key(b64: &str, subject: &str) -> Result<Vapid, String> {
        let raw = B64.decode(b64.trim()).map_err(|_| "the push key is not base64url".to_string())?;
        let key = SigningKey::from_slice(&raw).map_err(|_| "the push key is not a P-256 private key".to_string())?;
        Ok(Vapid { key, subject: subject.to_string() })
    }

    /// The private key as base64url text, for storing.
    pub fn private_key(&self) -> String {
        B64.encode(self.key.to_bytes())
    }

    /// The public key as base64url of the 65-byte uncompressed point: what a browser passes as `applicationServerKey`.
    pub fn public_key(&self) -> String {
        B64.encode(self.key.verifying_key().to_encoded_point(false).as_bytes())
    }

    /// The `Authorization` header for a message to the push service at `audience` (its origin, such as
    /// `https://fcm.googleapis.com`), valid until `exp` (unix seconds; push services allow at most 24 hours).
    pub fn authorization(&self, audience: &str, exp: u64) -> String {
        let head = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = serde_json::json!({ "aud": audience, "exp": exp, "sub": self.subject });
        let signing_input = format!("{head}.{}", B64.encode(claims.to_string()));
        let sig: Signature = self.key.sign(signing_input.as_bytes());
        format!("vapid t={signing_input}.{}, k={}", B64.encode(sig.to_bytes()), self.public_key())
    }
}

// ---------------------------------------------------------------- message encryption (RFC 8291)

fn derive(ecdh: &[u8], auth: &[u8], ua_public: &[u8], as_public: &[u8], salt: &[u8]) -> Result<([u8; 16], [u8; 12]), String> {
    let mut info = b"WebPush: info\0".to_vec();
    info.extend_from_slice(ua_public);
    info.extend_from_slice(as_public);
    let mut ikm = [0u8; 32];
    Hkdf::<Sha256>::new(Some(auth), ecdh).expand(&info, &mut ikm).map_err(|e| e.to_string())?;
    let h = Hkdf::<Sha256>::new(Some(salt), &ikm);
    let (mut cek, mut nonce) = ([0u8; 16], [0u8; 12]);
    h.expand(b"Content-Encoding: aes128gcm\0", &mut cek).map_err(|e| e.to_string())?;
    h.expand(b"Content-Encoding: nonce\0", &mut nonce).map_err(|e| e.to_string())?;
    Ok((cek, nonce))
}

/// Encrypts `payload` for the browser holding `ua_public` (65 bytes) and `auth` (16 bytes), as one record. `as_secret` and
/// `salt` must be fresh for every message in real use; they are parameters so the RFC's example can be reproduced.
pub fn encrypt(payload: &[u8], ua_public: &[u8], auth: &[u8], as_secret: &SecretKey, salt: &[u8; 16]) -> Result<Vec<u8>, String> {
    if payload.len() > MAX_PAYLOAD {
        return Err(format!("a push message holds at most {MAX_PAYLOAD} bytes"));
    }
    let ua = PublicKey::from_sec1_bytes(ua_public).map_err(|_| "the browser's public key is not a P-256 point".to_string())?;
    let as_public = as_secret.public_key().to_encoded_point(false);
    let shared = p256::ecdh::diffie_hellman(as_secret.to_nonzero_scalar(), ua.as_affine());
    let (cek, nonce) = derive(shared.raw_secret_bytes(), auth, ua_public, as_public.as_bytes(), salt)?;
    let mut plain = payload.to_vec();
    plain.push(2); // the last record's padding delimiter
    let cipher = Aes128Gcm::new_from_slice(&cek).map_err(|e| e.to_string())?;
    let sealed = cipher.encrypt(Nonce::from_slice(&nonce), plain.as_slice()).map_err(|_| "encryption failed".to_string())?;
    let mut body = salt.to_vec();
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(as_public.as_bytes().len() as u8);
    body.extend_from_slice(as_public.as_bytes());
    body.extend_from_slice(&sealed);
    Ok(body)
}

/// Encrypts with a fresh key and salt.
pub fn encrypt_fresh(payload: &[u8], ua_public: &[u8], auth: &[u8]) -> Result<Vec<u8>, String> {
    let secret = SecretKey::random(&mut OsRng);
    let mut salt = [0u8; 16];
    rand_core::RngCore::fill_bytes(&mut OsRng, &mut salt);
    encrypt(payload, ua_public, auth, &secret, &salt)
}

/// What the browser does with a message; here so the tests can prove a round trip.
pub fn decrypt(body: &[u8], ua_secret: &SecretKey, auth: &[u8]) -> Result<Vec<u8>, String> {
    if body.len() < 21 {
        return Err("too short".into());
    }
    let salt = &body[..16];
    let idlen = body[20] as usize;
    if body.len() < 21 + idlen + 17 {
        return Err("too short".into());
    }
    let as_public = &body[21..21 + idlen];
    let sealed = &body[21 + idlen..];
    let ua_public = ua_secret.public_key().to_encoded_point(false);
    let as_pk = PublicKey::from_sec1_bytes(as_public).map_err(|_| "bad sender key".to_string())?;
    let shared = p256::ecdh::diffie_hellman(ua_secret.to_nonzero_scalar(), as_pk.as_affine());
    let (cek, nonce) = derive(shared.raw_secret_bytes(), auth, ua_public.as_bytes(), as_public, salt)?;
    let cipher = Aes128Gcm::new_from_slice(&cek).map_err(|e| e.to_string())?;
    let mut plain = cipher.decrypt(Nonce::from_slice(&nonce), sealed).map_err(|_| "decryption failed".to_string())?;
    match plain.pop() {
        Some(2) => Ok(plain),
        _ => Err("missing padding delimiter".into()),
    }
}

// ---------------------------------------------------------------- where it may connect

/// True for an address that is on the public internet. Everything a server could be tricked into reaching on its own
/// network (loopback, private ranges, link-local including cloud metadata addresses, and so on) is false.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => is_public_v4(a),
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let s = a.segments();
            !(a.is_unspecified()
                || a.is_loopback()
                || a.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
                || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 link local
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || a == Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1))
        }
    }
}

fn is_public_v4(a: Ipv4Addr) -> bool {
    let o = a.octets();
    !(a.is_unspecified()
        || a.is_loopback()
        || a.is_private()
        || a.is_link_local()
        || a.is_broadcast()
        || a.is_multicast()
        || a.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 shared address space
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15 benchmarking
        || o[0] >= 240)
}

/// Resolves names for the HTTP client and drops every address that is not public, so a name that points inside the
/// network (or is changed to point there after it was checked) cannot be connected to.
struct PublicOnly;

impl ureq::Resolver for PublicOnly {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        let all: Vec<SocketAddr> = netloc.to_socket_addrs()?.collect();
        let ok: Vec<SocketAddr> = all.into_iter().filter(|a| is_public(a.ip())).collect();
        if ok.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "that address is not a public one"));
        }
        Ok(ok)
    }
}

/// Checks a subscription URL a client sent: https, a host name or public address, the standard port, no credentials, and
/// (unless `allow_local`) a name that resolves only to public addresses. Returns the origin to use as the VAPID audience.
pub fn check_endpoint(endpoint: &str, allow_local: bool) -> Result<String, String> {
    if endpoint.len() > 2048 {
        return Err("the push address is too long".into());
    }
    let u = url::Url::parse(endpoint).map_err(|_| "the push address is not a URL".to_string())?;
    if allow_local {
        if !matches!(u.scheme(), "http" | "https") {
            return Err("the push address must be http or https".into());
        }
    } else {
        if u.scheme() != "https" {
            return Err("the push address must be https".into());
        }
        if !u.username().is_empty() || u.password().is_some() {
            return Err("the push address must not contain a password".into());
        }
        if u.port().map_or(false, |p| p != 443) {
            return Err("the push address must use the standard port".into());
        }
    }
    let host = u.host_str().ok_or("the push address has no host")?.to_string();
    if !allow_local {
        let port = u.port_or_known_default().unwrap_or(443);
        match (host.as_str(), port).to_socket_addrs() {
            Ok(addrs) => {
                let addrs: Vec<_> = addrs.collect();
                if addrs.is_empty() || addrs.iter().any(|a| !is_public(a.ip())) {
                    return Err("the push address does not point to a public server".into());
                }
            }
            Err(_) => return Err("the push address's host name does not resolve".into()),
        }
    }
    Ok(u.origin().ascii_serialization())
}

// ---------------------------------------------------------------- the channel

#[derive(Clone)]
pub struct WebPush {
    vapid: Vapid,
    agent: ureq::Agent,
    allow_local: bool,
    ttl_secs: u32,
}

impl WebPush {
    pub fn new(vapid: Vapid) -> WebPush {
        let agent = ureq::AgentBuilder::new().resolver(PublicOnly).timeout(Duration::from_secs(15)).redirects(0).build();
        WebPush { vapid, agent, allow_local: false, ttl_secs: 6 * 3600 }
    }

    /// For tests: allows http and local addresses so a fake push service on this machine can be used.
    pub fn allowing_local(vapid: Vapid) -> WebPush {
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).redirects(0).build();
        WebPush { vapid, agent, allow_local: true, ttl_secs: 60 }
    }

    pub fn public_key(&self) -> String {
        self.vapid.public_key()
    }

    /// Validates what a browser sent when it subscribed, and returns the target to store.
    pub fn target_from_subscription(&self, endpoint: &str, p256dh: &str, auth: &str, tz: &str) -> Result<Target, String> {
        check_endpoint(endpoint, self.allow_local)?;
        let k = B64.decode(p256dh.trim_end_matches('=')).map_err(|_| "p256dh is not base64url".to_string())?;
        PublicKey::from_sec1_bytes(&k).map_err(|_| "p256dh is not a P-256 point".to_string())?;
        let a = B64.decode(auth.trim_end_matches('=')).map_err(|_| "auth is not base64url".to_string())?;
        if a.len() != 16 {
            return Err("auth must be 16 bytes".into());
        }
        let data = serde_json::json!({ "p256dh": B64.encode(&k), "auth": B64.encode(&a) }).to_string();
        Ok(Target { channel: CHANNEL.into(), key: endpoint.to_string(), data, tz: tz.to_string() })
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What the page's service worker receives: JSON with a title, a body and the card id.
pub fn payload(m: &Message) -> Vec<u8> {
    serde_json::json!({ "title": m.title, "body": m.body, "id": m.id }).to_string().into_bytes()
}

impl WebPush {
    /// The whole delivery as blocking work: checking the address resolves its name, and the HTTP client waits for the answer.
    fn deliver_blocking(&self, target: &Target, message: &Message) -> Result<(), DeliveryError> {
        let bad = |what: &str| DeliveryError::Failed(format!("this subscription is unusable: {what}"));
        let keys: serde_json::Value = serde_json::from_str(&target.data).map_err(|_| bad("its keys are unreadable"))?;
        let ua_public = keys["p256dh"].as_str().and_then(|s| B64.decode(s).ok()).ok_or_else(|| bad("no p256dh"))?;
        let auth = keys["auth"].as_str().and_then(|s| B64.decode(s).ok()).ok_or_else(|| bad("no auth"))?;
        let audience = check_endpoint(&target.key, self.allow_local).map_err(|e| DeliveryError::Failed(e))?;

        let mut m = message.clone();
        // keep the whole message inside what a push service accepts
        while payload(&m).len() > MAX_PAYLOAD {
            let keep = m.body.chars().count().saturating_sub(100);
            m.body = m.body.chars().take(keep).collect();
        }
        let body = encrypt_fresh(&payload(&m), &ua_public, &auth).map_err(DeliveryError::Failed)?;

        let req = self
            .agent
            .post(&target.key)
            .set("Content-Encoding", "aes128gcm")
            .set("Content-Type", "application/octet-stream")
            .set("TTL", &self.ttl_secs.to_string())
            .set("Urgency", "high")
            .set("Topic", &topic(&message.id))
            .set("Authorization", &self.vapid.authorization(&audience, now_secs() + 12 * 3600));
        match req.send_bytes(&body) {
            Ok(r) if (200..300).contains(&r.status()) => Ok(()),
            Ok(r) => Err(DeliveryError::Failed(format!("push service answered {}", r.status()))),
            Err(ureq::Error::Status(code @ (404 | 410), resp)) => {
                // Worth knowing when a device is forgotten: the push service's own words say why.
                let why = resp.into_string().unwrap_or_default();
                eprintln!("push service answered {code} for a device, so it is forgotten: {}", why.chars().take(200).collect::<String>());
                Err(DeliveryError::Gone)
            }
            Err(ureq::Error::Status(code, _)) if code == 429 || code >= 500 => Err(DeliveryError::Retry(format!("push service answered {code}"))),
            Err(ureq::Error::Status(code, _)) => Err(DeliveryError::Failed(format!("push service answered {code}"))),
            Err(ureq::Error::Transport(t)) => Err(DeliveryError::Retry(t.to_string())),
        }
    }
}

#[async_trait]
impl Channel for WebPush {
    fn name(&self) -> &'static str {
        CHANNEL
    }

    async fn deliver(&self, target: &Target, message: &Message) -> Result<(), DeliveryError> {
        let (this, t, m) = (self.clone(), target.clone(), message.clone());
        chuck_core::blocking::run(move || this.deliver_blocking(&t, &m)).await.map_err(|e| DeliveryError::Retry(e.to_string()))?
    }
}

/// A push `Topic` is at most 32 characters of the URL-safe base64 alphabet; a newer message with the same topic replaces
/// one the device has not shown yet.
fn topic(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn b(s: &str) -> Vec<u8> {
        B64.decode(s).unwrap()
    }

    // RFC 8291 section 5 and appendix A
    const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";
    const UA_PRIVATE: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
    const UA_PUBLIC: &str = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
    const SALT: &str = "DGv6ra1nlYgDCS1FRnbzlw";
    const EXPECTED: &str = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN";

    #[test]
    fn reproduces_the_rfc_8291_example() {
        let secret = SecretKey::from_slice(&b(AS_PRIVATE)).unwrap();
        let salt: [u8; 16] = b(SALT).try_into().unwrap();
        let body = encrypt(b"When I grow up, I want to be a watermelon", &b(UA_PUBLIC), &b(AUTH), &secret, &salt).unwrap();
        assert_eq!(B64.encode(&body), EXPECTED);
    }

    #[test]
    fn the_browser_can_read_what_was_sent() {
        let ua = SecretKey::from_slice(&b(UA_PRIVATE)).unwrap();
        assert_eq!(decrypt(&b(EXPECTED), &ua, &b(AUTH)).unwrap(), b"When I grow up, I want to be a watermelon");
        let body = encrypt_fresh("héllo ✓".as_bytes(), &b(UA_PUBLIC), &b(AUTH)).unwrap();
        assert_eq!(decrypt(&body, &ua, &b(AUTH)).unwrap(), "héllo ✓".as_bytes());
        // a different browser, or a changed byte, cannot read it
        let other = SecretKey::random(&mut OsRng);
        assert!(decrypt(&body, &other, &b(AUTH)).is_err());
        let mut bad = body.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(decrypt(&bad, &ua, &b(AUTH)).is_err());
        assert!(decrypt(&body, &ua, &[0; 16]).is_err());
    }

    #[test]
    fn oversize_payloads_are_refused() {
        assert!(encrypt_fresh(&vec![b'x'; MAX_PAYLOAD], &b(UA_PUBLIC), &b(AUTH)).is_ok());
        assert!(encrypt_fresh(&vec![b'x'; MAX_PAYLOAD + 1], &b(UA_PUBLIC), &b(AUTH)).is_err());
        assert!(encrypt_fresh(b"x", &[4; 65], &b(AUTH)).is_err(), "not a point on the curve");
    }

    #[test]
    fn vapid_header_is_a_valid_signed_token() {
        use p256::ecdsa::signature::Verifier;
        let v = Vapid::generate("mailto:admin@example.com");
        let h = v.authorization("https://push.example.net", 2_000_000_000);
        let rest = h.strip_prefix("vapid t=").unwrap();
        let (token, k) = rest.split_once(", k=").unwrap();
        assert_eq!(k, v.public_key());
        assert_eq!(b(k).len(), 65);
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let claims: serde_json::Value = serde_json::from_slice(&b(parts[1])).unwrap();
        assert_eq!(claims["aud"], "https://push.example.net");
        assert_eq!(claims["exp"], 2_000_000_000u64);
        assert_eq!(claims["sub"], "mailto:admin@example.com");
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&b(parts[0])).unwrap()["alg"], "ES256");
        let sig = Signature::from_slice(&b(parts[2])).unwrap();
        v.key.verifying_key().verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig).unwrap();
    }

    #[test]
    fn vapid_key_round_trips_through_text() {
        let v = Vapid::generate("mailto:a@b.c");
        let again = Vapid::from_private_key(&v.private_key(), "mailto:a@b.c").unwrap();
        assert_eq!(v.public_key(), again.public_key());
        assert!(Vapid::from_private_key("not a key", "x").is_err());
        assert!(Vapid::from_private_key(&B64.encode([0u8; 32]), "x").is_err(), "zero is not a valid private key");
    }

    #[test]
    fn only_public_addresses_pass() {
        for ok in ["8.8.8.8", "142.250.80.46", "2607:f8b0:4004:c07::71", "::ffff:8.8.8.8"] {
            assert!(is_public(ok.parse().unwrap()), "{ok}");
        }
        for no in [
            "127.0.0.1", "10.1.2.3", "172.16.0.1", "172.31.255.255", "192.168.1.1", "169.254.169.254", "0.0.0.0", "100.64.0.1", "198.18.0.1",
            "224.0.0.1", "255.255.255.255", "240.0.0.1", "192.0.2.1", "::1", "::", "fe80::1", "fc00::1", "fd12:3456::1", "ff02::1", "::ffff:127.0.0.1",
            "::ffff:10.0.0.1", "2001:db8::1",
        ] {
            assert!(!is_public(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn endpoint_checks() {
        for bad in [
            "http://fcm.googleapis.com/x", "https://user:pw@8.8.8.8/x", "https://8.8.8.8:8443/x", "https://127.0.0.1/x", "https://[::1]/x",
            "https://169.254.169.254/latest/meta-data", "https://10.0.0.5/x", "ftp://8.8.8.8/x", "not a url", "https://localhost/x", "",
        ] {
            assert!(check_endpoint(bad, false).is_err(), "{bad}");
        }
        assert_eq!(check_endpoint("https://8.8.8.8/push/abc", false).unwrap(), "https://8.8.8.8");
        assert!(check_endpoint(&format!("https://8.8.8.8/{}", "a".repeat(3000)), false).is_err());
        assert!(check_endpoint("http://127.0.0.1:9/x", true).is_ok(), "tests may use a local fake");
    }

    #[test]
    fn subscriptions_are_validated_and_normalised() {
        let w = WebPush::new(Vapid::generate("mailto:a@b.c"));
        let t = w.target_from_subscription("https://8.8.8.8/p/1", UA_PUBLIC, AUTH, "Europe/London").unwrap();
        assert_eq!((t.channel.as_str(), t.key.as_str(), t.tz.as_str()), ("webpush", "https://8.8.8.8/p/1", "Europe/London"));
        assert!(w.target_from_subscription("https://127.0.0.1/p", UA_PUBLIC, AUTH, "").is_err());
        assert!(w.target_from_subscription("https://8.8.8.8/p", "AAAA", AUTH, "").is_err(), "not a curve point");
        assert!(w.target_from_subscription("https://8.8.8.8/p", UA_PUBLIC, "AAAA", "").is_err(), "auth is 16 bytes");
        assert!(w.target_from_subscription("https://8.8.8.8/p", "!!", AUTH, "").is_err());
    }

    /// A one-shot fake push service: answers with `status` and records the request it got.
    fn fake_service(status: u16) -> (String, Arc<Mutex<Vec<(String, Vec<u8>)>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/push/1", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in l.incoming() {
                let mut s = stream.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, len) = loop {
                    let n = s.read(&mut chunk).unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head.lines().find_map(|l| l.strip_prefix("content-length: ")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                        if buf.len() >= i + 4 + len {
                            break (i + 4, len);
                        }
                    }
                    if n == 0 {
                        break (buf.len(), 0);
                    }
                };
                log.lock().unwrap_or_else(|e| e.into_inner()).push((String::from_utf8_lossy(&buf[..head_end]).to_string(), buf[head_end..head_end + len].to_vec()));
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        (url, seen)
    }

    fn browser() -> (SecretKey, Vec<u8>, [u8; 16]) {
        let sk = SecretKey::random(&mut OsRng);
        let mut auth = [0u8; 16];
        rand_core::RngCore::fill_bytes(&mut OsRng, &mut auth);
        let public = sk.public_key().to_encoded_point(false).as_bytes().to_vec();
        (sk, public, auth)
    }

    fn msg() -> Message {
        Message { id: "01HZX3J9K2M4N5P6Q7R8S9T0VW".into(), title: "Reminder".into(), body: "call the plumber".into() }
    }

    #[test]
    fn delivers_an_encrypted_message_with_the_right_headers() {
        let (url, seen) = fake_service(201);
        let (sk, public, auth) = browser();
        let w = WebPush::allowing_local(Vapid::generate("mailto:a@b.c"));
        let t = w.target_from_subscription(&url, &B64.encode(&public), &B64.encode(auth), "UTC").unwrap();
        w.deliver_blocking(&t, &msg()).unwrap();
        let (head, body) = seen.lock().unwrap_or_else(|e| e.into_inner())[0].clone();
        let h = head.to_lowercase();
        assert!(h.starts_with("post /push/1 "), "{head}");
        for want in ["content-encoding: aes128gcm", "urgency: high", "ttl: 60", "topic: 01hzx3j9k2m4n5p6q7r8s9t0vw", "authorization: vapid t="] {
            assert!(h.contains(want), "missing {want} in {head}");
        }
        let plain = decrypt(&body, &sk, &auth).unwrap();
        let m: serde_json::Value = serde_json::from_slice(&plain).unwrap();
        assert_eq!((m["title"].as_str(), m["body"].as_str(), m["id"].as_str()), (Some("Reminder"), Some("call the plumber"), Some("01HZX3J9K2M4N5P6Q7R8S9T0VW")));
    }

    #[test]
    fn push_service_answers_map_to_delivery_errors() {
        let (sk, public, auth) = browser();
        let _ = sk;
        let w = WebPush::allowing_local(Vapid::generate("mailto:a@b.c"));
        for (status, want) in [(404u16, DeliveryError::Gone), (410, DeliveryError::Gone)] {
            let (url, _) = fake_service(status);
            let t = w.target_from_subscription(&url, &B64.encode(&public), &B64.encode(auth), "").unwrap();
            assert_eq!(w.deliver_blocking(&t, &msg()), Err(want), "{status}");
        }
        for status in [429u16, 500, 503] {
            let (url, _) = fake_service(status);
            let t = w.target_from_subscription(&url, &B64.encode(&public), &B64.encode(auth), "").unwrap();
            assert!(matches!(w.deliver_blocking(&t, &msg()), Err(DeliveryError::Retry(_))), "{status}");
        }
        for status in [400u16, 401, 403, 413] {
            let (url, _) = fake_service(status);
            let t = w.target_from_subscription(&url, &B64.encode(&public), &B64.encode(auth), "").unwrap();
            assert!(matches!(w.deliver_blocking(&t, &msg()), Err(DeliveryError::Failed(_))), "{status}");
        }
        // nothing listening: a network problem is worth retrying
        let t = w.target_from_subscription("http://127.0.0.1:1/x", &B64.encode(&public), &B64.encode(auth), "").unwrap();
        assert!(matches!(w.deliver_blocking(&t, &msg()), Err(DeliveryError::Retry(_))));
    }

    #[test]
    fn the_production_channel_refuses_local_addresses_at_delivery_too() {
        let (url, seen) = fake_service(201);
        let (_, public, auth) = browser();
        let w = WebPush::new(Vapid::generate("mailto:a@b.c"));
        // a target stored before a check existed, or edited in the database, still cannot be used to reach in
        let t = Target { channel: "webpush".into(), key: url, data: serde_json::json!({ "p256dh": B64.encode(&public), "auth": B64.encode(auth) }).to_string(), tz: "".into() };
        assert!(matches!(w.deliver_blocking(&t, &msg()), Err(DeliveryError::Failed(_))));
        assert!(seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(), "no request was made");
    }

    #[test]
    fn a_broken_stored_subscription_fails_cleanly() {
        let w = WebPush::allowing_local(Vapid::generate("mailto:a@b.c"));
        for data in ["", "{}", "{\"p256dh\":\"!!\",\"auth\":\"!!\"}"] {
            let t = Target { channel: "webpush".into(), key: "http://127.0.0.1:1/x".into(), data: data.into(), tz: "".into() };
            assert!(matches!(w.deliver_blocking(&t, &msg()), Err(DeliveryError::Failed(_))), "{data}");
        }
    }

    #[test]
    fn long_reminders_are_cut_to_fit() {
        let (url, seen) = fake_service(201);
        let (sk, public, auth) = browser();
        let w = WebPush::allowing_local(Vapid::generate("mailto:a@b.c"));
        let t = w.target_from_subscription(&url, &B64.encode(&public), &B64.encode(auth), "").unwrap();
        let mut m = msg();
        m.body = "é".repeat(5000);
        w.deliver_blocking(&t, &m).unwrap();
        let plain = decrypt(&seen.lock().unwrap_or_else(|e| e.into_inner())[0].1, &sk, &auth).unwrap();
        assert!(plain.len() <= MAX_PAYLOAD);
    }
}
