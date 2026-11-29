//! A reference `NoteRecords` backend that keeps everything in memory.
//!
//! Its purpose is to prove that the record traits are thin enough for a very different backend: it has no SQL, no search
//! index and no stored order, yet `conformance::run_notes` passes on it, so every behaviour users see comes from
//! `NoteService`. It is also a template for a real backend (a key-value or document store). Not for production: data is
//! lost on exit, and each unit of work copies the whole state to stay atomic.
//!
//! `MemStore` implements all of `NoteStore`, accounts included, so every conformance case runs on it.

use chuck_control::{AccountRecords, OwnerRecords, Usage};
use chuck_core::domain::order::Slot;
use chuck_data::blob::BlobRef;
use chuck_data::cursor::After;
use chuck_data::notify::{DueReminder, NotifyRecords, Target};
use chuck_data::records::{AttachmentRecord, NoteRecord, NoteRecords, RecordQuery, RecordTx};
use chuck_data::service::HasRecords;
use chuck_data::store::*;
use chuck_data::tagmodel::{FeedbackCount, HasTagModel, ModelCache, TagModelService, TagSource};
use std::collections::{BTreeMap, HashMap, HashSet};
use async_trait::async_trait;
use futures_util::lock::{Mutex, OwnedMutexGuard};
use std::sync::Arc;

#[derive(Clone, Default)]
struct State {
    notes: BTreeMap<String, (String, NoteRecord)>,
    /// (owner, position within the card, attachment); the card is `attachment.note_id`
    attachments: BTreeMap<String, (String, i64, AttachmentRecord)>,
    rules: BTreeMap<String, (String, Rule)>,
    versions: HashMap<String, u64>,
    feedback: Vec<(String, FeedbackEvent)>,
    users: BTreeMap<String, User>,
    /// (owner, target, order added)
    targets: Vec<(String, Target, u64)>,
    settings: BTreeMap<String, String>,
    next_target: u64,
}

#[derive(Default)]
pub struct MemRecords {
    state: Arc<Mutex<State>>,
}

impl MemRecords {
    pub fn new() -> Self {
        Self::default()
    }
}

struct MemTx<'a> {
    s: &'a mut State,
    changed: HashSet<String>,
}

fn words(body: &str) -> Vec<String> {
    body.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.to_lowercase()).collect()
}

fn display_order(a: &(String, &NoteRecord), b: &(String, &NoteRecord)) -> std::cmp::Ordering {
    let (pa, pb) = (a.1.open_todos > 0, b.1.open_todos > 0);
    pb.cmp(&pa)
        .then(b.1.position.cmp(&a.1.position))
        .then(b.0.cmp(&a.0))
}

impl MemTx<'_> {
    fn full(&self, id: &str) -> Option<NoteRecord> {
        let (_, rec) = self.s.notes.get(id)?;
        let mut rec = rec.clone();
        let mut atts: Vec<(i64, String, AttachmentRecord)> =
            self.s.attachments.iter().filter(|(_, (_, _, a))| a.note_id == id).map(|(aid, (_, pos, a))| (*pos, aid.clone(), a.clone())).collect();
        atts.sort_by_key(|(pos, aid, _)| (*pos, aid.clone()));
        rec.attachments = atts.into_iter().map(|(_, _, a)| a).collect();
        Some(rec)
    }

    fn mine(&self, owner: &str, id: &str) -> bool {
        self.s.notes.get(id).is_some_and(|(o, _)| o == owner)
    }
}

impl MemTx<'_> {
    fn insert_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        let id = n.id.clone();
        let mut rec = n.clone();
        rec.attachments = vec![];
        rec.tags.sort();
        self.s.notes.insert(id, (owner.to_string(), rec));
        self.changed.insert(owner.to_string());
        Ok(())
    }

    fn get_note(&mut self, owner: &str, id: &str) -> Result<Option<NoteRecord>> {
        Ok(if self.mine(owner, id) { self.full(id) } else { None })
    }

    fn update_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        if !self.mine(owner, &n.id) {
            return Err(StoreError::NotFound);
        }
        let (_, rec) = self.s.notes.get_mut(&n.id).unwrap();
        rec.body = n.body.clone();
        rec.updated_at = n.updated_at;
        rec.schedule = n.schedule.clone();
        rec.open_todos = n.open_todos;
        rec.tags = n.tags.clone();
        rec.tags.sort();
        self.changed.insert(owner.to_string());
        Ok(())
    }

    fn set_tags(&mut self, owner: &str, id: &str, tags: &[String]) -> Result<()> {
        if !self.mine(owner, id) {
            return Err(StoreError::NotFound);
        }
        let (_, rec) = self.s.notes.get_mut(id).unwrap();
        rec.tags = tags.to_vec();
        rec.tags.sort();
        rec.tags.dedup();
        Ok(())
    }

    fn touch_note(&mut self, owner: &str, id: &str, updated_at: i64) -> Result<()> {
        if self.mine(owner, id) {
            self.s.notes.get_mut(id).unwrap().1.updated_at = updated_at;
        }
        Ok(())
    }

    fn delete_note(&mut self, owner: &str, id: &str) -> Result<bool> {
        if !self.mine(owner, id) {
            return Ok(false);
        }
        self.s.notes.remove(id);
        self.s.attachments.retain(|_, (_, _, a)| a.note_id != id);
        self.changed.insert(owner.to_string());
        Ok(true)
    }

    fn query_notes(&mut self, owner: &str, q: &RecordQuery) -> Result<Vec<NoteRecord>> {
        let mut hits: Vec<(String, &NoteRecord)> = self
            .s
            .notes
            .iter()
            .filter(|(_, (o, _))| o == owner)
            .map(|(id, (_, r))| (id.clone(), r))
            .filter(|(_, r)| {
                let w = if q.terms.is_empty() { vec![] } else { words(&r.body) };
                q.terms.iter().all(|t| {
                    let t = t.to_lowercase();
                    w.iter().any(|w| w.starts_with(&t))
                }) && q.tag.as_ref().map_or(true, |t| r.tags.contains(t))
                    && q.from.map_or(true, |f| r.created_at >= f)
                    && q.to.map_or(true, |t| r.created_at <= t)
                    && (!q.reminders_only || (r.schedule.remind_at.is_some() && !r.schedule.reminder_done))
            })
            .collect();
        if q.reminders_only {
            hits.sort_by_key(|(id, r)| (r.schedule.remind_at, id.clone()));
        } else {
            hits.sort_by(display_order);
        }
        if let Some(after) = &q.after {
            hits.retain(|(id, r)| match after {
                After::Reminder { at, id: aid } => (r.schedule.remind_at, id.as_str()) > (Some(*at), aid.as_str()),
                After::Display { pinned, position, id: aid } => (r.open_todos > 0, r.position.as_str(), id.as_str()) < (*pinned, position.as_str(), aid.as_str()),
            });
        }
        let skip = if q.after.is_some() { 0 } else { q.offset };
        let ids: Vec<String> = hits.into_iter().map(|(id, _)| id).skip(skip).take(q.limit.unwrap_or(usize::MAX)).collect();
        Ok(ids.into_iter().filter_map(|id| self.full(&id)).collect())
    }

    fn slot(&mut self, owner: &str, id: &str) -> Result<Option<Slot>> {
        Ok(self.s.notes.get(id).filter(|(o, _)| o == owner).map(|(_, r)| Slot { pos: r.position.clone(), pinned: r.open_todos > 0, due: r.schedule.due_at }))
    }

    fn slots(&mut self, owner: &str) -> Result<Vec<(String, Slot)>> {
        let mut all: Vec<(String, &NoteRecord)> = self.s.notes.iter().filter(|(_, (o, _))| o == owner).map(|(id, (_, r))| (id.clone(), r)).collect();
        all.sort_by(display_order);
        Ok(all.into_iter().map(|(id, r)| (id, Slot { pos: r.position.clone(), pinned: r.open_todos > 0, due: r.schedule.due_at })).collect())
    }

    fn set_position(&mut self, owner: &str, id: &str, position: &str) -> Result<()> {
        if self.mine(owner, id) {
            self.s.notes.get_mut(id).unwrap().1.position = position.to_string();
        }
        Ok(())
    }

    fn tag_counts(&mut self, owner: &str) -> Result<Vec<TagCount>> {
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        for (_, (o, r)) in &self.s.notes {
            if o == owner {
                for t in &r.tags {
                    *counts.entry(t.clone()).or_default() += 1;
                }
            }
        }
        let mut v: Vec<TagCount> = counts.into_iter().map(|(tag, count)| TagCount { tag, count }).collect();
        v.sort_by(|a, b| b.count.cmp(&a.count).then(a.tag.cmp(&b.tag)));
        Ok(v)
    }

    fn rules(&mut self, owner: &str) -> Result<Vec<Rule>> {
        Ok(self.s.rules.values().filter(|(o, _)| o == owner).map(|(_, r)| r.clone()).collect())
    }

    fn insert_rule(&mut self, owner: &str, id: &str, pattern: &str, tag: &str, _created_at: i64) -> Result<Rule> {
        let r = Rule { id: id.to_string(), pattern: pattern.to_string(), tag: tag.to_string() };
        self.s.rules.insert(r.id.clone(), (owner.to_string(), r.clone()));
        Ok(r)
    }

    fn delete_rule(&mut self, owner: &str, id: &str) -> Result<bool> {
        if self.s.rules.get(id).is_some_and(|(o, _)| o == owner) {
            self.s.rules.remove(id);
            return Ok(true);
        }
        Ok(false)
    }

    fn count_attachments(&mut self, owner: &str, note_id: &str) -> Result<i64> {
        Ok(self.s.attachments.values().filter(|(o, _, a)| o == owner && a.note_id == note_id).count() as i64)
    }

    fn insert_attachment(&mut self, owner: &str, id: &str, note_id: &str, a: &NewAttachment, _created_at: i64) -> Result<AttachmentRecord> {
        if !self.mine(owner, note_id) {
            return Err(StoreError::NotFound);
        }
        let pos = self.s.attachments.values().filter(|(_, _, a)| a.note_id == note_id).map(|(_, pos, _)| *pos + 1).max().unwrap_or(0);
        let att = AttachmentRecord {
            id: id.to_string(),
            note_id: note_id.to_string(),
            mime: a.mime.clone(),
            bytes: a.bytes,
            width: a.width,
            height: a.height,
            duration_ms: a.duration_ms,
            name: a.name.clone(),
            sha256: a.sha256.clone(),
            file: a.file.clone(),
            preview: None,
        };
        self.s.attachments.insert(id.to_string(), (owner.to_string(), pos, att.clone()));
        Ok(att)
    }

    fn get_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        Ok(self.s.attachments.get(id).filter(|(o, _, _)| o == owner).map(|(_, _, a)| a.clone()))
    }

    fn set_thumb(&mut self, owner: &str, id: &str, preview: &BlobRef) -> Result<()> {
        match self.s.attachments.get_mut(id) {
            Some((o, _, a)) if o == owner => {
                a.preview = Some(preview.clone());
                Ok(())
            }
            _ => Err(StoreError::NotFound),
        }
    }

    fn delete_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        if self.s.attachments.get(id).is_some_and(|(o, _, _)| o == owner) {
            return Ok(self.s.attachments.remove(id).map(|(_, _, a)| a));
        }
        Ok(None)
    }
}

#[async_trait]
impl NoteRecords for MemRecords {
    async fn begin(&self) -> Result<Box<dyn RecordTx>> {
        let guard = self.state.clone().lock_owned().await;
        let work = guard.clone();
        Ok(Box::new(MemTxHandle { guard, work, changed: HashSet::new() }))
    }
}

/// An open unit of work: the lock on the shared state (so units of work run one at a time), and a working copy that
/// replaces the state on commit.
struct MemTxHandle {
    guard: OwnedMutexGuard<State>,
    work: State,
    changed: HashSet<String>,
}

#[async_trait]
impl RecordTx for MemTxHandle {
    async fn insert_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.insert_note(owner, n);
        self.changed = t.changed;
        r
    }

    async fn get_note(&mut self, owner: &str, id: &str) -> Result<Option<NoteRecord>> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.get_note(owner, id);
        self.changed = t.changed;
        r
    }

    async fn update_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.update_note(owner, n);
        self.changed = t.changed;
        r
    }

    async fn set_tags(&mut self, owner: &str, id: &str, tags: &[String]) -> Result<()> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.set_tags(owner, id, tags);
        self.changed = t.changed;
        r
    }

    async fn touch_note(&mut self, owner: &str, id: &str, updated_at: i64) -> Result<()> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.touch_note(owner, id, updated_at);
        self.changed = t.changed;
        r
    }

    async fn delete_note(&mut self, owner: &str, id: &str) -> Result<bool> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.delete_note(owner, id);
        self.changed = t.changed;
        r
    }

    async fn query_notes(&mut self, owner: &str, q: &RecordQuery) -> Result<Vec<NoteRecord>> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.query_notes(owner, q);
        self.changed = t.changed;
        r
    }

    async fn slot(&mut self, owner: &str, id: &str) -> Result<Option<Slot>> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.slot(owner, id);
        self.changed = t.changed;
        r
    }

    async fn slots(&mut self, owner: &str) -> Result<Vec<(String, Slot)>> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.slots(owner);
        self.changed = t.changed;
        r
    }

    async fn set_position(&mut self, owner: &str, id: &str, position: &str) -> Result<()> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.set_position(owner, id, position);
        self.changed = t.changed;
        r
    }

    async fn tag_counts(&mut self, owner: &str) -> Result<Vec<TagCount>> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.tag_counts(owner);
        self.changed = t.changed;
        r
    }

    async fn rules(&mut self, owner: &str) -> Result<Vec<Rule>> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.rules(owner);
        self.changed = t.changed;
        r
    }

    async fn insert_rule(&mut self, owner: &str, id: &str, pattern: &str, tag: &str, created_at: i64) -> Result<Rule> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.insert_rule(owner, id, pattern, tag, created_at);
        self.changed = t.changed;
        r
    }

    async fn delete_rule(&mut self, owner: &str, id: &str) -> Result<bool> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.delete_rule(owner, id);
        self.changed = t.changed;
        r
    }

    async fn count_attachments(&mut self, owner: &str, note_id: &str) -> Result<i64> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.count_attachments(owner, note_id);
        self.changed = t.changed;
        r
    }

    async fn insert_attachment(&mut self, owner: &str, id: &str, note_id: &str, a: &NewAttachment, created_at: i64) -> Result<AttachmentRecord> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.insert_attachment(owner, id, note_id, a, created_at);
        self.changed = t.changed;
        r
    }

    async fn get_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.get_attachment(owner, id);
        self.changed = t.changed;
        r
    }

    async fn set_thumb(&mut self, owner: &str, id: &str, preview: &BlobRef) -> Result<()> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.set_thumb(owner, id, preview);
        self.changed = t.changed;
        r
    }

    async fn delete_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        let mut t = MemTx { s: &mut self.work, changed: std::mem::take(&mut self.changed) };
        let r = t.delete_attachment(owner, id);
        self.changed = t.changed;
        r
    }

    async fn commit(self: Box<Self>) -> Result<()> {
        let mut this = *self;
        for owner in std::mem::take(&mut this.changed) {
            *this.work.versions.entry(owner).or_insert(0) += 1;
        }
        *this.guard = this.work;
        Ok(())
    }
}

#[async_trait]
impl TagSource for MemRecords {
    async fn training_version(&self, owner: &str) -> Result<u64> {
        Ok(self.state.lock().await.versions.get(owner).copied().unwrap_or(0))
    }

    async fn bodies(&self, owner: &str) -> Result<Vec<String>> {
        Ok(self.state.lock().await.notes.values().filter(|(o, _)| o == owner).map(|(_, r)| r.body.clone()).collect())
    }

    async fn rule_pairs(&self, owner: &str) -> Result<Vec<(String, String)>> {
        Ok(self.state.lock().await.rules.values().filter(|(o, _)| o == owner).map(|(_, r)| (r.pattern.clone(), r.tag.clone())).collect())
    }

    async fn feedback_counts(&self, owner: &str) -> Result<Vec<FeedbackCount>> {
        let mut by_tag: BTreeMap<String, (u32, u32)> = BTreeMap::new();
        for (o, e) in &self.state.lock().await.feedback {
            if o == owner {
                let c = by_tag.entry(e.tag.clone()).or_default();
                if e.action == "accepted" {
                    c.0 += 1;
                } else {
                    c.1 += 1;
                }
            }
        }
        Ok(by_tag.into_iter().map(|(tag, (accepted, dismissed))| FeedbackCount { tag, accepted, dismissed }).collect())
    }

    async fn record_feedback(&self, owner: &str, tag: &str, accepted: bool, confidence: f64, at: i64) -> Result<()> {
        let action = if accepted { "accepted" } else { "dismissed" }.to_string();
        self.state.lock().await.feedback.push((owner.to_string(), FeedbackEvent { tag: tag.to_string(), action, confidence, created_at: at }));
        Ok(())
    }

    async fn feedback_log(&self, owner: &str) -> Result<Vec<FeedbackEvent>> {
        Ok(self.state.lock().await.feedback.iter().filter(|(o, _)| o == owner).map(|(_, e)| e.clone()).collect())
    }

    async fn owners(&self) -> Result<Vec<(String, i64)>> {
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        for (o, _) in self.state.lock().await.notes.values() {
            *counts.entry(o.clone()).or_default() += 1;
        }
        Ok(counts.into_iter().collect())
    }
}

/// The notes part of `NoteStore` over `MemRecords`.
#[derive(Default)]
pub struct MemStore {
    records: MemRecords,
    models: ModelCache,
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl AccountRecords for MemRecords {
    async fn account(&self, id: &str) -> Result<Option<User>> {
        Ok(self.state.lock().await.users.get(id).cloned())
    }

    async fn insert_account_if_absent(&self, u: &User) -> Result<bool> {
        let mut st = self.state.lock().await;
        if st.users.contains_key(&u.id) {
            return Ok(false);
        }
        st.users.insert(u.id.clone(), u.clone());
        Ok(true)
    }

    async fn update_account_profile(&self, id: &str, display_name: Option<&str>, role: &str, last_seen_at: Option<i64>) -> Result<()> {
        if let Some(u) = self.state.lock().await.users.get_mut(id) {
            u.display_name = display_name.map(String::from);
            u.role = role.to_string();
            u.last_seen_at = last_seen_at;
        }
        Ok(())
    }

    async fn set_account_status(&self, id: &str, status: &str) -> Result<bool> {
        match self.state.lock().await.users.get_mut(id) {
            Some(u) => {
                u.status = status.to_string();
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn list_accounts(&self) -> Result<Vec<User>> {
        let mut v: Vec<User> = self.state.lock().await.users.values().cloned().collect();
        v.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        Ok(v)
    }

    async fn remove_account(&self, id: &str) -> Result<bool> {
        Ok(self.state.lock().await.users.remove(id).is_some())
    }
}

#[async_trait]
impl OwnerRecords for MemRecords {
    async fn usage(&self, owner: &str) -> Result<Usage> {
        let st = self.state.lock().await;
        let notes = st.notes.values().filter(|(o, _)| o == owner).count() as i64;
        let (attachments, storage_bytes) =
            st.attachments.values().filter(|(o, _, _)| o == owner).fold((0, 0), |(n, b), (_, _, a)| (n + 1, b + a.bytes));
        Ok(Usage { notes, attachments, storage_bytes })
    }

    async fn blob_keys(&self, owner: &str) -> Result<Vec<String>> {
        let st = self.state.lock().await;
        let mut keys: Vec<String> =
            st.attachments.values().filter(|(o, _, _)| o == owner).flat_map(|(_, _, a)| std::iter::once(a.file.key().to_string()).chain(a.preview.as_ref().map(|p| p.key().to_string()))).collect();
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    async fn all_blob_keys(&self) -> Result<Vec<String>> {
        let st = self.state.lock().await;
        let mut keys: Vec<String> = st.attachments.values().flat_map(|(_, _, a)| std::iter::once(a.file.key().to_string()).chain(a.preview.as_ref().map(|p| p.key().to_string()))).collect();
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    async fn purge_rows(&self, owner: &str) -> Result<()> {
        let mut st = self.state.lock().await;
        st.notes.retain(|_, (o, _)| o != owner);
        st.attachments.retain(|_, (o, _, _)| o != owner);
        st.rules.retain(|_, (o, _)| o != owner);
        st.feedback.retain(|(o, _)| o != owner);
        st.targets.retain(|(o, _, _)| o != owner);
        *st.versions.entry(owner.to_string()).or_insert(0) += 1;
        Ok(())
    }
}

#[async_trait]
impl NotifyRecords for MemRecords {
    async fn put_target(&self, owner: &str, t: &Target) -> Result<()> {
        let mut st = self.state.lock().await;
        if let Some(e) = st.targets.iter_mut().find(|(o, x, _)| o == owner && x.channel == t.channel && x.key == t.key) {
            e.1 = t.clone();
        } else {
            st.next_target += 1;
            let n = st.next_target;
            st.targets.push((owner.to_string(), t.clone(), n));
        }
        Ok(())
    }

    async fn targets(&self, owner: &str) -> Result<Vec<Target>> {
        let st = self.state.lock().await;
        Ok(st.targets.iter().filter(|(o, _, _)| o == owner).map(|(_, t, _)| t.clone()).collect())
    }

    async fn delete_target(&self, owner: &str, channel: &str, key: &str) -> Result<bool> {
        let mut st = self.state.lock().await;
        let before = st.targets.len();
        st.targets.retain(|(o, t, _)| !(o == owner && t.channel == channel && t.key == key));
        Ok(st.targets.len() < before)
    }

    async fn due_reminders(&self, now: i64, limit: usize) -> Result<Vec<DueReminder>> {
        let st = self.state.lock().await;
        let mut due: Vec<DueReminder> = st
            .notes
            .iter()
            .filter(|(_, (o, r))| {
                r.schedule.remind_at.map_or(false, |t| t <= now) && !r.schedule.reminder_done && st.targets.iter().any(|(to, _, _)| to == o)
            })
            .map(|(id, (o, r))| DueReminder {
                owner: o.clone(),
                id: id.clone(),
                body: r.body.clone(),
                remind_at: r.schedule.remind_at.unwrap_or(0),
                repeat: r.schedule.repeat.clone().filter(|x| !x.is_empty()),
            })
            .collect();
        due.sort_by(|a, b| (a.remind_at, &a.id).cmp(&(b.remind_at, &b.id)));
        due.truncate(limit);
        Ok(due)
    }

    async fn advance_reminder(&self, owner: &str, id: &str, expect_remind_at: i64, remind_at: i64, done: bool, now: i64) -> Result<bool> {
        let mut st = self.state.lock().await;
        match st.notes.get_mut(id) {
            Some((o, r)) if o == owner && r.schedule.remind_at == Some(expect_remind_at) && !r.schedule.reminder_done => {
                r.schedule.remind_at = Some(remind_at);
                r.schedule.reminder_done = done;
                r.updated_at = now;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn setting_or_init(&self, key: &str, init: String) -> Result<String> {
        let mut st = self.state.lock().await;
        Ok(st.settings.entry(key.to_string()).or_insert(init).clone())
    }
}

#[async_trait]
impl NotifyRecords for MemStore {
    async fn put_target(&self, owner: &str, t: &Target) -> Result<()> {
        self.records.put_target(owner, t).await
    }
    async fn targets(&self, owner: &str) -> Result<Vec<Target>> {
        self.records.targets(owner).await
    }
    async fn delete_target(&self, owner: &str, channel: &str, key: &str) -> Result<bool> {
        self.records.delete_target(owner, channel, key).await
    }
    async fn due_reminders(&self, now: i64, limit: usize) -> Result<Vec<DueReminder>> {
        self.records.due_reminders(now, limit).await
    }
    async fn advance_reminder(&self, owner: &str, id: &str, expect_remind_at: i64, remind_at: i64, done: bool, now: i64) -> Result<bool> {
        self.records.advance_reminder(owner, id, expect_remind_at, remind_at, done, now).await
    }
    async fn setting_or_init(&self, key: &str, init: String) -> Result<String> {
        self.records.setting_or_init(key, init).await
    }
}

impl HasTagModel for MemStore {
    fn tag_model(&self) -> TagModelService<'_> {
        TagModelService::new(&self.records, &self.models)
    }
}

impl HasRecords for MemStore {
    type R = MemRecords;
    fn records(&self) -> &MemRecords {
        &self.records
    }
}

#[async_trait]
impl AccountRecords for MemStore {
    async fn account(&self, id: &str) -> Result<Option<User>> {
        self.records.account(id).await
    }
    async fn insert_account_if_absent(&self, u: &User) -> Result<bool> {
        self.records.insert_account_if_absent(u).await
    }
    async fn update_account_profile(&self, id: &str, display_name: Option<&str>, role: &str, last_seen_at: Option<i64>) -> Result<()> {
        self.records.update_account_profile(id, display_name, role, last_seen_at).await
    }
    async fn set_account_status(&self, id: &str, status: &str) -> Result<bool> {
        self.records.set_account_status(id, status).await
    }
    async fn list_accounts(&self) -> Result<Vec<User>> {
        self.records.list_accounts().await
    }
    async fn remove_account(&self, id: &str) -> Result<bool> {
        self.records.remove_account(id).await
    }
}

#[async_trait]
impl OwnerRecords for MemStore {
    async fn usage(&self, owner: &str) -> Result<Usage> {
        self.records.usage(owner).await
    }
    async fn blob_keys(&self, owner: &str) -> Result<Vec<String>> {
        self.records.blob_keys(owner).await
    }
    async fn all_blob_keys(&self) -> Result<Vec<String>> {
        self.records.all_blob_keys().await
    }
    async fn purge_rows(&self, owner: &str) -> Result<()> {
        self.models.forget(owner);
        self.records.purge_rows(owner).await
    }
}

#[async_trait]
impl TagSource for MemStore {
    async fn training_version(&self, owner: &str) -> Result<u64> {
        self.records.training_version(owner).await
    }
    async fn bodies(&self, owner: &str) -> Result<Vec<String>> {
        self.records.bodies(owner).await
    }
    async fn rule_pairs(&self, owner: &str) -> Result<Vec<(String, String)>> {
        self.records.rule_pairs(owner).await
    }
    async fn feedback_counts(&self, owner: &str) -> Result<Vec<FeedbackCount>> {
        self.records.feedback_counts(owner).await
    }
    async fn record_feedback(&self, owner: &str, tag: &str, accepted: bool, confidence: f64, at: i64) -> Result<()> {
        self.records.record_feedback(owner, tag, accepted, confidence, at).await
    }
    async fn feedback_log(&self, owner: &str) -> Result<Vec<FeedbackEvent>> {
        self.records.feedback_log(owner).await
    }
    async fn owners(&self) -> Result<Vec<(String, i64)>> {
        self.records.owners().await
    }
}
