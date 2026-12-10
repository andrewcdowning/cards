//! Tag suggestions as a service over a thin `TagSource`.
//!
//! The learning itself is pure (`tagging::Model`). This module decides when a model is rebuilt and what feeds it, so that
//! no storage backend has to know any of it. A backend only answers a few plain questions: the text of an owner's cards,
//! their rules, their feedback, and a version number that changes when their card text changes.

use cards_core::domain::card::{extract_tags, tags_for};
use crate::store::{FeedbackEvent, Result};
use cards_core::tagging::{feedback_offset, strip_hashtags, Doc, Model, SuggestionSet, MIN_DOCS_TO_CALIBRATE};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// How many users' trained models are kept. The least recently used one is dropped when a new one needs room.
pub const MODEL_CACHE_SIZE: usize = 256;

/// What a storage backend provides for tag suggestions. Every method is scoped to one owner and must not reveal anything
/// about other owners.
#[async_trait]
pub trait TagSource: Send + Sync + 'static {
    /// A number that is different after any change to the text of this owner's cards (a card added, edited or removed)
    /// and unchanged by other owners' changes. It may restart at any value when the process restarts.
    async fn training_version(&self, owner: &str) -> Result<u64>;
    /// The text of all of the owner's cards.
    async fn bodies(&self, owner: &str) -> Result<Vec<String>>;
    /// The owner's auto-tag rules as `(pattern, tag)`, in creation order.
    async fn rule_pairs(&self, owner: &str) -> Result<Vec<(String, String)>>;
    /// Accepted and dismissed counts per tag.
    async fn feedback_counts(&self, owner: &str) -> Result<Vec<FeedbackCount>>;
    async fn record_feedback(&self, owner: &str, tag: &str, accepted: bool, confidence: f64, at: i64) -> Result<()>;
    /// All feedback, oldest first (part of the owner's data export).
    async fn feedback_log(&self, owner: &str) -> Result<Vec<FeedbackEvent>>;
    /// Owners that have cards, with how many each. Used by the command-line tools.
    async fn owners(&self) -> Result<Vec<(String, i64)>>;
}

#[derive(Debug, Clone)]
pub struct FeedbackCount {
    pub tag: String,
    pub accepted: u32,
    pub dismissed: u32,
}

/// Notes that carry at least one tag the user wrote, with the hashtags stripped from the text. Tags added by auto-tag
/// rules are deliberately not labels.
pub async fn training_docs(source: &dyn TagSource, owner: &str) -> Result<Vec<Doc>> {
    Ok(source
        .bodies(owner)
        .await?
        .iter()
        .map(|b| Doc { labels: extract_tags(b), text: strip_hashtags(b) })
        .filter(|d| !d.labels.is_empty())
        .collect())
}

struct Entry {
    version: u64,
    model: Arc<Model>,
    last_used: u64,
}

/// Trained models by owner, each valid for one `training_version`. Bounded, so memory does not grow with the number of
/// users.
pub struct ModelCache {
    entries: Mutex<HashMap<String, Entry>>,
    capacity: usize,
    tick: AtomicU64,
    trained: AtomicU64,
}

impl Default for ModelCache {
    fn default() -> Self {
        Self::new(MODEL_CACHE_SIZE)
    }
}

impl ModelCache {
    pub fn new(capacity: usize) -> Self {
        Self { entries: Mutex::new(HashMap::new()), capacity: capacity.max(1), tick: AtomicU64::new(0), trained: AtomicU64::new(0) }
    }

    /// The cached model if it is for this version.
    fn get(&self, owner: &str, version: u64) -> Option<Arc<Model>> {
        let tick = self.tick.fetch_add(1, Ordering::Relaxed);
        let mut entries = cards_core::sync::lock(&self.entries);
        let e = entries.get_mut(owner).filter(|e| e.version == version)?;
        e.last_used = tick;
        Some(e.model.clone())
    }

    /// Keeps a freshly trained model for this version, making room if the cache is full.
    fn put(&self, owner: &str, version: u64, model: Model) -> Arc<Model> {
        let tick = self.tick.fetch_add(1, Ordering::Relaxed);
        let model = Arc::new(model);
        self.trained.fetch_add(1, Ordering::Relaxed);
        let mut entries = cards_core::sync::lock(&self.entries);
        if !entries.contains_key(owner) && entries.len() >= self.capacity {
            if let Some(oldest) = entries.iter().min_by_key(|(_, e)| e.last_used).map(|(k, _)| k.clone()) {
                entries.remove(&oldest);
            }
        }
        entries.insert(owner.to_string(), Entry { version, model: model.clone(), last_used: tick });
        model
    }

    /// Drops the owner's model (their account was deleted).
    pub fn forget(&self, owner: &str) {
        cards_core::sync::lock(&self.entries).remove(owner);
    }

    /// How many models have been trained since the cache was made. For tests and diagnostics.
    pub fn trained(&self) -> u64 {
        self.trained.load(Ordering::Relaxed)
    }

    pub fn len(&self) -> usize {
        cards_core::sync::lock(&self.entries).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub struct TagModelService<'a> {
    source: &'a dyn TagSource,
    cache: &'a ModelCache,
    now: fn() -> i64,
}

impl<'a> TagModelService<'a> {
    pub fn new(source: &'a dyn TagSource, cache: &'a ModelCache) -> Self {
        Self { source, cache, now: crate::service::system_now }
    }

    /// Tags the owner already uses that fit `text`, best first, with calibrated confidence.
    pub async fn suggest(&self, owner: &str, text: &str) -> Result<SuggestionSet> {
        // Read the version first: if a card changes while we train, the model is stamped with the older version and is
        // rebuilt on the next call, never the other way round.
        let version = self.source.training_version(owner).await?;
        let model = match self.cache.get(owner, version) {
            Some(m) => m,
            None => self.cache.put(owner, version, Model::train(&training_docs(self.source, owner).await?)),
        };
        // Tags already written, or about to be added by a rule, are not suggestions.
        let taken = tags_for(&self.source.rule_pairs(owner).await?, text);
        let offsets: HashMap<String, f64> =
            self.source.feedback_counts(owner).await?.into_iter().map(|f| (f.tag, feedback_offset(f.accepted, f.dismissed))).collect();
        Ok(SuggestionSet {
            suggestions: model.suggest(text, &taken, &offsets),
            tagged_notes: model.docs,
            calibrated: model.calibrated,
            calibrate_at: MIN_DOCS_TO_CALIBRATE,
        })
    }

    /// Logs that a suggestion was accepted or dismissed; this adjusts that tag's future confidence.
    pub async fn record_feedback(&self, owner: &str, tag: &str, accepted: bool, confidence: f64) -> Result<()> {
        self.source.record_feedback(owner, tag, accepted, confidence.clamp(0.0, 1.0), (self.now)()).await
    }

    pub async fn feedback_events(&self, owner: &str) -> Result<Vec<FeedbackEvent>> {
        self.source.feedback_log(owner).await
    }
}

/// A store that can build a `TagModelService` over itself.
pub trait HasTagModel {
    fn tag_model(&self) -> TagModelService<'_>;
}
