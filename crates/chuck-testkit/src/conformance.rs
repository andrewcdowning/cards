//! Behaviour every `NoteStore` backend must have. The cases state the contract (ordering, search, update semantics,
//! ownership, limits, accounts) in terms of the trait only, so any backend can be checked by pointing a test at it:
//!
//! ```ignore
//! fn make() -> Arc<dyn Store> { Arc::new(MyStore::open_empty()) }
//! chuck::conformance::run_all(&make);
//! ```
//!
//! `tests/store_conformance.rs` runs each case separately against SQLite. A meta-test there fails if a case is added
//! here and not listed there. Backend-specific checks (migrations, file formats) stay with the backend.

use chuck_core::model::Identity;
use chuck_data::blob::{BlobRef, BlobStore, MemBlobStore};
use chuck_control::{AccountRecords, AccountService, AccountStatus, OwnerPurger, OwnerRecords, Role, Store};
use chuck_data::links::LinkPreview;
use chuck_data::notify::Target;
use chuck_data::store::*;
use std::sync::Arc;
use std::time::Duration;

/// A list of ids to compare with a listing: `idv![a, b]` is `vec![a.clone(), b.clone()]`.
macro_rules! idv {
    ($($i:expr),* $(,)?) => { vec![$($i.clone()),*] };
}

/// Makes a new, empty store for one case.
pub type Make = dyn Fn() -> Arc<dyn Store>;

/// All cases: cards, tags, rules, attachments, tag suggestions and accounts. What the services provide over any backend.
pub async fn run_notes(make: &Make) {
    crud_tags_and_isolation(make).await;
    reminders(make).await;
    todo_cards_pin_and_due(make).await;
    auto_tag_rules(make).await;
    attachments_are_owned_ordered_and_cascade(make).await;
    manual_order_within_groups(make).await;
    many_moves_into_one_gap(make).await;
    search_contract(make).await;
    update_semantics(make).await;
    paging(make).await;
    card_kinds(make).await;
    attachment_cap(make).await;
    ownership_is_checked_first(make).await;
    rule_cap(make).await;
    ids_are_opaque_and_never_reused(make).await;
    tag_suggestions_confidence_and_feedback(make).await;
    account_lifecycle(make).await;
}

/// Runs every case. Each case builds its own store through `make`.
pub async fn run_all(make: &Make) {
    run_notes(make).await;
}

pub async fn crud_tags_and_isolation(make: &Make) {
    let s = make();
    let inp = |b: &str| NoteInput { body: b.into(), ..Default::default() };
    let a = s.create("me", &inp("Call Bob about #project-x deadline")).await.unwrap();
    s.create("me", &inp("Buy milk #home")).await.unwrap();
    s.create("other", &inp("Secret #project-x")).await.unwrap();

    assert_eq!(a.tags, vec!["project-x"]);
    let r = s.list("me", &NoteQuery { q: Some("dead".into()), ..Default::default() }).await.unwrap();
    assert_eq!(r.len(), 1);
    let r = s.list("me", &NoteQuery { tag: Some("#HOME".into()), ..Default::default() }).await.unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(s.tags("me").await.unwrap().len(), 2);

    let u = s.update("me", &a.id, &inp("Now about #other")).await.unwrap();
    assert_eq!(u.tags, vec!["other"]);
    assert!(s.list("me", &NoteQuery { q: Some("deadline".into()), ..Default::default() }).await.unwrap().is_empty());
    assert!(matches!(s.delete("other", &a.id).await, Err(StoreError::NotFound)));
    s.delete("me", &a.id).await.unwrap();
    // injection-ish input must not error
    s.list("me", &NoteQuery { q: Some("\" OR * ( NEAR".into()), ..Default::default() }).await.unwrap();
}

pub async fn reminders(make: &Make) {
    let s = make();
    let n = s.create("me", &NoteInput { body: "Stand up".into(), remind_at: Some(2000), repeat: Some("daily".into()), ..Default::default() }).await.unwrap();
    s.create("me", &NoteInput { body: "later".into(), remind_at: Some(1000), ..Default::default() }).await.unwrap();
    s.create("me", &NoteInput { body: "plain".into(), ..Default::default() }).await.unwrap();
    let q = NoteQuery { reminders: Some(true), ..Default::default() };
    let r = s.list("me", &q).await.unwrap();
    assert_eq!(r.iter().map(|n| n.remind_at.unwrap()).collect::<Vec<_>>(), vec![1000, 2000]);

    // body-only edit leaves the reminder alone
    let u = s.update("me", &n.id, &NoteInput { body: "Stand up!".into(), ..Default::default() }).await.unwrap();
    assert_eq!((u.remind_at, u.repeat.as_deref()), (Some(2000), Some("daily")));
    // marking done removes it from pending; re-arming with a new time brings it back
    s.update("me", &n.id, &NoteInput { body: "Stand up!".into(), reminder_done: Some(true), ..Default::default() }).await.unwrap();
    assert_eq!(s.list("me", &q).await.unwrap().len(), 1);
    s.update("me", &n.id, &NoteInput { body: "Stand up!".into(), remind_at: Some(3000), ..Default::default() }).await.unwrap();
    assert_eq!(s.list("me", &q).await.unwrap().len(), 2);
    // clearing
    let c = s.update("me", &n.id, &NoteInput { body: "x".into(), remind_at: Some(0), repeat: Some("".into()), ..Default::default() }).await.unwrap();
    assert!(c.remind_at.is_none() && c.repeat.is_none());
}

pub async fn todo_cards_pin_and_due(make: &Make) {
    let s = make();
    let mk = |b: &str, due: Option<i64>| NoteInput { body: b.into(), due_at: due, ..Default::default() };
    let plain_old = s.create("me", &mk("plain old", None)).await.unwrap();
    let todo_nodue = s.create("me", &mk("Chores\n- [ ] sweep", None)).await.unwrap();
    let todo_late = s.create("me", &mk("Later\n- [ ] x", Some(2_000))).await.unwrap();
    let todo_soon = s.create("me", &mk("Soon\n- [ ] y", Some(1_000))).await.unwrap();
    let plain_new = s.create("me", &mk("plain new", None)).await.unwrap();
    assert_eq!(todo_soon.kind, "todo");
    assert_eq!(todo_soon.due_at, Some(1_000));

    let ids = async |s: &dyn NoteStore| s.list("me", &NoteQuery::default()).await.unwrap().into_iter().map(|n| n.id).collect::<Vec<_>>();
    // open todos first, soonest due first, undated after dated; then the rest newest first
    assert_eq!(ids(&*s).await, idv![todo_soon.id, todo_late.id, todo_nodue.id, plain_new.id, plain_old.id]);

    // completing every item drops the card out of the pinned group
    s.update("me", &todo_soon.id, &mk("Soon\n- [x] y", None)).await.unwrap();
    assert_eq!(ids(&*s).await, idv![todo_late.id, todo_nodue.id, plain_new.id, todo_soon.id, plain_old.id]);
    // due date is kept when absent from an update, and cleared with 0
    assert_eq!(s.get("me", &todo_soon.id).await.unwrap().due_at, Some(1_000));
    let cleared = s.update("me", &todo_soon.id, &mk("Soon\n- [x] y", Some(0))).await.unwrap();
    assert!(cleared.due_at.is_none());
    // reopening an item pins it again, back at its own place in the group
    s.update("me", &todo_soon.id, &mk("Soon\n- [ ] y", None)).await.unwrap();
    assert_eq!(ids(&*s).await, idv![todo_soon.id, todo_late.id, todo_nodue.id, plain_new.id, plain_old.id]);
}

pub async fn auto_tag_rules(make: &Make) {
    let s = make();
    let inp = |b: &str| NoteInput { body: b.into(), ..Default::default() };
    let old = s.create("me", &inp("Review PR-42 before standup")).await.unwrap();
    assert!(old.tags.is_empty());
    s.add_rule("me", "jira, PR-", "work").await.unwrap();
    s.add_rule("other", "milk", "private").await.unwrap();

    // new notes get the rule tag, and explicit tags stay
    let n = s.create("me", &inp("Fix PR-7 #urgent")).await.unwrap();
    assert_eq!(n.tags, vec!["urgent", "work"]);
    // existing notes are tagged on demand
    assert_eq!(s.apply_rules("me").await.unwrap(), 1);
    assert_eq!(s.get("me", &old.id).await.unwrap().tags, vec!["work"]);
    assert_eq!(s.apply_rules("me").await.unwrap(), 0);
    // owner isolation
    assert_eq!(s.rules("me").await.unwrap().len(), 1);
    assert!(s.create("me", &inp("milk")).await.unwrap().tags.is_empty());
    let r = s.rules("me").await.unwrap();
    assert!(matches!(s.delete_rule("other", &r[0].id).await, Err(StoreError::NotFound)));
    s.delete_rule("me", &r[0].id).await.unwrap();
    assert!(s.rules("me").await.unwrap().is_empty());
}

pub async fn tag_suggestions_confidence_and_feedback(make: &Make) {
    let s = make();
    let inp = |b: &str| NoteInput { body: b.into(), ..Default::default() };
    for i in 0..20 {
        s.create("me", &inp(&format!("Deploy the lambda stack to staging, bucket policy v{i} #aws"))).await.unwrap();
        s.create("me", &inp(&format!("Buy milk and garden soil, plumber visit v{i} #home"))).await.unwrap();
    }
    s.create("other", &inp("lambda lambda lambda #secret")).await.unwrap();

    let set = s.suggest_tags("me", "investigate lambda deploy timeout").await.unwrap();
    assert_eq!((set.tagged_notes, set.calibrated), (40, true));
    let sug = set.suggestions;
    assert_eq!(sug[0].tag, "aws");
    assert!(sug[0].confidence >= 0.7 && sug[0].tier == "high", "{:?}", sug[0]);
    assert!(!sug[0].why.is_empty());
    assert!(sug.iter().all(|x| x.tag != "secret"));
    // written tags and rule-added tags are never suggested
    assert!(s.suggest_tags("me", "lambda #aws").await.unwrap().suggestions.iter().all(|x| x.tag != "aws"));
    s.add_rule("me", "lambda", "aws").await.unwrap();
    assert!(s.suggest_tags("me", "lambda").await.unwrap().suggestions.iter().all(|x| x.tag != "aws"));
    assert!(s.suggest_tags("me", "zzz qqq").await.unwrap().suggestions.is_empty());
    // an owner with no tagged notes gets an empty set that says so
    let none = s.suggest_tags("nobody", "anything at all").await.unwrap();
    assert!(none.suggestions.is_empty() && none.tagged_notes == 0 && !none.calibrated);

    // dismissals lower a tag's confidence
    let s2 = make();
    for i in 0..20 {
        s2.create("me", &inp(&format!("Deploy the lambda stack to staging, bucket policy v{i} #aws"))).await.unwrap();
        s2.create("me", &inp(&format!("Buy milk and garden soil, plumber visit v{i} #home"))).await.unwrap();
    }
    let before = s2.suggest_tags("me", "lambda bucket").await.unwrap().suggestions[0].confidence;
    for _ in 0..6 {
        s2.record_suggestion_feedback("me", "aws", false, 0.9).await.unwrap();
    }
    let after = s2.suggest_tags("me", "lambda bucket").await.unwrap().suggestions.iter().find(|x| x.tag == "aws").map_or(0.0, |x| x.confidence);
    assert!(after < before, "{after} !< {before}");

    // the cached model follows edits: a brand new tag becomes suggestable once notes use it
    for i in 0..4 {
        s2.create("me", &inp(&format!("Sourdough starter feeding schedule {i} #baking"))).await.unwrap();
    }
    assert!(s2.suggest_tags("me", "feed the sourdough starter").await.unwrap().suggestions.iter().any(|x| x.tag == "baking"));
}

pub async fn attachments_are_owned_ordered_and_cascade(make: &Make) {
    let s = make();
    let inp = |b: &str| NoteInput { body: b.into(), ..Default::default() };
    let n = s.create("alice", &inp("holiday")).await.unwrap();
    let other = s.create("bob", &inp("bob's")).await.unwrap();
    assert_eq!(n.kind, "note");
    let new = |key: &str| NewAttachment {
        mime: "image/jpeg".into(),
        bytes: 10,
        width: Some(640),
        height: Some(480),
        duration_ms: None,
        name: Some("a.jpg".into()),
        sha256: "x".into(),
        file: BlobRef::from_stored(key),
    };
    let a1 = s.add_attachment("alice", &n.id, &new("k1")).await.unwrap();
    let a2 = s.add_attachment("alice", &n.id, &new("k2")).await.unwrap();
    let note = s.get("alice", &n.id).await.unwrap();
    assert_eq!(note.kind, "media");
    assert_eq!(note.attachments.iter().map(|a| a.id.clone()).collect::<Vec<_>>(), idv![a1.id, a2.id]);
    // keys never serialize
    let json = serde_json::to_string(&note).unwrap();
    assert!(!json.contains("k1") && json.contains("\"has_thumb\":false"));

    // another user can neither attach to, read, change nor delete alice's attachments
    assert!(matches!(s.add_attachment("bob", &n.id, &new("kb")).await, Err(StoreError::NotFound)));
    assert!(matches!(s.attachment("bob", &a1.id).await, Err(StoreError::NotFound)));
    assert!(matches!(s.set_attachment_thumb("bob", &a1.id, &BlobRef::from_stored("t")).await, Err(StoreError::NotFound)));
    assert!(matches!(s.delete_attachment("bob", &a1.id).await, Err(StoreError::NotFound)));
    assert!(!referenced(&s, "bob", "k1").await);
    assert!(s.get("bob", &other.id).await.unwrap().attachments.is_empty());

    // previews
    s.set_attachment_thumb("alice", &a1.id, &BlobRef::from_stored("t1")).await.unwrap();
    assert!(referenced(&s, "alice", "t1").await);
    s.set_attachment_thumb("alice", &a1.id, &BlobRef::from_stored("t2")).await.unwrap();
    assert!(s.attachment("alice", &a1.id).await.unwrap().has_thumb);
    assert!(referenced(&s, "alice", "t2").await && !referenced(&s, "alice", "t1").await);

    // delete one, then the note: the rest cascade
    let gone = s.delete_attachment("alice", &a2.id).await.unwrap();
    assert_eq!(gone.id, a2.id);
    assert!(!referenced(&s, "alice", "k2").await);
    s.delete("alice", &n.id).await.unwrap();
    assert!(matches!(s.attachment("alice", &a1.id).await, Err(StoreError::NotFound)));
    assert!(!referenced(&s, "alice", "k1").await);
}

pub async fn manual_order_within_groups(make: &Make) {
    let s = make();
    let mk = |b: &str, due: Option<i64>| NoteInput { body: b.into(), due_at: due, ..Default::default() };
    let a = s.create("me", &mk("a", None)).await.unwrap().id;
    let b = s.create("me", &mk("b", None)).await.unwrap().id;
    let c = s.create("me", &mk("c", None)).await.unwrap().id;
    let t1 = s.create("me", &mk("t1\n- [ ] x", Some(100))).await.unwrap().id;
    let t2 = s.create("me", &mk("t2\n- [ ] x", Some(200))).await.unwrap().id;
    let other = s.create("you", &mk("theirs", None)).await.unwrap().id;
    let ids = async |s: &dyn NoteStore| s.list("me", &NoteQuery::default()).await.unwrap().into_iter().map(|n| n.id).collect::<Vec<_>>();
    assert_eq!(ids(&*s).await, idv![t1, t2, c, b, a], "new cards on top, todos slotted by due date");

    // move within the rest: a between c and b; then to the top; then to the bottom
    s.move_note("me", &a, Some(&c), Some(&b)).await.unwrap();
    assert_eq!(ids(&*s).await, idv![t1, t2, c, a, b]);
    s.move_note("me", &b, None, Some(&c)).await.unwrap();
    assert_eq!(ids(&*s).await, idv![t1, t2, b, c, a]);
    s.move_note("me", &b, Some(&a), None).await.unwrap();
    assert_eq!(ids(&*s).await, idv![t1, t2, c, a, b]);
    // within the todo group, manual order replaces due-date order...
    s.move_note("me", &t1, Some(&t2), None).await.unwrap();
    assert_eq!(ids(&*s).await, idv![t2, t1, c, a, b]);
    // ...and a new todo is still slotted by due date among them: before the first one due later
    let t3 = s.create("me", &mk("t3\n- [ ] x", Some(150))).await.unwrap().id;
    assert_eq!(ids(&*s).await, idv![t3, t2, t1, c, a, b], "t2 (due 200) is the first due after 150");
    let t4 = s.create("me", &mk("t4\n- [ ] x", None)).await.unwrap().id;
    assert_eq!(ids(&*s).await[..4], idv![t3, t2, t1, t4][..], "undated todos go last in the group");

    // across the group boundary, someone else's card, bad neighbours
    assert!(matches!(s.move_note("me", &a, Some(&t1), None).await, Err(StoreError::Invalid(_))));
    assert!(matches!(s.move_note("me", &t1, Some(&c), None).await, Err(StoreError::Invalid(_))));
    assert!(matches!(s.move_note("me", &a, Some(&other), None).await, Err(StoreError::NotFound)));
    assert!(matches!(s.move_note("you", &a, Some(&b), None).await, Err(StoreError::NotFound)));
    assert!(matches!(s.move_note("me", &a, None, None).await, Err(StoreError::Invalid(_))));
    assert!(matches!(s.move_note("me", &a, Some(&a), None).await, Err(StoreError::Invalid(_))));
    assert!(matches!(s.move_note("me", &a, Some(&b), Some(&c)).await, Err(StoreError::Invalid(_))), "above must come before below");
    assert_eq!(s.list("you", &NoteQuery::default()).await.unwrap().len(), 1);

    // completing a todo drops it into the rest at its own position; reopening brings it back to its place
    s.update("me", &t1, &mk("t1\n- [x] x", None)).await.unwrap();
    assert!(!ids(&*s).await[..3].contains(&t1));
    s.update("me", &t1, &mk("t1\n- [ ] x", None)).await.unwrap();
    assert_eq!(ids(&*s).await[..4], idv![t3, t2, t1, t4][..]);
}

pub async fn many_moves_into_one_gap(make: &Make) {
    let s = make();
    let mk = |b: &str| NoteInput { body: b.into(), ..Default::default() };
    let x = s.create("me", &mk("x")).await.unwrap().id;
    let y = s.create("me", &mk("y")).await.unwrap().id;
    let mut movers: Vec<String> = Vec::new();
    for i in 0..80 {
        movers.push(s.create("me", &mk(&format!("m{i}"))).await.unwrap().id);
    }
    // keep pushing cards between y and the previous mover: halves the gap every time, more often than any fixed-size
    // number could stand
    let mut below = x.clone();
    for m in &movers {
        s.move_note("me", m, Some(&y), Some(&below)).await.unwrap();
        below = m.clone();
    }
    let ids: Vec<String> = s.list("me", &NoteQuery { limit: Some(200), ..Default::default() }).await.unwrap().into_iter().map(|n| n.id).collect();
    let mut expect = vec![y];
    expect.extend(movers.iter().rev().cloned());
    expect.push(x);
    assert_eq!(ids, expect);
}

/// The account lifecycle through the control plane: first sight provisions, roles follow the configuration, disabling and
/// deleting work, deleting erases everything the account owns (files included) and nothing of anyone else's, and a
/// deleted account signs in again as a new, empty one.
pub async fn account_lifecycle(make: &Make) {
    let s = make();
    let (accounts, blobs) = accounts_for(&s, ["alice"]);
    let ident = |id: &str, name: Option<&str>| Identity { id: id.into(), name: name.map(String::from) };

    // first sight creates the account; later calls keep it, update the name, follow the admin list
    let p = accounts.resolve(&ident("alice", None)).await.unwrap();
    assert_eq!((p.role, p.status, p.display_name.clone()), (Role::Admin, AccountStatus::Active, None));
    assert!(accounts.get("alice").await.unwrap().last_seen_at.is_some());
    let p = accounts.resolve(&ident("alice", Some("Alice A"))).await.unwrap();
    assert_eq!(p.display_name.as_deref(), Some("Alice A"));
    let (not_admin, _) = accounts_for(&s, Vec::<String>::new());
    let p = not_admin.resolve(&ident("alice", None)).await.unwrap();
    assert_eq!((p.role, p.display_name.as_deref()), (Role::User, Some("Alice A")), "role follows config; a missing name keeps the old one");
    accounts.resolve(&ident("bob", None)).await.unwrap();
    assert_eq!(accounts.summaries().await.unwrap().iter().map(|u| u.user.id.as_str()).collect::<Vec<_>>(), vec!["alice", "bob"]);

    // disabling is visible on the next resolve and does not count as activity
    assert_eq!(accounts.set_active("bob", false).await.unwrap().status, "disabled");
    assert_eq!(accounts.resolve(&ident("bob", None)).await.unwrap().status, AccountStatus::Disabled);
    s.update_account_profile("bob", None, "user", Some(1)).await.unwrap();
    assert_eq!(accounts.get("bob").await.unwrap().status, "disabled", "a profile update never changes the status");
    assert_eq!(accounts.set_active("bob", true).await.unwrap().status, "active");
    assert!(matches!(accounts.set_active("nobody", false).await, Err(StoreError::NotFound)));

    // everything an account owns goes with it, and nothing of anyone else's
    let inp = |b: &str| NoteInput { body: b.into(), ..Default::default() };
    let mine = s.create("alice", &inp("ALICEWORD plan #secret")).await.unwrap();
    let bobs = s.create("bob", &inp("BOBWORD plan #other")).await.unwrap();
    s.add_rule("alice", "ALICEWORD", "secret").await.unwrap();
    s.record_suggestion_feedback("alice", "secret", true, 0.9).await.unwrap();
    for k in ["alice/f1", "alice/t1", "bob/f1"] {
        blobs.put(k, b"x").await.unwrap();
    }
    let new = |k: &str| NewAttachment { mime: "image/jpeg".into(), bytes: 100, width: Some(1), height: Some(1), duration_ms: None, name: None, sha256: "x".into(), file: BlobRef::from_stored(k) };
    let a = s.add_attachment("alice", &mine.id, &new("alice/f1")).await.unwrap();
    s.set_attachment_thumb("alice", &a.id, &BlobRef::from_stored("alice/t1")).await.unwrap();
    s.add_attachment("bob", &bobs.id, &new("bob/f1")).await.unwrap();
    let summary = accounts.summaries().await.unwrap();
    let alice = summary.iter().find(|u| u.user.id == "alice").unwrap();
    assert_eq!((alice.notes, alice.attachments, alice.storage_bytes), (1, 1, 100));

    accounts.delete("alice").await.unwrap();
    assert!(blobs.get("alice/f1").await.is_err() && blobs.get("alice/t1").await.is_err(), "her files are deleted");
    assert!(blobs.get("bob/f1").await.is_ok(), "his are not");
    assert!(s.list("alice", &NoteQuery { q: Some("ALICEWORD".into()), ..Default::default() }).await.unwrap().is_empty(), "search index cleaned");
    assert!(s.tags("alice").await.unwrap().is_empty() && s.rules("alice").await.unwrap().is_empty() && s.feedback_events("alice").await.unwrap().is_empty());
    assert!(matches!(s.attachment("alice", &a.id).await, Err(StoreError::NotFound)));
    assert_eq!(accounts.summaries().await.unwrap().len(), 1);
    assert_eq!(s.list("bob", &NoteQuery::default()).await.unwrap().len(), 1, "bob untouched");
    assert!(referenced(&s, "bob", "bob/f1").await);
    assert!(matches!(accounts.delete("alice").await, Err(StoreError::NotFound)));
    // signing in again starts a fresh account
    assert_eq!(accounts.resolve(&ident("alice", None)).await.unwrap().status, AccountStatus::Active);
    assert!(s.list("alice", &NoteQuery::default()).await.unwrap().is_empty());
}

/// Whether any of the owner's attachments uses this stored file, as the original or as the preview.
async fn referenced(s: &Arc<dyn Store>, owner: &str, key: &str) -> bool {
    s.blob_keys(owner).await.unwrap().iter().any(|k| k == key)
}

fn accounts_for(s: &Arc<dyn Store>, admins: impl IntoIterator<Item = impl Into<String>>) -> (AccountService, Arc<MemBlobStore>) {
    let blobs = Arc::new(MemBlobStore::new());
    let records: Arc<dyn OwnerRecords> = s.clone();
    let data = Arc::new(OwnerPurger::new(records, blobs.clone()));
    let accounts: Arc<dyn AccountRecords> = s.clone();
    // a zero cache lifetime, so every call reads the stored record
    (AccountService::new(accounts, data).with_admins(admins).with_cache_ttl(Duration::ZERO), blobs)
}

/// Search contract: case-insensitive (Unicode too), each word is a prefix of a word in the note, all words must match
/// in any order, a match never starts mid-word, a blank query filters nothing, and no input is an error.
pub async fn search_contract(make: &Make) {
    let s = make();
    let mk = async |o: &str, b: &str| s.create(o, &NoteInput { body: b.into(), ..Default::default() }).await.unwrap().id;
    let report = mk("me", "Deadline for the Quarterly Report #work").await;
    let street = mk("me", "dead end street").await;
    let school = mk("me", "École élémentaire en été").await;
    let theirs = mk("you", "Deadline secret").await;
    let find = async |o: &str, q: &str| {
        let mut v: Vec<String> = s.list(o, &NoteQuery { q: Some(q.into()), ..Default::default() }).await.unwrap().into_iter().map(|n| n.id).collect();
        v.sort();
        v
    };
    let mut both = idv![report, street];
    both.sort();
    assert_eq!(find("me", "DEADLINE").await, idv![report], "case-insensitive");
    assert_eq!(find("me", "dead").await, both, "prefix of a word");
    assert!(find("me", "line").await.is_empty(), "never from the middle of a word");
    assert_eq!(find("me", "report dead").await, idv![report], "all words, any order");
    assert!(find("me", "dead zebra").await.is_empty(), "every word must match");
    assert_eq!(find("me", "ÉCOLE").await, idv![school], "case-insensitive beyond ASCII");
    assert_eq!(find("me", "   ").await.len(), 3, "a blank query filters nothing");
    for q in ["\"", "\"\"", "* OR (", "a\"b", "NEAR(", "-", "^x", "dead:", "AND", "'; DROP TABLE notes; --"] {
        s.list("me", &NoteQuery { q: Some(q.into()), ..Default::default() }).await.unwrap();
    }
    assert!(find("you", "street").await.is_empty(), "other owners' cards are never searched");
    assert_eq!(find("you", "dead").await, idv![theirs]);
    let tagged = s.list("me", &NoteQuery { q: Some("dead".into()), tag: Some("#Work".into()), ..Default::default() }).await.unwrap();
    assert_eq!(tagged.iter().map(|n| n.id.clone()).collect::<Vec<_>>(), idv![report], "search and tag filters combine");
}

/// Update semantics, as documented on `NoteInput`: an absent field is unchanged, a value of 0 or less (or an empty
/// repeat) clears it, and changing the reminder time re-arms a finished reminder while keeping the same time does not.
pub async fn update_semantics(make: &Make) {
    let s = make();
    let inp = |b: &str| NoteInput { body: b.into(), ..Default::default() };
    let n = s.create("me", &NoteInput { body: "a".into(), remind_at: Some(100), repeat: Some("weekly".into()), due_at: Some(50), ..Default::default() }).await.unwrap();
    let u = s.update("me", &n.id, &inp("b")).await.unwrap();
    assert_eq!((u.body.as_str(), u.remind_at, u.repeat.as_deref(), u.due_at, u.reminder_done), ("b", Some(100), Some("weekly"), Some(50), false));
    assert!(u.updated_at >= u.created_at);

    s.update("me", &n.id, &NoteInput { body: "b".into(), reminder_done: Some(true), ..Default::default() }).await.unwrap();
    let same = s.update("me", &n.id, &NoteInput { body: "b".into(), remind_at: Some(100), ..Default::default() }).await.unwrap();
    assert!(same.reminder_done, "the same time does not re-arm");
    let moved = s.update("me", &n.id, &NoteInput { body: "b".into(), remind_at: Some(200), ..Default::default() }).await.unwrap();
    assert!(!moved.reminder_done && moved.remind_at == Some(200), "a new time re-arms");

    let cleared = s.update("me", &n.id, &NoteInput { body: "c".into(), remind_at: Some(-5), due_at: Some(-1), repeat: Some(String::new()), ..Default::default() }).await.unwrap();
    assert_eq!((cleared.remind_at, cleared.due_at, cleared.repeat), (None, None, None));

    assert!(matches!(s.update("me", "7ZZZZZZZZZZZZZZZZZZZZZZZZZ", &inp("x")).await, Err(StoreError::NotFound)));
    assert!(matches!(s.update("you", &n.id, &inp("x")).await, Err(StoreError::NotFound)));
    assert_eq!(s.get("me", &n.id).await.unwrap().body, "c", "a refused update changes nothing");
}

/// Paging: the default page is 50, a page never exceeds 200, and pages follow one another without gaps or repeats,
/// newest card first.
pub async fn paging(make: &Make) {
    let s = make();
    let mut ids: Vec<String> = Vec::new();
    for i in 0..210 {
        ids.push(s.create("me", &NoteInput { body: format!("n{i}"), ..Default::default() }).await.unwrap().id);
    }
    let page = async |limit: Option<u32>, offset: Option<u32>| s.list("me", &NoteQuery { limit, offset, ..Default::default() }).await.unwrap();
    assert_eq!(page(None, None).await.len(), 50);
    assert_eq!(page(Some(1000), None).await.len(), 200);
    let mut seen = Vec::new();
    for offset in [0, 70, 140, 210] {
        seen.extend(page(Some(70), Some(offset)).await.into_iter().map(|n| n.id));
    }
    let newest_first: Vec<String> = ids.iter().rev().cloned().collect();
    assert_eq!(seen, newest_first);
    assert!(page(Some(10), Some(500)).await.is_empty());

    // cursor paging: same order, no gaps or repeats, and the last page has no cursor
    let mut got = Vec::new();
    let mut q = NoteQuery { limit: Some(70), ..Default::default() };
    let mut pages = 0;
    loop {
        let p = s.list_page("me", &q).await.unwrap();
        pages += 1;
        got.extend(p.notes.into_iter().map(|n| n.id));
        match p.next {
            Some(c) => q.after = Some(c),
            None => break,
        }
    }
    assert_eq!((got, pages), (newest_first.clone(), 3));
    let exact = s.list_page("me", &NoteQuery { limit: Some(200), ..Default::default() }).await.unwrap();
    assert!(exact.next.is_some(), "210 cards do not fit in one page of 200");
    assert!(s.list_page("me", &NoteQuery { limit: Some(200), after: exact.next.clone(), ..Default::default() }).await.unwrap().next.is_none());
    // a cursor survives changes: deleting the card it names and adding a new one does not skip or repeat other cards
    let first = s.list_page("me", &NoteQuery { limit: Some(5), ..Default::default() }).await.unwrap();
    let cursor = first.next.clone().unwrap();
    s.delete("me", &first.notes[4].id).await.unwrap();
    let added = s.create("me", &NoteInput { body: "late".into(), ..Default::default() }).await.unwrap();
    let second = s.list_page("me", &NoteQuery { limit: Some(5), after: Some(cursor), ..Default::default() }).await.unwrap();
    let expect: Vec<String> = newest_first[5..10].to_vec();
    assert_eq!(second.notes.iter().map(|n| n.id.clone()).collect::<Vec<_>>(), expect);
    assert!(!second.notes.iter().any(|n| n.id == added.id));
    // junk, and a cursor from the other list, are refused
    for bad in ["zz", "00", "7820312032"] {
        assert!(matches!(s.list_page("me", &NoteQuery { after: Some(bad.into()), ..Default::default() }).await, Err(StoreError::Invalid(_))), "{bad}");
    }
    assert!(matches!(
        s.list_page("me", &NoteQuery { reminders: Some(true), after: Some(first.next.unwrap()), ..Default::default() }).await,
        Err(StoreError::Invalid(_))
    ));
}

/// Cursor paging through open-todo cards (which sort first) and through reminders (soonest first).
pub async fn paging_groups(make: &Make) {
    let s = make();
    let (mut todo, mut plain): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for i in 0..4 {
        todo.push(s.create("me", &NoteInput { body: format!("- [ ] t{i}"), ..Default::default() }).await.unwrap().id);
    }
    for i in 0..4 {
        plain.push(s.create("me", &NoteInput { body: format!("p{i}"), ..Default::default() }).await.unwrap().id);
    }
    // the order itself is covered by manual_order_within_groups; here the pages must add up to one unpaged listing
    let want: Vec<String> = s.list("me", &NoteQuery::default()).await.unwrap().into_iter().map(|n| n.id).collect();
    assert_eq!(want.len(), 8);
    assert!(want[..4].iter().all(|id| todo.contains(id)) && want[4..].iter().all(|id| plain.contains(id)), "open todos come first");
    let walk = async |q0: NoteQuery| {
        let mut q = q0;
        let mut out = Vec::new();
        loop {
            let p = s.list_page("me", &q).await.unwrap();
            out.extend(p.notes.into_iter().map(|n| n.id));
            match p.next {
                Some(c) => q.after = Some(c),
                None => return out,
            }
        }
    };
    assert_eq!(walk(NoteQuery { limit: Some(3), ..Default::default() }).await, want);

    let mut r: Vec<String> = Vec::new();
    for at in [300, 100, 200, 100, 400] {
        r.push(s.create("me", &NoteInput { body: "r".into(), remind_at: Some(at), ..Default::default() }).await.unwrap().id);
    }
    let all = walk(NoteQuery { reminders: Some(true), limit: Some(2), ..Default::default() }).await;
    assert_eq!(all.len(), 5);
    let mut times: Vec<i64> = Vec::new();
    for id in &all {
        times.push(s.get("me", id).await.unwrap().remind_at.unwrap());
    }
    assert_eq!(times, vec![100, 100, 200, 300, 400]);
    let mut tie = vec![r[1].clone(), r[3].clone()];
    tie.sort();
    assert_eq!(all[..2].to_vec(), tie, "equal times order by id, and the cursor does not drop either");
}

fn new_attachment(key: &str) -> NewAttachment {
    NewAttachment { mime: "image/jpeg".into(), bytes: 10, width: Some(1), height: Some(1), duration_ms: None, name: None, sha256: "x".into(), file: BlobRef::from_stored(key) }
}

/// Card kind comes from content: reminder beats todo beats media beats note.
pub async fn card_kinds(make: &Make) {
    let s = make();
    let mk = async |b: &str, remind: Option<i64>| s.create("me", &NoteInput { body: b.into(), remind_at: remind, ..Default::default() }).await.unwrap();
    assert_eq!(mk("plain", None).await.kind, "note");
    assert_eq!(mk("- [ ] a", None).await.kind, "todo");
    assert_eq!(mk("- [x] done already", None).await.kind, "todo", "a finished checklist is still a todo card");
    assert_eq!(mk("call", Some(100)).await.kind, "reminder");
    assert_eq!(mk("- [ ] a", Some(100)).await.kind, "reminder");
    let with_file = async |b: &str, remind: Option<i64>, key: &str| {
        let n = mk(b, remind).await;
        s.add_attachment("me", &n.id, &new_attachment(key)).await.unwrap();
        s.get("me", &n.id).await.unwrap().kind
    };
    assert_eq!(with_file("pic", None, "k1").await, "media");
    assert_eq!(with_file("- [ ] a", None, "k2").await, "todo");
    assert_eq!(with_file("call", Some(100), "k3").await, "reminder");
}

/// A card holds at most `MAX_ATTACHMENTS_PER_NOTE` files. Going over is a client error (`Invalid`), not a server fault,
/// and removing one makes room again.
pub async fn attachment_cap(make: &Make) {
    let s = make();
    let n = s.create("me", &NoteInput { body: "many".into(), ..Default::default() }).await.unwrap();
    let first = s.add_attachment("me", &n.id, &new_attachment("k0")).await.unwrap();
    for i in 1..MAX_ATTACHMENTS_PER_NOTE {
        s.add_attachment("me", &n.id, &new_attachment(&format!("k{i}"))).await.unwrap();
    }
    assert!(matches!(s.add_attachment("me", &n.id, &new_attachment("over")).await, Err(StoreError::Invalid(_))));
    assert!(!referenced(&s, "me", "over").await);
    s.delete_attachment("me", &first.id).await.unwrap();
    s.add_attachment("me", &n.id, &new_attachment("again")).await.unwrap();
    let other = s.create("me", &NoteInput { body: "other card".into(), ..Default::default() }).await.unwrap();
    s.add_attachment("me", &other.id, &new_attachment("k-other")).await.unwrap();
}

/// Someone else's card is `NotFound` for every operation, whatever else is wrong with the request. Ownership is checked
/// first, so a refusal never reveals whether the card exists or whether the arguments were valid.
pub async fn ownership_is_checked_first(make: &Make) {
    let s = make();
    let inp = |b: &str| NoteInput { body: b.into(), ..Default::default() };
    let a = s.create("me", &inp("a")).await.unwrap().id;
    let b = s.create("me", &inp("b")).await.unwrap().id;
    let nf = |r: Result<()>, what: &str| assert!(matches!(r, Err(StoreError::NotFound)), "{what}");
    nf(s.move_note("you", &a, None, None).await.map(|_| ()), "move without neighbours");
    nf(s.move_note("you", &a, Some(&a), None).await.map(|_| ()), "move next to itself");
    nf(s.move_note("you", &a, Some(&b), Some(&b)).await.map(|_| ()), "move between swapped neighbours");
    nf(s.get("you", &a).await.map(|_| ()), "get");
    nf(s.update("you", &a, &inp("")).await.map(|_| ()), "update with an empty body");
    nf(s.delete("you", &a).await, "delete");
    nf(s.add_attachment("you", &a, &new_attachment("k")).await.map(|_| ()), "attach");
    nf(s.get("me", "7ZZZZZZZZZZZZZZZZZZZZZZZZZ").await.map(|_| ()), "a card that does not exist");
    assert_eq!(s.list("me", &NoteQuery::default()).await.unwrap().len(), 2);
}

/// A user may have at most `MAX_RULES` auto-tag rules. Going over is a client error (`Invalid`), and deleting one
/// makes room.
pub async fn rule_cap(make: &Make) {
    let s = make();
    let first = s.add_rule("me", "k0", "t0").await.unwrap();
    for i in 1..chuck_data::service::MAX_RULES {
        s.add_rule("me", &format!("k{i}"), "t").await.unwrap();
    }
    assert!(matches!(s.add_rule("me", "over", "t").await, Err(StoreError::Invalid(_))));
    assert_eq!(s.rules("me").await.unwrap().len(), chuck_data::service::MAX_RULES);
    s.add_rule("you", "mine", "t").await.unwrap();
    s.delete_rule("me", &first.id).await.unwrap();
    s.add_rule("me", "again", "t").await.unwrap();
}

/// Ids are text of one fixed shape, made by the service, in creation order, and never reused, not even after deleting the
/// newest card. An id of any other shape names nothing: every operation that takes one answers `NotFound`, never a different
/// error that would tell a caller what the store looks like inside.
pub async fn ids_are_opaque_and_never_reused(make: &Make) {
    let s = make();
    let inp = |b: &str| NoteInput { body: b.into(), ..Default::default() };
    let a = s.create("me", &inp("a")).await.unwrap();
    let b = s.create("me", &inp("b")).await.unwrap();
    let c = s.create("me", &inp("c")).await.unwrap();
    assert!([&a.id, &b.id, &c.id].iter().all(|i| chuck_core::domain::id::is_valid(i)), "{}", a.id);
    assert!(a.id < b.id && b.id < c.id, "ids made later sort later");
    s.delete("me", &c.id).await.unwrap();
    let d = s.create("me", &inp("d")).await.unwrap();
    assert!(d.id != c.id && d.id > c.id, "the newest id is not handed out again");
    let rule = s.add_rule("me", "x", "y").await.unwrap();
    let att = s.add_attachment("me", &a.id, &new_attachment("k1")).await.unwrap();
    assert!(chuck_core::domain::id::is_valid(&rule.id) && chuck_core::domain::id::is_valid(&att.id) && att.note_id == a.id);

    let long = "A".repeat(500);
    for bad in ["", "1", "42", "not-an-id", "../../etc/passwd", "01ARZ3NDEKTSV4RRFFQ69G5FA", "01arz3ndektsv4rrffq69g5fav", long.as_str()] {
        let nf = |r: Result<()>, what: &str| assert!(matches!(r, Err(StoreError::NotFound)), "{what} with id {bad:?}");
        nf(s.get("me", bad).await.map(|_| ()), "get");
        nf(s.update("me", bad, &inp("x")).await.map(|_| ()), "update");
        nf(s.delete("me", bad).await, "delete");
        nf(s.move_note("me", bad, Some(&a.id), None).await.map(|_| ()), "move");
        nf(s.move_note("me", &a.id, Some(bad), None).await.map(|_| ()), "move next to");
        nf(s.add_attachment("me", bad, &new_attachment("kx")).await.map(|_| ()), "attach");
        nf(s.attachment("me", bad).await.map(|_| ()), "attachment");
        nf(s.set_attachment_thumb("me", bad, &BlobRef::from_stored("t")).await.map(|_| ()), "preview");
        nf(s.delete_attachment("me", bad).await.map(|_| ()), "delete attachment");
        nf(s.delete_rule("me", bad).await, "delete rule");
    }
    assert_eq!(s.list("me", &NoteQuery::default()).await.unwrap().len(), 3, "nothing was changed by any of them");
}

fn target(channel: &str, key: &str, data: &str) -> Target {
    Target { channel: channel.into(), key: key.into(), data: data.into(), tz: "Europe/London".into() }
}

/// Notification targets, which reminders are due for someone who can be reached, the claim that stops two handlers
/// delivering one reminder, and server settings.
pub async fn notify_records(make: &Make) {
    let s = make();
    // targets: replaced by key, kept per owner and channel, removable
    assert!(s.targets("me").await.unwrap().is_empty());
    s.put_target("me", &target("webpush", "https://push/1", "{\"a\":1}")).await.unwrap();
    s.put_target("me", &target("webpush", "https://push/2", "{}")).await.unwrap();
    s.put_target("me", &target("webpush", "https://push/1", "{\"a\":2}")).await.unwrap();
    s.put_target("me", &target("email", "https://push/1", "{}")).await.unwrap();
    s.put_target("you", &target("webpush", "https://push/1", "{\"a\":9}")).await.unwrap();
    let mine = s.targets("me").await.unwrap();
    assert_eq!(mine.len(), 3, "same channel and key replaces; another channel with that key is separate");
    assert_eq!(mine.iter().find(|t| t.channel == "webpush" && t.key == "https://push/1").unwrap().data, "{\"a\":2}");
    assert_eq!(s.targets("you").await.unwrap()[0].data, "{\"a\":9}");
    assert!(!s.delete_target("me", "webpush", "nope").await.unwrap());
    assert!(!s.delete_target("you", "email", "https://push/1").await.unwrap(), "not someone else's");
    assert!(s.delete_target("me", "email", "https://push/1").await.unwrap());
    assert_eq!(s.targets("me").await.unwrap().len(), 2);

    // due reminders: only for owners with a target; not future, not done
    let mk = async |o: &str, body: &str, at: i64, repeat: &str| {
        s.create(o, &NoteInput { body: body.into(), remind_at: Some(at), repeat: Some(repeat.into()), ..Default::default() }).await.unwrap()
    };
    let lonely = mk("nobody", "no target", 100, "").await;
    let a = mk("me", "late", 300, "").await;
    let b = mk("me", "earlier", 200, "daily").await;
    let _future = mk("me", "future", 5000, "").await;
    let done = mk("me", "done", 150, "").await;
    s.update("me", &done.id, &NoteInput { body: "done".into(), reminder_done: Some(true), ..Default::default() }).await.unwrap();
    let due = s.due_reminders(1000, 10).await.unwrap();
    let ids: Vec<&str> = due.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, vec![b.id.as_str(), a.id.as_str()], "soonest first; not the future, finished or unreachable ones");
    assert!(!ids.contains(&lonely.id.as_str()), "an owner nobody can reach is not listed");
    assert!(!ids.contains(&done.id.as_str()));
    assert_eq!((due[0].remind_at, due[0].repeat.as_deref(), due[0].owner.as_str()), (200, Some("daily"), "me"));
    assert_eq!(due[1].repeat, None, "an empty repeat is none");
    assert_eq!(s.due_reminders(1000, 1).await.unwrap().len(), 1);
    assert_eq!(s.due_reminders(250, 10).await.unwrap().len(), 1, "only what is due by then");

    // the claim: succeeds once; wrong owner, wrong time and finished reminders are refused
    assert!(!s.advance_reminder("you", &b.id, 200, 300, false, 1000).await.unwrap());
    assert!(!s.advance_reminder("me", &b.id, 199, 300, false, 1000).await.unwrap());
    assert!(s.advance_reminder("me", &b.id, 200, 86_600, false, 1000).await.unwrap());
    assert!(!s.advance_reminder("me", &b.id, 200, 86_600, false, 1000).await.unwrap(), "the second claim loses");
    let moved = s.get("me", &b.id).await.unwrap();
    assert_eq!((moved.remind_at, moved.reminder_done), (Some(86_600), false));
    assert!(s.advance_reminder("me", &a.id, 300, 300, true, 1000).await.unwrap());
    assert!(s.get("me", &a.id).await.unwrap().reminder_done);
    assert!(s.due_reminders(1000, 10).await.unwrap().iter().all(|d| d.id != a.id && d.id != b.id));

    // settings: the first value wins, and racing callers agree
    assert_eq!(s.setting_or_init("k", "first".into()).await.unwrap(), "first");
    assert_eq!(s.setting_or_init("k", "second".into()).await.unwrap(), "first");

    // deleting an account's data takes its targets with it
    s.purge_rows("me").await.unwrap();
    assert!(s.targets("me").await.unwrap().is_empty());
    assert_eq!(s.targets("you").await.unwrap().len(), 1);
}

fn link(id: &str, image: Option<&str>) -> LinkPreview {
    LinkPreview {
        id: id.into(),
        url: format!("https://example.com/{id}"),
        title: Some("A page".into()),
        description: None,
        site: Some("example.com".into()),
        image: image.map(BlobRef::from_stored),
        image_width: image.map(|_| 1200),
        image_height: image.map(|_| 630),
        ok: true,
        fetched_at: 100,
    }
}

/// Link previews: kept per owner, replaced by id, their pictures count as files in use, and deleting an account removes them.
pub async fn link_records(make: &Make) {
    let s = make();
    assert_eq!(s.get_link("me", "a").await.unwrap(), None);
    s.put_link("me", &link("a", Some("me/pic1"))).await.unwrap();
    s.put_link("you", &link("a", None)).await.unwrap();
    assert_eq!(s.get_link("me", "a").await.unwrap(), Some(link("a", Some("me/pic1"))));
    assert_eq!(s.get_link("you", "a").await.unwrap().unwrap().image, None, "the same link is a separate record per owner");
    assert_eq!(s.get_link("them", "a").await.unwrap(), None);

    // replacing keeps one record, with the new values
    let mut failed = link("a", None);
    failed.ok = false;
    failed.title = None;
    failed.fetched_at = 200;
    s.put_link("me", &failed).await.unwrap();
    assert_eq!(s.get_link("me", "a").await.unwrap(), Some(failed));
    s.put_link("me", &link("a", Some("me/pic2"))).await.unwrap();

    // pictures are files in use, for the sweeper and for deleting an account
    s.put_link("me", &link("b", Some("me/pic3"))).await.unwrap();
    let mine = s.blob_keys("me").await.unwrap();
    assert!(mine.contains(&"me/pic2".to_string()) && mine.contains(&"me/pic3".to_string()), "{mine:?}");
    assert!(!mine.contains(&"me/pic1".to_string()), "the replaced picture is no longer used");
    let all = s.all_blob_keys().await.unwrap();
    assert!(all.contains(&"me/pic2".to_string()) && all.contains(&"me/pic3".to_string()), "{all:?}");
    assert!(s.blob_keys("you").await.unwrap().is_empty());

    s.purge_rows("me").await.unwrap();
    assert_eq!(s.get_link("me", "a").await.unwrap(), None);
    assert!(s.blob_keys("me").await.unwrap().is_empty());
    assert!(s.get_link("you", "a").await.unwrap().is_some(), "other owners keep theirs");
}
