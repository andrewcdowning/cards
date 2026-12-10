//! The reminder dispatcher: who is told, when a reminder moves on, and what happens when delivery goes wrong. Uses the
//! in-memory backend and a scripted channel, so no network is involved.

use cards::control::Store;
use cards::admin::reminders::{ReminderDispatcher, TickReport, RETRY_SECS};
use cards_data::notify::{Channel, DeliveryError, Message, NotifyRecords, Target};
use cards_data::store::{Note, NoteInput, NoteStore};
use cards_testkit::mem::MemStore;
use std::sync::{Arc, Mutex};

/// Answers each delivery from a script (the last answer repeats) and remembers what it was asked to send.
struct Scripted {
    name: &'static str,
    answers: Mutex<Vec<Result<(), DeliveryError>>>,
    sent: Mutex<Vec<(String, Message)>>,
}

impl Scripted {
    fn new(name: &'static str, answers: Vec<Result<(), DeliveryError>>) -> Arc<Self> {
        Arc::new(Self { name, answers: Mutex::new(answers), sent: Mutex::new(Vec::new()) })
    }
    fn sent(&self) -> Vec<(String, Message)> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Channel for Scripted {
    fn name(&self) -> &'static str {
        self.name
    }
    async fn deliver(&self, t: &Target, m: &Message) -> Result<(), DeliveryError> {
        self.sent.lock().unwrap().push((t.key.clone(), m.clone()));
        let mut a = self.answers.lock().unwrap();
        if a.len() > 1 { a.remove(0) } else { a[0].clone() }
    }
}

const NOW: i64 = 1_000_000;

fn setup(ch: &Arc<Scripted>) -> (Arc<MemStore>, ReminderDispatcher) {
    let store = Arc::new(MemStore::new());
    let records: Arc<dyn NotifyRecords> = store.clone();
    let d = ReminderDispatcher::new(records, vec![ch.clone() as Arc<dyn Channel>]).with_clock(|| NOW);
    (store, d)
}

fn target(channel: &str, key: &str, tz: &str) -> Target {
    Target { channel: channel.into(), key: key.into(), data: "{}".into(), tz: tz.into() }
}

async fn reminder(s: &MemStore, body: &str, at: i64, repeat: &str) -> Note {
    s.create("me", &NoteInput { body: body.into(), remind_at: Some(at), repeat: Some(repeat.into()), ..Default::default() }).await.unwrap()
}

#[tokio::test]
async fn someone_with_no_target_is_left_to_the_open_page() {
    let ch = Scripted::new("test", vec![Ok(())]);
    let (s, d) = setup(&ch);
    let n = reminder(&s, "call", NOW - 10, "").await;
    assert_eq!(d.tick().await.unwrap(), TickReport::default());
    assert!(ch.sent().is_empty());
    let n = s.get("me", &n.id).await.unwrap();
    assert_eq!((n.remind_at, n.reminder_done), (Some(NOW - 10), false));
}

#[tokio::test]
async fn a_one_off_reminder_is_delivered_once_and_finished() {
    let ch = Scripted::new("test", vec![Ok(())]);
    let (s, d) = setup(&ch);
    s.put_target("me", &target("test", "phone", "UTC")).await.unwrap();
    let n = reminder(&s, "  call   the\nplumber ", NOW - 10, "").await;
    let r = d.tick().await.unwrap();
    assert_eq!((r.due, r.delivered, r.moved_on, r.left), (1, 1, 1, 0));
    let sent = ch.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!((sent[0].0.as_str(), sent[0].1.id.as_str(), sent[0].1.title.as_str(), sent[0].1.body.as_str()), ("phone", n.id.as_str(), "Reminder", "call the plumber"));
    assert!(s.get("me", &n.id).await.unwrap().reminder_done);
    assert_eq!(d.tick().await.unwrap(), TickReport::default(), "nothing more to say");
    assert_eq!(ch.sent().len(), 1);
}

#[tokio::test]
async fn a_long_reminder_is_cut_like_the_pages_own_alert() {
    let ch = Scripted::new("test", vec![Ok(())]);
    let (s, d) = setup(&ch);
    s.put_target("me", &target("test", "phone", "UTC")).await.unwrap();
    reminder(&s, &"x".repeat(500), NOW - 1, "").await;
    d.tick().await.unwrap();
    assert_eq!(ch.sent()[0].1.body.chars().count(), 140);
}

#[tokio::test]
async fn a_repeating_reminder_moves_to_the_next_time_in_the_owners_zone_across_a_clock_change() {
    use chrono::TimeZone;
    let tz: chrono_tz::Tz = "Europe/London".parse().unwrap();
    let at = tz.with_ymd_and_hms(2026, 3, 28, 8, 0, 0).unwrap().timestamp(); // the day before the clocks go forward
    let now = at + 30;
    let ch = Scripted::new("test", vec![Ok(())]);
    let store = Arc::new(MemStore::new());
    let records: Arc<dyn NotifyRecords> = store.clone();
    let d = ReminderDispatcher::new(records, vec![ch.clone() as Arc<dyn Channel>]).with_clock(move || now);
    store.put_target("me", &target("test", "phone", "Europe/London")).await.unwrap();
    let n = reminder(&store, "standup", at, "daily").await;
    d.tick().await.unwrap();
    let after = store.get("me", &n.id).await.unwrap();
    assert_eq!(after.remind_at, Some(tz.with_ymd_and_hms(2026, 3, 29, 8, 0, 0).unwrap().timestamp()));
    assert_eq!(after.remind_at.unwrap() - at, 23 * 3600, "8am local both days, so 23 hours apart");
    assert!(!after.reminder_done);
}

#[tokio::test]
async fn a_missing_or_unknown_zone_means_utc() {
    let ch = Scripted::new("test", vec![Ok(())]);
    let (s, d) = setup(&ch);
    s.put_target("me", &target("test", "phone", "Mars/Olympus")).await.unwrap();
    let n = reminder(&s, "x", NOW - 100, "daily").await;
    d.tick().await.unwrap();
    assert_eq!(s.get("me", &n.id).await.unwrap().remind_at, Some(NOW - 100 + 86_400));
}

#[tokio::test]
async fn an_unknown_repeat_finishes_instead_of_repeating_every_tick() {
    let ch = Scripted::new("test", vec![Ok(())]);
    let (s, d) = setup(&ch);
    s.put_target("me", &target("test", "phone", "UTC")).await.unwrap();
    let n = reminder(&s, "x", NOW - 100, "hourly").await;
    d.tick().await.unwrap();
    assert!(s.get("me", &n.id).await.unwrap().reminder_done);
    d.tick().await.unwrap();
    assert_eq!(ch.sent().len(), 1);
}

#[tokio::test]
async fn a_gone_target_is_forgotten_and_the_reminder_is_left_for_the_page() {
    let ch = Scripted::new("test", vec![Err(DeliveryError::Gone)]);
    let (s, d) = setup(&ch);
    s.put_target("me", &target("test", "old-phone", "UTC")).await.unwrap();
    let n = reminder(&s, "x", NOW - 10, "").await;
    let r = d.tick().await.unwrap();
    assert_eq!((r.delivered, r.moved_on, r.left, r.targets_removed), (0, 0, 1, 1));
    assert!(s.targets("me").await.unwrap().is_empty());
    let n = s.get("me", &n.id).await.unwrap();
    assert!(!n.reminder_done && n.remind_at == Some(NOW - 10));
    assert_eq!(d.tick().await.unwrap(), TickReport::default(), "no target now, so the dispatcher leaves it to the page");
}

#[tokio::test]
async fn a_temporary_failure_is_retried_and_then_given_up_on() {
    let ch = Scripted::new("test", vec![Err(DeliveryError::Retry("busy".into()))]);
    let (s, d) = setup(&ch);
    s.put_target("me", &target("test", "phone", "UTC")).await.unwrap();
    let n = reminder(&s, "x", NOW - 10, "").await;
    assert_eq!(d.tick().await.unwrap().left, 1);
    assert_eq!(d.tick().await.unwrap().left, 1, "still due, so tried again");
    assert_eq!(ch.sent().len(), 2);
    assert!(!s.get("me", &n.id).await.unwrap().reminder_done);

    // an hour overdue: stop trying
    let records: Arc<dyn NotifyRecords> = s.clone();
    let later = ReminderDispatcher::new(records, vec![ch.clone() as Arc<dyn Channel>]).with_clock(|| NOW - 10 + RETRY_SECS);
    let r = later.tick().await.unwrap();
    assert_eq!((r.delivered, r.moved_on), (0, 1));
    assert!(s.get("me", &n.id).await.unwrap().reminder_done);
}

#[tokio::test]
async fn one_working_target_is_enough_and_a_failing_one_does_not_stop_it() {
    let ch = Scripted::new("test", vec![Err(DeliveryError::Failed("refused".into())), Ok(())]);
    let (s, d) = setup(&ch);
    s.put_target("me", &target("test", "a", "UTC")).await.unwrap();
    s.put_target("me", &target("test", "b", "UTC")).await.unwrap();
    let n = reminder(&s, "x", NOW - 10, "").await;
    let r = d.tick().await.unwrap();
    assert_eq!((r.delivered, r.moved_on), (1, 1));
    assert_eq!(ch.sent().len(), 2, "both were tried");
    assert!(s.get("me", &n.id).await.unwrap().reminder_done);
}

#[tokio::test]
async fn a_target_for_a_channel_this_server_does_not_run_is_ignored() {
    let ch = Scripted::new("test", vec![Ok(())]);
    let (s, d) = setup(&ch);
    s.put_target("me", &target("email", "me@example.com", "UTC")).await.unwrap();
    let n = reminder(&s, "x", NOW - 10, "").await;
    let r = d.tick().await.unwrap();
    assert_eq!((r.due, r.delivered, r.moved_on, r.left), (1, 0, 0, 1));
    assert!(!s.get("me", &n.id).await.unwrap().reminder_done, "the page can still tell them");
}

#[tokio::test]
async fn people_are_only_told_about_their_own_reminders() {
    let ch = Scripted::new("test", vec![Ok(())]);
    let (s, d) = setup(&ch);
    s.put_target("me", &target("test", "my-phone", "UTC")).await.unwrap();
    s.create("you", &NoteInput { body: "secret".into(), remind_at: Some(NOW - 10), ..Default::default() }).await.unwrap();
    reminder(&s, "mine", NOW - 10, "").await;
    d.tick().await.unwrap();
    let sent = ch.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1.body, "mine");
}

#[tokio::test]
async fn the_store_bound_includes_notifications() {
    // a backend that cannot store targets would not compile as a Store
    fn needs_store(_: &dyn Store) {}
    needs_store(&MemStore::new());
}
