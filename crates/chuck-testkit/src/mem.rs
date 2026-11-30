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
use chuck_data::links::{LinkPreview, LinkRecords};
use chuck_data::notify::{DueReminder, NotifyRecords, Target};
use chuck_data::records::{AttachmentRecord, NoteRecord, NoteRecords, RecordQuery, RecordTx};
use chuck_data::service::HasRecords;
use chuck_data::store::*;
use chuck_data::working_set::WorkingSet;
use chuck_data::tagmodel::{FeedbackCount, HasTagModel, ModelCache, TagModelService, TagSource};
use std::collections::{BTreeMap, HashMap};
use async_trait::async_trait;
use futures_util::lock::{Mutex, OwnedMutexGuard};
use std::sync::Arc;

#[derive(Clone, Default)]
struct State {
    records: WorkingSet,
    versions: HashMap<String, u64>,
    feedback: Vec<(String, FeedbackEvent)>,
    users: BTreeMap<String, User>,
    /// (owner, target, order added)
    targets: Vec<(String, Target, u64)>,
    settings: BTreeMap<String, String>,
    next_target: u64,
    /// (owner, id) -> preview
    links: BTreeMap<(String, String), LinkPreview>,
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

#[async_trait]
impl NoteRecords for MemRecords {
    async fn begin(&self) -> Result<Box<dyn RecordTx>> {
        let guard = self.state.clone().lock_owned().await;
        let work = guard.clone();
        Ok(Box::new(MemTxHandle { guard, work }))
    }
}

/// An open unit of work: the lock on the shared state (so units of work run one at a time), and a working copy that
/// replaces the state on commit.
struct MemTxHandle {
    guard: OwnedMutexGuard<State>,
    work: State,
}

#[async_trait]
impl RecordTx for MemTxHandle {
    async fn insert_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        self.work.records.insert_note(owner, n)
    }

    async fn get_note(&mut self, owner: &str, id: &str) -> Result<Option<NoteRecord>> {
        self.work.records.get_note(owner, id)
    }

    async fn update_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        self.work.records.update_note(owner, n)
    }

    async fn set_tags(&mut self, owner: &str, id: &str, tags: &[String]) -> Result<()> {
        self.work.records.set_tags(owner, id, tags)
    }

    async fn touch_note(&mut self, owner: &str, id: &str, updated_at: i64) -> Result<()> {
        self.work.records.touch_note(owner, id, updated_at)
    }

    async fn delete_note(&mut self, owner: &str, id: &str) -> Result<bool> {
        self.work.records.delete_note(owner, id)
    }

    async fn query_notes(&mut self, owner: &str, q: &RecordQuery) -> Result<Vec<NoteRecord>> {
        self.work.records.query_notes(owner, q)
    }

    async fn slot(&mut self, owner: &str, id: &str) -> Result<Option<Slot>> {
        self.work.records.slot(owner, id)
    }

    async fn slots(&mut self, owner: &str) -> Result<Vec<(String, Slot)>> {
        self.work.records.slots(owner)
    }

    async fn set_position(&mut self, owner: &str, id: &str, position: &str) -> Result<()> {
        self.work.records.set_position(owner, id, position)
    }

    async fn tag_counts(&mut self, owner: &str) -> Result<Vec<TagCount>> {
        self.work.records.tag_counts(owner)
    }

    async fn rules(&mut self, owner: &str) -> Result<Vec<Rule>> {
        self.work.records.rules(owner)
    }

    async fn insert_rule(&mut self, owner: &str, id: &str, pattern: &str, tag: &str, created_at: i64) -> Result<Rule> {
        self.work.records.insert_rule(owner, id, pattern, tag, created_at)
    }

    async fn delete_rule(&mut self, owner: &str, id: &str) -> Result<bool> {
        self.work.records.delete_rule(owner, id)
    }

    async fn count_attachments(&mut self, owner: &str, note_id: &str) -> Result<i64> {
        self.work.records.count_attachments(owner, note_id)
    }

    async fn insert_attachment(&mut self, owner: &str, id: &str, note_id: &str, a: &NewAttachment, created_at: i64) -> Result<AttachmentRecord> {
        self.work.records.insert_attachment(owner, id, note_id, a, created_at)
    }

    async fn get_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        self.work.records.get_attachment(owner, id)
    }

    async fn set_thumb(&mut self, owner: &str, id: &str, preview: &BlobRef) -> Result<()> {
        self.work.records.set_thumb(owner, id, preview)
    }

    async fn delete_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        self.work.records.delete_attachment(owner, id)
    }

    async fn commit(self: Box<Self>) -> Result<()> {
        let mut this = *self;
        for owner in std::mem::take(&mut this.work.records.changed) {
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
        Ok(self.state.lock().await.records.notes.values().filter(|(o, _)| o == owner).map(|(_, r)| r.body.clone()).collect())
    }

    async fn rule_pairs(&self, owner: &str) -> Result<Vec<(String, String)>> {
        Ok(self.state.lock().await.records.rules.values().filter(|(o, _)| o == owner).map(|(_, r)| (r.pattern.clone(), r.tag.clone())).collect())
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
        for (o, _) in self.state.lock().await.records.notes.values() {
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
        let notes = st.records.notes.values().filter(|(o, _)| o == owner).count() as i64;
        let (attachments, storage_bytes) =
            st.records.attachments.values().filter(|(o, _, _)| o == owner).fold((0, 0), |(n, b), (_, _, a)| (n + 1, b + a.bytes));
        Ok(Usage { notes, attachments, storage_bytes })
    }

    async fn blob_keys(&self, owner: &str) -> Result<Vec<String>> {
        let st = self.state.lock().await;
        let mut keys: Vec<String> =
            st.records.attachments.values().filter(|(o, _, _)| o == owner).flat_map(|(_, _, a)| std::iter::once(a.file.key().to_string()).chain(a.preview.as_ref().map(|p| p.key().to_string()))).collect();
        keys.extend(st.links.iter().filter(|((o, _), _)| o == owner).filter_map(|(_, p)| p.image.as_ref().map(|i| i.key().to_string())));
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    async fn all_blob_keys(&self) -> Result<Vec<String>> {
        let st = self.state.lock().await;
        let mut keys: Vec<String> = st.records.attachments.values().flat_map(|(_, _, a)| std::iter::once(a.file.key().to_string()).chain(a.preview.as_ref().map(|p| p.key().to_string()))).collect();
        keys.extend(st.links.values().filter_map(|p| p.image.as_ref().map(|i| i.key().to_string())));
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    async fn purge_rows(&self, owner: &str) -> Result<()> {
        let mut st = self.state.lock().await;
        st.records.notes.retain(|_, (o, _)| o != owner);
        st.records.attachments.retain(|_, (o, _, _)| o != owner);
        st.records.rules.retain(|_, (o, _)| o != owner);
        st.feedback.retain(|(o, _)| o != owner);
        st.targets.retain(|(o, _, _)| o != owner);
        st.links.retain(|(o, _), _| o != owner);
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
            .records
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
        match st.records.notes.get_mut(id) {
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

#[async_trait]
impl LinkRecords for MemRecords {
    async fn get_link(&self, owner: &str, id: &str) -> Result<Option<LinkPreview>> {
        Ok(self.state.lock().await.links.get(&(owner.to_string(), id.to_string())).cloned())
    }
    async fn put_link(&self, owner: &str, p: &LinkPreview) -> Result<()> {
        self.state.lock().await.links.insert((owner.to_string(), p.id.clone()), p.clone());
        Ok(())
    }
}

#[async_trait]
impl LinkRecords for MemStore {
    async fn get_link(&self, owner: &str, id: &str) -> Result<Option<LinkPreview>> {
        self.records.get_link(owner, id).await
    }
    async fn put_link(&self, owner: &str, p: &LinkPreview) -> Result<()> {
        self.records.put_link(owner, p).await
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
