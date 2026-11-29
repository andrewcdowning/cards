//! The data-plane behaviour for cards, tags, rules and attachments, written once over `NoteRecords`.
//!
//! Everything a user can observe about these operations is decided here (or in `domain`): what an update means, which
//! errors are the client's fault, how cards are ordered and placed, what a search matches. Backends only store records.

use chuck_core::domain::card::{card_kind, open_items, tags_for};
use chuck_core::domain::{id as idshape, input};
use chuck_core::domain::order;
use chuck_core::domain::schedule::{self, ScheduleInput};
use chuck_core::domain::search;
use crate::ids;
use crate::blob::BlobRef;
use crate::cursor::After;
use crate::records::{NoteRecord, NoteRecords, RecordQuery, RecordTx};
use crate::store::*;
use crate::tagmodel::HasTagModel;
use async_trait::async_trait;
use std::time::{SystemTime, UNIX_EPOCH};

/// Most auto-tag rules one user may have.
pub const MAX_RULES: usize = 200;
/// Most cards one page may hold, and the default page size.
pub const MAX_PAGE: u32 = 200;
pub const DEFAULT_PAGE: u32 = 50;

pub fn system_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub struct NoteService<'a, R: NoteRecords> {
    records: &'a R,
    now: fn() -> i64,
}

/// An id that cannot be one of ours names nothing, so asking for it is the same as asking for a card that is not there.
fn known(id: &str) -> Result<()> {
    if idshape::is_valid(id) {
        Ok(())
    } else {
        Err(StoreError::NotFound)
    }
}

fn schedule_input(i: &NoteInput) -> ScheduleInput<'_> {
    ScheduleInput { remind_at: i.remind_at, repeat: i.repeat.as_deref(), reminder_done: i.reminder_done, due_at: i.due_at }
}

fn move_error(e: order::MoveError) -> StoreError {
    StoreError::Invalid(e.message().into())
}

fn to_note(r: NoteRecord) -> Note {
    Note {
        id: r.id,
        kind: card_kind(&r.body, r.schedule.remind_at, !r.attachments.is_empty()),
        body: r.body,
        tags: r.tags,
        created_at: r.created_at,
        updated_at: r.updated_at,
        remind_at: r.schedule.remind_at,
        repeat: r.schedule.repeat,
        reminder_done: r.schedule.reminder_done,
        due_at: r.schedule.due_at,
        attachments: r.attachments.iter().map(|a| a.public()).collect(),
    }
}

async fn rule_pairs(tx: &mut dyn RecordTx, owner: &str) -> Result<Vec<(String, String)>> {
    Ok(tx.rules(owner).await?.into_iter().map(|r| (r.pattern, r.tag)).collect())
}

async fn new_position(tx: &mut dyn RecordTx, owner: &str, open_todo: bool, due: Option<i64>) -> Result<String> {
    let slots: Vec<_> = tx.slots(owner).await?.into_iter().map(|(_, s)| s).collect();
    Ok(order::place_new(&slots, open_todo, due))
}

impl<'a, R: NoteRecords> NoteService<'a, R> {
    pub fn new(records: &'a R) -> Self {
        Self { records, now: system_now }
    }

    /// For tests: a service with its own clock.
    pub fn with_clock(records: &'a R, now: fn() -> i64) -> Self {
        Self { records, now }
    }

    pub async fn create(&self, owner: &str, input: &NoteInput) -> Result<Note> {
        let t = (self.now)();
        let mut tx = self.records.begin().await?;
        let body = input.body.as_str();
        let sch = schedule::for_new(&schedule_input(input));
        let open = open_items(body);
        let position = new_position(&mut *tx, owner, open > 0, sch.due_at).await?;
        let tags = tags_for(&rule_pairs(&mut *tx, owner).await?, body);
        let id = ids::new_id();
        let rec = NoteRecord { id: id.clone(), body: body.to_string(), created_at: t, updated_at: t, schedule: sch, open_todos: open, position, tags, attachments: vec![] };
        tx.insert_note(owner, &rec).await?;
        let note = tx.get_note(owner, &id).await?.map(to_note).ok_or(StoreError::NotFound)?;
        tx.commit().await?;
        Ok(note)
    }

    pub async fn update(&self, owner: &str, id: &str, input: &NoteInput) -> Result<Note> {
        known(id)?;
        let t = (self.now)();
        let mut tx = self.records.begin().await?;
        let cur = tx.get_note(owner, id).await?.ok_or(StoreError::NotFound)?;
        let body = input.body.as_str();
        let rec = NoteRecord {
            body: body.to_string(),
            updated_at: t,
            schedule: schedule::merged(&cur.schedule, &schedule_input(input)),
            open_todos: open_items(body),
            tags: tags_for(&rule_pairs(&mut *tx, owner).await?, body),
            ..cur
        };
        tx.update_note(owner, &rec).await?;
        let note = tx.get_note(owner, id).await?.map(to_note).ok_or(StoreError::NotFound)?;
        tx.commit().await?;
        Ok(note)
    }

    pub async fn delete(&self, owner: &str, id: &str) -> Result<()> {
        known(id)?;
        let mut tx = self.records.begin().await?;
        if !tx.delete_note(owner, id).await? {
            return Err(StoreError::NotFound);
        }
        tx.commit().await
    }

    pub async fn list(&self, owner: &str, q: &NoteQuery) -> Result<Vec<Note>> {
        Ok(self.list_page(owner, q).await?.notes)
    }

    /// One page plus the cursor for the next. Asks the backend for one extra card to know whether more exist.
    pub async fn list_page(&self, owner: &str, q: &NoteQuery) -> Result<NotePage> {
        let reminders_only = q.reminders.unwrap_or(false);
        let after = match q.after.as_deref().filter(|c| !c.is_empty()) {
            None => None,
            Some(c) => {
                let a = After::decode(c)?;
                if matches!(a, After::Reminder { .. }) != reminders_only {
                    return Err(StoreError::Invalid("cursor is from a different list".into()));
                }
                Some(a)
            }
        };
        let limit = q.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE) as usize;
        let rq = RecordQuery {
            terms: q.q.as_deref().map(search::terms).unwrap_or_default(),
            tag: q.tag.as_deref().filter(|t| !t.is_empty()).map(|t| t.trim_start_matches('#').to_lowercase()),
            from: q.from,
            to: q.to,
            reminders_only,
            limit: Some(limit + 1),
            offset: if after.is_some() { 0 } else { q.offset.unwrap_or(0) as usize },
            after,
        };
        let mut recs = self.records.begin().await?.query_notes(owner, &rq).await?;
        let more = recs.len() > limit;
        recs.truncate(limit);
        let next = match (more, recs.last()) {
            (true, Some(last)) => Some(
                if reminders_only {
                    After::Reminder { at: last.schedule.remind_at.unwrap_or(0), id: last.id.clone() }
                } else {
                    After::Display { pinned: last.open_todos > 0, position: last.position.clone(), id: last.id.clone() }
                }
                .encode(),
            ),
            _ => None,
        };
        let notes: Vec<Note> = recs.into_iter().map(to_note).collect();
        Ok(NotePage { notes, next })
    }

    pub async fn get(&self, owner: &str, id: &str) -> Result<Note> {
        known(id)?;
        self.records.begin().await?.get_note(owner, id).await?.map(to_note).ok_or(StoreError::NotFound)
    }

    pub async fn tags(&self, owner: &str) -> Result<Vec<TagCount>> {
        self.records.begin().await?.tag_counts(owner).await
    }

    pub async fn move_note(&self, owner: &str, id: &str, prev: Option<&str>, next: Option<&str>) -> Result<Note> {
        known(id)?;
        for neighbour in [prev, next].into_iter().flatten() {
            known(neighbour)?;
        }
        let mut tx = self.records.begin().await?;
        // Ownership first: someone else's card is NotFound whatever else is wrong with the request.
        let me = tx.slot(owner, id).await?.ok_or(StoreError::NotFound)?;
        order::check_request(id, prev, next).map_err(move_error)?;
        let above = match prev {
            Some(n) => Some(tx.slot(owner, n).await?.map(|s| (s.pos, s.pinned)).ok_or(StoreError::NotFound)?),
            None => None,
        };
        let below = match next {
            Some(n) => Some(tx.slot(owner, n).await?.map(|s| (s.pos, s.pinned)).ok_or(StoreError::NotFound)?),
            None => None,
        };
        order::check_neighbours(me.pinned, above.as_ref().map(|(p, g)| (p.as_str(), *g)), below.as_ref().map(|(p, g)| (p.as_str(), *g))).map_err(move_error)?;
        let pos = order::key_between(below.as_ref().map(|x| x.0.as_str()), above.as_ref().map(|x| x.0.as_str()));
        tx.set_position(owner, id, &pos).await?;
        let note = tx.get_note(owner, id).await?.map(to_note).ok_or(StoreError::NotFound)?;
        tx.commit().await?;
        Ok(note)
    }

    pub async fn rules(&self, owner: &str) -> Result<Vec<Rule>> {
        self.records.begin().await?.rules(owner).await
    }

    pub async fn add_rule(&self, owner: &str, pattern: &str, tag: &str) -> Result<Rule> {
        let t = (self.now)();
        let mut tx = self.records.begin().await?;
        if tx.rules(owner).await?.len() >= MAX_RULES {
            return Err(StoreError::Invalid("too many rules".into()));
        }
        let rule = tx.insert_rule(owner, &ids::new_id(), pattern, tag, t).await?;
        tx.commit().await?;
        Ok(rule)
    }

    pub async fn delete_rule(&self, owner: &str, id: &str) -> Result<()> {
        known(id)?;
        let mut tx = self.records.begin().await?;
        if !tx.delete_rule(owner, id).await? {
            return Err(StoreError::NotFound);
        }
        tx.commit().await
    }

    /// Re-tags every card with the current rules. Returns how many cards changed.
    pub async fn apply_rules(&self, owner: &str) -> Result<usize> {
        let mut tx = self.records.begin().await?;
        let rules = rule_pairs(&mut *tx, owner).await?;
        let all = tx.query_notes(owner, &RecordQuery::default()).await?;
        let mut changed = 0;
        for n in all {
            let mut after = tags_for(&rules, &n.body);
            after.sort();
            let mut before = n.tags.clone();
            before.sort();
            if before != after {
                tx.set_tags(owner, &n.id, &after).await?;
                changed += 1;
            }
        }
        tx.commit().await?;
        Ok(changed)
    }

    pub async fn add_attachment(&self, owner: &str, note_id: &str, a: &NewAttachment) -> Result<Attachment> {
        known(note_id)?;
        let t = (self.now)();
        let mut tx = self.records.begin().await?;
        tx.slot(owner, note_id).await?.ok_or(StoreError::NotFound)?;
        if !input::has_room_for_attachment(tx.count_attachments(owner, note_id).await?) {
            return Err(StoreError::Invalid("too many attachments on this card".into()));
        }
        let att = tx.insert_attachment(owner, &ids::new_id(), note_id, a, t).await?;
        tx.touch_note(owner, note_id, t).await?;
        tx.commit().await?;
        Ok(att.public())
    }

    pub async fn attachment(&self, owner: &str, id: &str) -> Result<Attachment> {
        known(id)?;
        self.records.begin().await?.get_attachment(owner, id).await?.map(|a| a.public()).ok_or(StoreError::NotFound)
    }

    pub async fn attachment_files(&self, owner: &str, id: &str) -> Result<AttachmentFiles> {
        known(id)?;
        let a = self.records.begin().await?.get_attachment(owner, id).await?.ok_or(StoreError::NotFound)?;
        Ok(AttachmentFiles { file: a.file, preview: a.preview })
    }

    pub async fn set_attachment_thumb(&self, owner: &str, id: &str, preview: &BlobRef) -> Result<()> {
        known(id)?;
        let mut tx = self.records.begin().await?;
        tx.set_thumb(owner, id, preview).await?;
        tx.commit().await
    }

    pub async fn delete_attachment(&self, owner: &str, id: &str) -> Result<Attachment> {
        known(id)?;
        let mut tx = self.records.begin().await?;
        let a = tx.delete_attachment(owner, id).await?.map(|a| a.public()).ok_or(StoreError::NotFound)?;
        tx.commit().await?;
        Ok(a)
    }
}

/// A store that keeps its cards in a `NoteRecords` backend (possibly itself).
pub trait HasRecords {
    type R: NoteRecords;
    fn records(&self) -> &Self::R;
}

/// Anything that has card records and a tag model is a `NoteStore`: every method hands over to the services, which hold all
/// the rules. A backend implements `HasRecords`, `HasTagModel` and the other record traits, and gets this for free.
#[async_trait]
impl<T: HasRecords + HasTagModel + Send + Sync + 'static> NoteStore for T {
    async fn create(&self, owner: &str, input: &NoteInput) -> Result<Note> {
        NoteService::new(self.records()).create(owner, input).await
    }
    async fn update(&self, owner: &str, id: &str, input: &NoteInput) -> Result<Note> {
        NoteService::new(self.records()).update(owner, id, input).await
    }
    async fn delete(&self, owner: &str, id: &str) -> Result<()> {
        NoteService::new(self.records()).delete(owner, id).await
    }
    async fn list(&self, owner: &str, q: &NoteQuery) -> Result<Vec<Note>> {
        NoteService::new(self.records()).list(owner, q).await
    }
    async fn list_page(&self, owner: &str, q: &NoteQuery) -> Result<NotePage> {
        NoteService::new(self.records()).list_page(owner, q).await
    }
    async fn tags(&self, owner: &str) -> Result<Vec<TagCount>> {
        NoteService::new(self.records()).tags(owner).await
    }
    async fn get(&self, owner: &str, id: &str) -> Result<Note> {
        NoteService::new(self.records()).get(owner, id).await
    }
    async fn move_note(&self, owner: &str, id: &str, prev: Option<&str>, next: Option<&str>) -> Result<Note> {
        NoteService::new(self.records()).move_note(owner, id, prev, next).await
    }
    async fn rules(&self, owner: &str) -> Result<Vec<Rule>> {
        NoteService::new(self.records()).rules(owner).await
    }
    async fn add_rule(&self, owner: &str, pattern: &str, tag: &str) -> Result<Rule> {
        NoteService::new(self.records()).add_rule(owner, pattern, tag).await
    }
    async fn delete_rule(&self, owner: &str, id: &str) -> Result<()> {
        NoteService::new(self.records()).delete_rule(owner, id).await
    }
    async fn apply_rules(&self, owner: &str) -> Result<usize> {
        NoteService::new(self.records()).apply_rules(owner).await
    }
    async fn add_attachment(&self, owner: &str, note_id: &str, a: &NewAttachment) -> Result<Attachment> {
        NoteService::new(self.records()).add_attachment(owner, note_id, a).await
    }
    async fn attachment(&self, owner: &str, id: &str) -> Result<Attachment> {
        NoteService::new(self.records()).attachment(owner, id).await
    }
    async fn attachment_files(&self, owner: &str, id: &str) -> Result<AttachmentFiles> {
        NoteService::new(self.records()).attachment_files(owner, id).await
    }
    async fn set_attachment_thumb(&self, owner: &str, id: &str, preview: &BlobRef) -> Result<()> {
        NoteService::new(self.records()).set_attachment_thumb(owner, id, preview).await
    }
    async fn delete_attachment(&self, owner: &str, id: &str) -> Result<Attachment> {
        NoteService::new(self.records()).delete_attachment(owner, id).await
    }
    async fn suggest_tags(&self, owner: &str, text: &str) -> Result<SuggestionSet> {
        self.tag_model().suggest(owner, text).await
    }
    async fn record_suggestion_feedback(&self, owner: &str, tag: &str, accepted: bool, confidence: f64) -> Result<()> {
        self.tag_model().record_feedback(owner, tag, accepted, confidence).await
    }
    async fn feedback_events(&self, owner: &str) -> Result<Vec<FeedbackEvent>> {
        self.tag_model().feedback_events(owner).await
    }
}
