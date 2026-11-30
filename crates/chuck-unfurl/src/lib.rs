//! Fetching link previews from the web: `WebUnfurler` implements `chuck_data::links::Unfurler`.
//!
//! The server fetches a page because a user linked to it, so what it may connect to is limited the same way push deliveries
//! are: names must resolve only to public internet addresses (checked on every connection, redirects included), on port 80
//! or 443. Every fetch has a time limit and a size limit, and only HTML pages and images are read.

pub mod html;

use async_trait::async_trait;
use chuck_core::net::is_public;
use chuck_data::links::{Fetched, Unfurler};
use std::io::Read;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;

/// Most of a page that is read.
pub const MAX_PAGE_BYTES: u64 = 1024 * 1024;
/// Largest preview picture that is downloaded.
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
const USER_AGENT: &str = "Mozilla/5.0 (compatible; ChuckBot/1.0; +link preview for a self-hosted notes app)";

/// Resolves names and drops every address that is not public, or not on a web port. Used for every connection, so a redirect
/// to an internal address, or a name later pointed at one, is refused too.
struct PublicWeb;

impl ureq::Resolver for PublicWeb {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        let refuse = |why: &str| std::io::Error::new(std::io::ErrorKind::PermissionDenied, why.to_string());
        let all: Vec<SocketAddr> = netloc.to_socket_addrs()?.collect();
        if all.iter().any(|a| a.port() != 80 && a.port() != 443) {
            return Err(refuse("only the standard web ports are fetched"));
        }
        let ok: Vec<SocketAddr> = all.into_iter().filter(|a| is_public(a.ip())).collect();
        if ok.is_empty() {
            return Err(refuse("that address is not a public one"));
        }
        Ok(ok)
    }
}

#[derive(Clone)]
pub struct WebUnfurler {
    agent: ureq::Agent,
}

impl Default for WebUnfurler {
    fn default() -> Self {
        Self::new()
    }
}

impl WebUnfurler {
    pub fn new() -> WebUnfurler {
        WebUnfurler { agent: agent().resolver(PublicWeb).build() }
    }

    /// For tests only: also fetches from this machine and any port, so a fake site on localhost can be used.
    pub fn allowing_local() -> WebUnfurler {
        WebUnfurler { agent: agent().build() }
    }

    fn get(&self, url: &str, accept: &str, limit: u64) -> Result<(String, Vec<u8>, String), String> {
        let r = self.agent.get(url).set("Accept", accept).set("Accept-Language", "en").call().map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("the site answered {code}"),
            ureq::Error::Transport(t) => t.to_string(),
        })?;
        let final_url = r.get_url().to_string();
        let ctype = r.header("content-type").unwrap_or("").to_ascii_lowercase();
        let mut body = Vec::new();
        r.into_reader().take(limit).read_to_end(&mut body).map_err(|e| e.to_string())?;
        Ok((ctype, body, final_url))
    }

    /// Everything blocking, in one place.
    fn unfurl_blocking(&self, url: &str) -> Result<Option<Fetched>, String> {
        let (ctype, body, final_url) = self.get(url, "text/html,application/xhtml+xml;q=0.9,image/*;q=0.8", MAX_PAGE_BYTES)?;
        // a link straight to a picture previews as that picture
        if ctype.starts_with("image/") {
            let full = if body.len() as u64 >= MAX_PAGE_BYTES { self.get(url, "image/*", MAX_IMAGE_BYTES)?.1 } else { body };
            return Ok(Some(Fetched { title: file_name(&final_url), site: host(&final_url), image: Some(full), ..Default::default() }));
        }
        if !(ctype.contains("html") || ctype.is_empty()) {
            return Ok(None);
        }
        let text = decode(&body, &ctype);
        let meta = html::parse(&text);
        let image = meta
            .image
            .as_deref()
            .and_then(|i| url::Url::parse(&final_url).ok()?.join(i).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .and_then(|u| self.get(u.as_str(), "image/*", MAX_IMAGE_BYTES).ok())
            .filter(|(ct, b, _)| ct.starts_with("image/") && (b.len() as u64) < MAX_IMAGE_BYTES)
            .map(|(_, b, _)| b);
        if meta.title.is_none() && meta.description.is_none() && image.is_none() {
            return Ok(None);
        }
        Ok(Some(Fetched { title: meta.title, description: meta.description, site: meta.site.or_else(|| host(&final_url)), image }))
    }
}

fn agent() -> ureq::AgentBuilder {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout(Duration::from_secs(6))
        .redirects(5)
        .user_agent(USER_AGENT)
}

/// The site's name when the page does not give one: its host, without `www.`.
fn host(u: &str) -> Option<String> {
    let h = url::Url::parse(u).ok()?.host_str()?.to_string();
    Some(h.strip_prefix("www.").unwrap_or(&h).to_string())
}

fn file_name(u: &str) -> Option<String> {
    let p = url::Url::parse(u).ok()?;
    p.path_segments()?.filter(|s| !s.is_empty()).last().map(|s| s.to_string())
}

/// The page's text. UTF-8 unless the server or the page says Latin-1 / Windows-1252, which are read byte for byte.
fn decode(body: &[u8], ctype: &str) -> String {
    let head = String::from_utf8_lossy(&body[..body.len().min(2048)]).to_ascii_lowercase();
    let latin = ["iso-8859-1", "latin1", "windows-1252", "cp1252"];
    let says_latin = latin.iter().any(|l| ctype.contains(&format!("charset={l}")) || head.contains(&format!("charset={l}")) || head.contains(&format!("charset=\"{l}\"")));
    if says_latin && std::str::from_utf8(body).is_err() {
        body.iter().map(|&b| b as char).collect()
    } else {
        String::from_utf8_lossy(body).into_owned()
    }
}

#[async_trait]
impl Unfurler for WebUnfurler {
    async fn unfurl(&self, url: &str) -> Result<Option<Fetched>, String> {
        let (this, url) = (self.clone(), url.to_string());
        chuck_core::blocking::run(move || this.unfurl_blocking(&url)).await.map_err(|e| e.to_string())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    /// A tiny web server: each path answers with (status, content type, body).
    fn site(pages: Vec<(&'static str, u16, &'static str, Vec<u8>)>) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut s = s.unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, ct, body) = pages.iter().find(|p| p.0 == path).map(|p| (p.1, p.2, p.3.clone())).unwrap_or((404, "text/plain", b"no".to_vec()));
                let loc = if status == 302 { format!("Location: {}\r\n", String::from_utf8_lossy(&body)) } else { String::new() };
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Type: {ct}\r\n{loc}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(&body);
            }
        });
        base
    }

    fn png() -> Vec<u8> {
        // 1x1 PNG
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1F, 0x15, 0xC4, 0x89, 0, 0, 0, 13, 0x49, 0x44,
            0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0, 5, 0, 1, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0, 0, 0, 0, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    #[test]
    fn a_page_with_open_graph_tags_and_a_relative_image() {
        let page = br#"<html><head><meta property="og:title" content="Hello"><meta property="og:description" content="World"><meta property="og:image" content="/card.png"></head></html>"#.to_vec();
        let base = site(vec![("/post", 200, "text/html; charset=utf-8", page), ("/card.png", 200, "image/png", png())]);
        let f = WebUnfurler::allowing_local().unfurl_blocking(&format!("{base}/post")).unwrap().unwrap();
        assert_eq!((f.title.as_deref(), f.description.as_deref()), (Some("Hello"), Some("World")));
        assert_eq!(f.site.as_deref(), Some("127.0.0.1"), "the host when the page has no site name");
        assert_eq!(f.image, Some(png()));
    }

    #[test]
    fn redirects_are_followed_and_images_previewed_directly() {
        let page = b"<title>Moved here</title>".to_vec();
        let base = site(vec![("/old", 302, "text/plain", b"/new".to_vec()), ("/new", 200, "text/html", page), ("/pic.png", 200, "image/png", png())]);
        let u = WebUnfurler::allowing_local();
        assert_eq!(u.unfurl_blocking(&format!("{base}/old")).unwrap().unwrap().title.as_deref(), Some("Moved here"));
        let pic = u.unfurl_blocking(&format!("{base}/pic.png")).unwrap().unwrap();
        assert_eq!((pic.title.as_deref(), pic.image), (Some("pic.png"), Some(png())));
    }

    #[test]
    fn nothing_to_show_errors_and_other_content() {
        let base = site(vec![
            ("/empty", 200, "text/html", b"<html><body>hi</body></html>".to_vec()),
            ("/pdf", 200, "application/pdf", b"%PDF-1.4".to_vec()),
            ("/broken-img", 200, "text/html", br#"<meta property="og:title" content="t"><meta property="og:image" content="/nope.png">"#.to_vec()),
        ]);
        let u = WebUnfurler::allowing_local();
        assert_eq!(u.unfurl_blocking(&format!("{base}/empty")).unwrap(), None);
        assert_eq!(u.unfurl_blocking(&format!("{base}/pdf")).unwrap(), None, "only pages and pictures are read");
        let f = u.unfurl_blocking(&format!("{base}/broken-img")).unwrap().unwrap();
        assert_eq!((f.title.as_deref(), f.image), (Some("t"), None), "a missing picture just leaves it out");
        assert!(u.unfurl_blocking(&format!("{base}/missing")).unwrap_err().contains("404"));
    }

    #[test]
    fn the_real_fetcher_refuses_this_machine_and_private_networks() {
        let base = site(vec![("/x", 200, "text/html", b"<title>secret</title>".to_vec())]);
        let u = WebUnfurler::new();
        assert!(u.unfurl_blocking(&format!("{base}/x")).is_err(), "localhost on another port");
        for url in ["http://127.0.0.1/", "http://10.0.0.1/", "http://169.254.169.254/latest/meta-data/", "http://[::1]/", "http://localhost/"] {
            let e = u.unfurl_blocking(url).unwrap_err();
            assert!(e.contains("public") || e.contains("port") || e.contains("refused") || e.contains("Permission"), "{url}: {e}");
        }
    }

    #[test]
    fn latin1_pages_are_read() {
        let mut page = b"<head><meta charset=\"iso-8859-1\"><title>Caf".to_vec();
        page.push(0xE9);
        page.extend_from_slice(b"</title></head>");
        assert_eq!(html::parse(&decode(&page, "text/html")).title.as_deref(), Some("Café"));
    }
}
