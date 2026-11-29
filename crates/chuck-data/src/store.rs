//! The data plane's storage interface as the HTTP layer sees it: cards, tags, rules, attachments and tag suggestions.
//! The plain types live in `chuck_core::model` and are re-exported here, so `store::Note` and friends keep working.

use crate::blob::BlobRef;
use async_trait::async_trait;
pub use chuck_core::model::*;
pub use chuck_core::tagging::SuggestionSet;

/// What the data plane records about a new attachment: its details, and where its bytes were stored (by the media service,
/// before the record is made).
#[derive(Clone)]
pub struct NewAttachment {
    pub mime: String,
    pub bytes: i64,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_ms: Option<i64>,
    pub name: Option<String>,
    pub sha256: String,
    pub file: BlobRef,
}

/// Where an attachment's bytes are. Only the media service asks for this.
pub struct AttachmentFiles {
    pub file: BlobRef,
    pub preview: Option<BlobRef>,
}

/// What the HTTP edge and the other planes see of a store. Async, so a network-backed store needs no blocking thread.
/// Not implemented by hand: anything with `HasRecords` and `HasTagModel` gets this (see `service.rs`).
#[async_trait]
pub trait NoteStore: Send + Sync + 'static {
    async fn create(&self, owner: &str, input: &NoteInput) -> Result<Note>;
    async fn update(&self, owner: &str, id: &str, input: &NoteInput) -> Result<Note>;
    async fn delete(&self, owner: &str, id: &str) -> Result<()>;
    async fn list(&self, owner: &str, q: &NoteQuery) -> Result<Vec<Note>>;
    /// One page with the cursor for the next (`q.after`).
    async fn list_page(&self, owner: &str, q: &NoteQuery) -> Result<NotePage>;
    async fn tags(&self, owner: &str) -> Result<Vec<TagCount>>;
    async fn get(&self, owner: &str, id: &str) -> Result<Note>;
    /// Moves a card to sit between two neighbours as the user sees them: `prev` directly above it, `next` directly
    /// below. One of them may be None (top or bottom). Open todo cards stay in their own group above the rest, so
    /// neighbours must be in the card's group.
    async fn move_note(&self, owner: &str, id: &str, prev: Option<&str>, next: Option<&str>) -> Result<Note>;
    /// Tags the user already has that fit `text`, best first, each with a calibrated confidence. Local, no external calls.
    /// The set also says how many tagged notes the model learned from, so an empty result can be explained.
    async fn suggest_tags(&self, owner: &str, text: &str) -> Result<SuggestionSet>;
    /// Logs that a suggestion was accepted or dismissed; this adjusts that tag's future confidence.
    async fn record_suggestion_feedback(&self, owner: &str, tag: &str, accepted: bool, confidence: f64) -> Result<()>;
    async fn rules(&self, owner: &str) -> Result<Vec<Rule>>;
    async fn add_rule(&self, owner: &str, pattern: &str, tag: &str) -> Result<Rule>;
    async fn delete_rule(&self, owner: &str, id: &str) -> Result<()>;
    /// Re-tags every note with the current rules. Returns how many notes changed.
    async fn apply_rules(&self, owner: &str) -> Result<usize>;

    /// Attaches a stored file to one of the owner's notes. NotFound if the note is not theirs.
    async fn add_attachment(&self, owner: &str, note_id: &str, a: &NewAttachment) -> Result<Attachment>;
    /// What clients see of an attachment.
    async fn attachment(&self, owner: &str, id: &str) -> Result<Attachment>;
    /// Where an attachment's bytes are kept. For the media service.
    async fn attachment_files(&self, owner: &str, id: &str) -> Result<AttachmentFiles>;
    /// Sets the preview image. The preview it replaces is no longer used by anything and is left to the sweeper.
    async fn set_attachment_thumb(&self, owner: &str, id: &str, preview: &BlobRef) -> Result<()>;
    /// Removes an attachment and returns it. Its files are left to the sweeper once nothing uses them.
    async fn delete_attachment(&self, owner: &str, id: &str) -> Result<Attachment>;

    /// The owner's accepted and dismissed tag suggestions, oldest first (part of their own data export).
    async fn feedback_events(&self, owner: &str) -> Result<Vec<FeedbackEvent>>;
}
