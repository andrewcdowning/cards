//! Previews of web pages linked from cards, like a chat app's link unfurls: the page's title, description, site name and
//! picture.
//!
//! The first time someone's card shows a link, the server fetches the page (through an `Unfurler`), keeps what it found and
//! the picture (as one of the owner's files), and from then on answers from what it kept. A page that had nothing to show,
//! or could not be reached, is remembered too, and tried again after a day. Previews belong to an owner like everything
//! else: two people linking the same page each get their own copy, and neither can see the other's.

use crate::blob::{sha256_hex, BlobRef, BlobStore};
use crate::store::{Result, StoreError};
use async_trait::async_trait;
use chuck_core::media;

/// A page that could not be previewed is tried again after this long.
pub const RETRY_FAILED_SECS: i64 = 24 * 3600;
/// Longest link that is previewed.
pub const MAX_URL: usize = 2048;
const MAX_TITLE: usize = 300;
const MAX_DESCRIPTION: usize = 600;
const MAX_SITE: usize = 100;

/// What is kept about one linked page for one owner.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkPreview {
    /// Derived from the URL (see `link_id`).
    pub id: String,
    pub url: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub site: Option<String>,
    pub image: Option<BlobRef>,
    pub image_width: Option<i64>,
    pub image_height: Option<i64>,
    /// False when the page had nothing to show or could not be fetched.
    pub ok: bool,
    pub fetched_at: i64,
}

impl LinkPreview {
    /// Changes when the picture changes, for cache-safe picture addresses. None when there is no picture.
    pub fn image_version(&self) -> Option<String> {
        self.image.as_ref().map(|i| sha256_hex(i.key().as_bytes())[..16].to_string())
    }
}

/// What a backend stores for previews. Owner-scoped like every record.
#[async_trait]
pub trait LinkRecords: Send + Sync + 'static {
    async fn get_link(&self, owner: &str, id: &str) -> Result<Option<LinkPreview>>;
    /// Adds the preview, or replaces the one with the same id.
    async fn put_link(&self, owner: &str, p: &LinkPreview) -> Result<()>;
}

/// What a fetch found on a page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fetched {
    pub title: Option<String>,
    pub description: Option<String>,
    pub site: Option<String>,
    /// The page's picture, as downloaded. It is checked (and its metadata removed) before it is kept.
    pub image: Option<Vec<u8>>,
}

/// Fetches a page and reads its preview. `Ok(None)` means the page was reached but has nothing to show; `Err` that it could
/// not be fetched (the text says why). Implementations decide what they may connect to.
#[async_trait]
pub trait Unfurler: Send + Sync + 'static {
    async fn unfurl(&self, url: &str) -> std::result::Result<Option<Fetched>, String>;
}

/// The id of a link: a hash of its normalised URL, so the same link always maps to the same record.
pub fn link_id(url: &str) -> String {
    sha256_hex(url.as_bytes())[..32].to_string()
}

/// The URL as it is previewed, or None if it cannot be: http or https only, no spaces or control characters, at most
/// `MAX_URL` long. The fragment (`#...`) is dropped, since it does not change the page.
pub fn normalize(url: &str) -> Option<String> {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) || url.len() > MAX_URL {
        return None;
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let url = url.split('#').next().unwrap_or(url);
    let host = url.split("://").nth(1)?.split(['/', '?']).next()?;
    if host.is_empty() {
        return None;
    }
    Some(url.to_string())
}

fn clip(s: Option<String>, max: usize) -> Option<String> {
    let s = s?.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty() {
        return None;
    }
    Some(if s.chars().count() > max { s.chars().take(max - 1).collect::<String>() + "…" } else { s })
}

pub struct LinkService<'a> {
    records: &'a dyn LinkRecords,
    blobs: &'a dyn BlobStore,
    unfurler: &'a dyn Unfurler,
    now: fn() -> i64,
}

impl<'a> LinkService<'a> {
    pub fn new(records: &'a dyn LinkRecords, blobs: &'a dyn BlobStore, unfurler: &'a dyn Unfurler) -> Self {
        Self { records, blobs, unfurler, now: crate::service::system_now }
    }

    pub fn with_clock(mut self, now: fn() -> i64) -> Self {
        self.now = now;
        self
    }

    /// The preview of `url` for this owner: the kept one, or a new one fetched now.
    pub async fn preview(&self, owner: &str, url: &str) -> Result<LinkPreview> {
        let url = normalize(url).ok_or_else(|| StoreError::Invalid("not a link that can be previewed".into()))?;
        let id = link_id(&url);
        let now = (self.now)();
        if let Some(p) = self.records.get_link(owner, &id).await? {
            if p.ok || now - p.fetched_at < RETRY_FAILED_SECS {
                return Ok(p);
            }
        }
        let fetched = self.unfurler.unfurl(&url).await;
        let mut p = LinkPreview { id, url, title: None, description: None, site: None, image: None, image_width: None, image_height: None, ok: false, fetched_at: now };
        if let Ok(Some(f)) = fetched {
            p.title = clip(f.title, MAX_TITLE);
            p.description = clip(f.description, MAX_DESCRIPTION);
            p.site = clip(f.site, MAX_SITE);
            // A picture that is not an image we accept, or is broken, is simply left out.
            if let Some(Ok(img)) = f.image.map(|b| media::check_image(&b, media::MAX_IMAGE_BYTES)) {
                let r = BlobRef::for_content(owner, &img.bytes);
                self.blobs.put(r.key(), &img.bytes).await.map_err(|e| StoreError::Other(format!("storing preview picture: {e}")))?;
                p.image = Some(r);
                p.image_width = Some(img.width as i64);
                p.image_height = Some(img.height as i64);
            }
            p.ok = p.title.is_some() || p.description.is_some() || p.image.is_some();
        }
        self.records.put_link(owner, &p).await?;
        Ok(p)
    }

    /// A kept preview's picture, with the preview.
    pub async fn image(&self, owner: &str, id: &str) -> Result<(LinkPreview, Vec<u8>)> {
        let p = self.records.get_link(owner, id).await?.ok_or(StoreError::NotFound)?;
        let r = p.image.clone().ok_or(StoreError::NotFound)?;
        let bytes = self.blobs.get(r.key()).await.map_err(|_| StoreError::NotFound)?;
        Ok((p, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_that_can_be_previewed() {
        assert_eq!(normalize(" https://example.com/a?b=1#top ").as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(normalize("HTTP://Example.com").as_deref(), Some("HTTP://Example.com"));
        for bad in ["ftp://x.com", "javascript:alert(1)", "https://", "https:///path", "https://a b.com", "mailto:a@b.c", "", "https://x.com/a\nb"] {
            assert_eq!(normalize(bad), None, "{bad:?}");
        }
        assert_eq!(normalize(&format!("https://x.com/{}", "a".repeat(MAX_URL))), None);
        assert_eq!(link_id("https://a.com"), link_id("https://a.com"));
        assert_ne!(link_id("https://a.com"), link_id("https://b.com"));
        assert_eq!(link_id("https://a.com").len(), 32);
    }

    #[test]
    fn text_is_tidied_and_cut() {
        assert_eq!(clip(Some("  a\n  b  ".into()), 10).as_deref(), Some("a b"));
        assert_eq!(clip(Some("   ".into()), 10), None);
        assert_eq!(clip(Some("abcdefghijk".into()), 5).as_deref(), Some("abcd…"));
    }
}
