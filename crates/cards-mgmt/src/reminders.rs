//! Sends reminders to people who do not have the page open.
//!
//! One `tick` finds reminders that have come due for owners who set up at least one notification target, delivers each
//! through the owner's targets, and moves the reminder on: a repeating one to its next time (in the owner's own time zone,
//! so "8am" stays 8am across a clock change), a one-off to done. Owners with no target are left alone; the open page
//! handles those, as before.
//!
//! Run one dispatcher per database. A reminder is delivered first and moved on after, so a crash in between sends it twice
//! rather than never; the move itself is a compare-and-set, so an open page and the dispatcher cannot both move it.

use cards_core::domain::recurrence;
use cards_data::notify::{Channel, DeliveryError, DueReminder, Message, NotifyRecords};
use cards_data::store::Result;
use std::sync::Arc;

/// How many reminders one tick handles.
pub const BATCH: usize = 100;
/// A reminder that could not be delivered is tried again on every tick for this long, then moved on without a delivery
/// so a broken target cannot hold the same reminder forever.
pub const RETRY_SECS: i64 = 3600;
/// The longest a notification's text runs, as in the page's own alert.
const BODY_CHARS: usize = 140;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TickReport {
    /// Reminders that were due for someone with a target.
    pub due: usize,
    /// Messages handed to a channel and accepted.
    pub delivered: usize,
    /// Reminders moved on (to their next time, or done).
    pub moved_on: usize,
    /// Reminders left due for the next tick (a target had a temporary problem) or for the open page (no usable target).
    pub left: usize,
    /// Targets forgotten because the other end said they are gone.
    pub targets_removed: usize,
}

pub struct ReminderDispatcher {
    records: Arc<dyn NotifyRecords>,
    channels: Vec<Arc<dyn Channel>>,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl ReminderDispatcher {
    pub fn new(records: Arc<dyn NotifyRecords>, channels: Vec<Arc<dyn Channel>>) -> Self {
        Self { records, channels, now: Box::new(cards_data::service::system_now) }
    }

    pub fn with_clock(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.now = Box::new(now);
        self
    }

    pub async fn tick(&self) -> Result<TickReport> {
        let now = (self.now)();
        let due = self.records.due_reminders(now, BATCH).await?;
        let mut report = TickReport { due: due.len(), ..Default::default() };
        for d in due {
            self.handle(&d, now, &mut report).await?;
        }
        Ok(report)
    }

    async fn handle(&self, d: &DueReminder, now: i64, report: &mut TickReport) -> Result<()> {
        let targets = self.records.targets(&d.owner).await?;
        let message = Message { id: d.id.clone(), title: "Reminder".into(), body: d.body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(BODY_CHARS).collect() };
        let (mut delivered, mut tried_and_failed) = (0, 0);
        for t in &targets {
            let Some(ch) = self.channels.iter().find(|c| c.name() == t.channel) else { continue };
            match ch.deliver(t, &message).await {
                Ok(()) => {
                    delivered += 1;
                    report.delivered += 1;
                }
                Err(DeliveryError::Gone) => {
                    if self.records.delete_target(&d.owner, &t.channel, &t.key).await? {
                        report.targets_removed += 1;
                    }
                }
                Err(DeliveryError::Retry(e)) | Err(DeliveryError::Failed(e)) => {
                    tried_and_failed += 1;
                    eprintln!("reminder delivery to {} failed: {e}", t.channel);
                }
            }
        }
        let give_up = tried_and_failed > 0 && delivered == 0 && now - d.remind_at >= RETRY_SECS;
        if delivered > 0 || give_up {
            let tz = targets.iter().find_map(|t| recurrence::zone(&t.tz)).unwrap_or(recurrence::UTC);
            let (next, done) = match d.repeat.as_deref() {
                Some(rep) => {
                    let n = recurrence::next_occurrence(d.remind_at, rep, now, tz);
                    // an unknown repeat does not move; finish the reminder instead of sending it on every tick
                    if n > now && n != d.remind_at { (n, false) } else { (d.remind_at, true) }
                }
                None => (d.remind_at, true),
            };
            if self.records.advance_reminder(&d.owner, &d.id, d.remind_at, next, done, now).await? {
                report.moved_on += 1;
            }
        } else {
            report.left += 1;
        }
        Ok(())
    }
}
