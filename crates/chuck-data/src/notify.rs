//! Telling people about reminders when they do not have the page open.
//!
//! Two traits keep this open to new ways of delivering:
//!
//! * `Channel` is one way of reaching someone (browser push today; email or a chat app later). It knows how to send one
//!   `Message` to one `Target`, and nothing about cards, accounts or timing.
//! * `NotifyRecords` is what a database stores for it: each person's targets, which reminders are due, and a few server
//!   settings (such as the push signing key).
//!
//! A target is channel-specific data kept as text, so adding a channel needs no new table: `key` says which device or
//! address it is, `data` holds whatever the channel needs to reach it (for browser push, the encryption keys).

use crate::store::Result;
use async_trait::async_trait;

/// Somewhere to send a person's notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Which `Channel` delivers to it, e.g. "webpush".
    pub channel: String,
    /// Identifies the target within its channel and owner (for browser push, the subscription URL).
    pub key: String,
    /// Whatever the channel needs to deliver, as JSON text. Opaque to the store.
    pub data: String,
    /// IANA time zone name of the person at the time they set this up; repeating reminders advance in this zone.
    pub tz: String,
}

/// What to tell someone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// The card's id, so a device can replace an earlier notification about the same card.
    pub id: String,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryError {
    /// The target no longer exists (the user revoked it, or the device was removed). It should be forgotten.
    Gone,
    /// A temporary problem (service busy, network down). Trying again later may work.
    Retry(String),
    /// Refused for a reason that trying again will not change.
    Failed(String),
}

/// One way of reaching someone. Async, so a channel that talks to an async client needs no adapter; one that has only a
/// blocking client can use `chuck_core::blocking::run`.
#[async_trait]
pub trait Channel: Send + Sync + 'static {
    /// The name stored in `Target::channel`.
    fn name(&self) -> &'static str;
    async fn deliver(&self, target: &Target, message: &Message) -> std::result::Result<(), DeliveryError>;
}

/// A reminder that has come due for someone who has at least one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueReminder {
    pub owner: String,
    pub id: String,
    pub body: String,
    pub remind_at: i64,
    pub repeat: Option<String>,
}

#[async_trait]
pub trait NotifyRecords: Send + Sync + 'static {
    /// Adds a target, or replaces the one with the same owner, channel and key.
    async fn put_target(&self, owner: &str, target: &Target) -> Result<()>;
    /// All of the owner's targets, oldest first.
    async fn targets(&self, owner: &str) -> Result<Vec<Target>>;
    /// Removes one target. False if there was none.
    async fn delete_target(&self, owner: &str, channel: &str, key: &str) -> Result<bool>;
    /// Reminders with `remind_at <= now` that are not done, for owners who have at least one target, soonest first.
    async fn due_reminders(&self, now: i64, limit: usize) -> Result<Vec<DueReminder>>;
    /// Moves a due reminder on: sets its time to `remind_at` and marks it done if `done`. Only if the card still has
    /// `expect_remind_at` and is not done, so two dispatchers (or a dispatcher and an open page) cannot both handle one
    /// reminder. False means someone else already did.
    async fn advance_reminder(&self, owner: &str, id: &str, expect_remind_at: i64, remind_at: i64, done: bool, now: i64) -> Result<bool>;
    /// The server setting `key`, creating it with `init()` first if it does not exist. Two callers racing get the same value.
    async fn setting_or_init(&self, key: &str, init: &dyn Fn() -> String) -> Result<String>;
}
