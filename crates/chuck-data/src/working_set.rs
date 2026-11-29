//! An in-memory set of cards, attachments and rules that answers every `RecordTx` question the way the services expect:
//! ordering, search by word prefix, owner checks and the rest.
//!
//! For backends that hold records somewhere without queries of their own: the in-memory backend keeps its whole state in one,
//! and the DynamoDB backend loads one owner's cards into one for the length of a unit of work and writes back what changed.
//! Everything here is synchronous and does no I/O.

use crate::blob::BlobRef;
use crate::cursor::After;
use crate::records::{AttachmentRecord, NoteRecord, RecordQuery};
use crate::store::{NewAttachment, Result, Rule, StoreError, TagCount};
use chuck_core::domain::order::Slot;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Default)]
pub struct WorkingSet {
    /// id -> (owner, card)
    pub notes: BTreeMap<String, (String, NoteRecord)>,
    /// id -> (owner, position within the card, attachment); the card is `attachment.note_id`
    pub attachments: BTreeMap<String, (String, i64, AttachmentRecord)>,
    /// id -> (owner, rule). Ids are made in increasing order, so this is creation order.
    pub rules: BTreeMap<String, (String, Rule)>,
    /// Owners whose card text changed (added, edited or removed) since this was last cleared. Their tag model is stale.
    pub changed: HashSet<String>,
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

impl WorkingSet {
    fn full(&self, id: &str) -> Option<NoteRecord> {
        let (_, rec) = self.notes.get(id)?;
        let mut rec = rec.clone();
        let mut atts: Vec<(i64, String, AttachmentRecord)> =
            self.attachments.iter().filter(|(_, (_, _, a))| a.note_id == id).map(|(aid, (_, pos, a))| (*pos, aid.clone(), a.clone())).collect();
        atts.sort_by_key(|(pos, aid, _)| (*pos, aid.clone()));
        rec.attachments = atts.into_iter().map(|(_, _, a)| a).collect();
        Some(rec)
    }

    fn mine(&self, owner: &str, id: &str) -> bool {
        self.notes.get(id).is_some_and(|(o, _)| o == owner)
    }
}

impl WorkingSet {
    pub fn insert_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        let id = n.id.clone();
        let mut rec = n.clone();
        rec.attachments = vec![];
        rec.tags.sort();
        self.notes.insert(id, (owner.to_string(), rec));
        self.changed.insert(owner.to_string());
        Ok(())
    }

    pub fn get_note(&mut self, owner: &str, id: &str) -> Result<Option<NoteRecord>> {
        Ok(if self.mine(owner, id) { self.full(id) } else { None })
    }

    pub fn update_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        if !self.mine(owner, &n.id) {
            return Err(StoreError::NotFound);
        }
        let (_, rec) = self.notes.get_mut(&n.id).unwrap();
        rec.body = n.body.clone();
        rec.updated_at = n.updated_at;
        rec.schedule = n.schedule.clone();
        rec.open_todos = n.open_todos;
        rec.tags = n.tags.clone();
        rec.tags.sort();
        self.changed.insert(owner.to_string());
        Ok(())
    }

    pub fn set_tags(&mut self, owner: &str, id: &str, tags: &[String]) -> Result<()> {
        if !self.mine(owner, id) {
            return Err(StoreError::NotFound);
        }
        let (_, rec) = self.notes.get_mut(id).unwrap();
        rec.tags = tags.to_vec();
        rec.tags.sort();
        rec.tags.dedup();
        Ok(())
    }

    pub fn touch_note(&mut self, owner: &str, id: &str, updated_at: i64) -> Result<()> {
        if self.mine(owner, id) {
            self.notes.get_mut(id).unwrap().1.updated_at = updated_at;
        }
        Ok(())
    }

    pub fn delete_note(&mut self, owner: &str, id: &str) -> Result<bool> {
        if !self.mine(owner, id) {
            return Ok(false);
        }
        self.notes.remove(id);
        self.attachments.retain(|_, (_, _, a)| a.note_id != id);
        self.changed.insert(owner.to_string());
        Ok(true)
    }

    pub fn query_notes(&mut self, owner: &str, q: &RecordQuery) -> Result<Vec<NoteRecord>> {
        let mut hits: Vec<(String, &NoteRecord)> = self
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

    pub fn slot(&mut self, owner: &str, id: &str) -> Result<Option<Slot>> {
        Ok(self.notes.get(id).filter(|(o, _)| o == owner).map(|(_, r)| Slot { pos: r.position.clone(), pinned: r.open_todos > 0, due: r.schedule.due_at }))
    }

    pub fn slots(&mut self, owner: &str) -> Result<Vec<(String, Slot)>> {
        let mut all: Vec<(String, &NoteRecord)> = self.notes.iter().filter(|(_, (o, _))| o == owner).map(|(id, (_, r))| (id.clone(), r)).collect();
        all.sort_by(display_order);
        Ok(all.into_iter().map(|(id, r)| (id, Slot { pos: r.position.clone(), pinned: r.open_todos > 0, due: r.schedule.due_at })).collect())
    }

    pub fn set_position(&mut self, owner: &str, id: &str, position: &str) -> Result<()> {
        if self.mine(owner, id) {
            self.notes.get_mut(id).unwrap().1.position = position.to_string();
        }
        Ok(())
    }

    pub fn tag_counts(&mut self, owner: &str) -> Result<Vec<TagCount>> {
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        for (_, (o, r)) in &self.notes {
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

    pub fn rules(&mut self, owner: &str) -> Result<Vec<Rule>> {
        Ok(self.rules.values().filter(|(o, _)| o == owner).map(|(_, r)| r.clone()).collect())
    }

    pub fn insert_rule(&mut self, owner: &str, id: &str, pattern: &str, tag: &str, _created_at: i64) -> Result<Rule> {
        let r = Rule { id: id.to_string(), pattern: pattern.to_string(), tag: tag.to_string() };
        self.rules.insert(r.id.clone(), (owner.to_string(), r.clone()));
        Ok(r)
    }

    pub fn delete_rule(&mut self, owner: &str, id: &str) -> Result<bool> {
        if self.rules.get(id).is_some_and(|(o, _)| o == owner) {
            self.rules.remove(id);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn count_attachments(&mut self, owner: &str, note_id: &str) -> Result<i64> {
        Ok(self.attachments.values().filter(|(o, _, a)| o == owner && a.note_id == note_id).count() as i64)
    }

    pub fn insert_attachment(&mut self, owner: &str, id: &str, note_id: &str, a: &NewAttachment, _created_at: i64) -> Result<AttachmentRecord> {
        if !self.mine(owner, note_id) {
            return Err(StoreError::NotFound);
        }
        let pos = self.attachments.values().filter(|(_, _, a)| a.note_id == note_id).map(|(_, pos, _)| *pos + 1).max().unwrap_or(0);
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
        self.attachments.insert(id.to_string(), (owner.to_string(), pos, att.clone()));
        Ok(att)
    }

    pub fn get_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        Ok(self.attachments.get(id).filter(|(o, _, _)| o == owner).map(|(_, _, a)| a.clone()))
    }

    pub fn set_thumb(&mut self, owner: &str, id: &str, preview: &BlobRef) -> Result<()> {
        match self.attachments.get_mut(id) {
            Some((o, _, a)) if o == owner => {
                a.preview = Some(preview.clone());
                Ok(())
            }
            _ => Err(StoreError::NotFound),
        }
    }

    pub fn delete_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        if self.attachments.get(id).is_some_and(|(o, _, _)| o == owner) {
            return Ok(self.attachments.remove(id).map(|(_, _, a)| a));
        }
        Ok(None)
    }
}
