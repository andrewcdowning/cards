//! Chuck's storage on Amazon DynamoDB: one table, one partition per owner. See `docs/specs/dynamodb.md` for the design and
//! its limits.
//!
//! Items (`pk`, `sk`):
//!
//! | pk | sk | what |
//! | --- | --- | --- |
//! | `O#<owner>` | `N#<id>` | a card (with its tags) |
//! | `O#<owner>` | `A#<id>` | a file on a card |
//! | `O#<owner>` | `R#<id>` | an auto-tag rule |
//! | `O#<owner>` | `F#<id>` | one accepted or dismissed tag suggestion |
//! | `O#<owner>` | `T#<channel>#<hash of key>` | somewhere to send reminders |
//! | `O#<owner>` | `L#<id>` | a preview of a linked web page |
//! | `O#<owner>` | `V` | the owner's revision (`rev`, for safe concurrent writes) and text version (`tv`, for tag models) |
//! | `U` | `<id>` | an account |
//! | `S` | `<key>` | a server setting |
//!
//! Two sparse indexes: `due` holds only cards with a pending reminder (`due_pk` = `DUE`, `due_sk` = time and id), which is how
//! the reminder sender finds what is due without reading every card; `files` holds only attachments, which is how the
//! sweeper finds every file in use.
//!
//! A unit of work loads the owner's cards, files and rules into a `WorkingSet`, answers every question from it, and on commit
//! writes back only what changed, in one `TransactWriteItems` guarded by the owner's revision. Within one process units of
//! work for the same owner take turns (an async lock per owner); across processes the revision check turns a lost race into
//! a `Conflict` (HTTP 409) instead of a silent overwrite.

use async_trait::async_trait;
use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, Delete, DeleteRequest, GlobalSecondaryIndex, KeySchemaElement, KeyType, Projection,
    ProjectionType, Put, ScalarAttributeType, TableStatus, TransactWriteItem, Update, WriteRequest,
};
use aws_sdk_dynamodb::Client;
use chuck_control::{AccountRecords, OwnerRecords, Usage};
use chuck_data::blob::BlobRef;
use chuck_data::links::{LinkPreview, LinkRecords};
use chuck_data::notify::{DueReminder, NotifyRecords, Target};
use chuck_data::records::{AttachmentRecord, NoteRecord, NoteRecords, RecordQuery, RecordTx};
use chuck_data::service::HasRecords;
use chuck_data::store::*;
use chuck_data::tagmodel::{FeedbackCount, HasTagModel, ModelCache, TagModelService, TagSource};
use chuck_data::working_set::WorkingSet;
use chuck_core::domain::order::Slot;
use chuck_core::domain::schedule::Schedule;
use futures_util::lock::{Mutex as AsyncMutex, OwnedMutexGuard};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

type Item = HashMap<String, AttributeValue>;

/// Most items one unit of work may change: DynamoDB's limit for one transaction is 100, and one goes to the owner's revision.
pub const MAX_CHANGES: usize = 99;

/// How to reach the table.
#[derive(Debug, Clone)]
pub struct DynamoConfig {
    pub table: String,
    /// Another endpoint (DynamoDB Local, for tests). Credentials are then fixed test values unless the environment has some.
    pub endpoint: Option<String>,
    /// Create the table (with its indexes) if it does not exist.
    pub create_table: bool,
    /// Put in front of every partition key, so several independent stores can share one table (tests do this). Usually empty.
    pub namespace: String,
}

impl DynamoConfig {
    /// `CHUCK_DYNAMODB_TABLE` (required), `CHUCK_DYNAMODB_ENDPOINT`, `CHUCK_DYNAMODB_CREATE=1`. The region and credentials come
    /// from the usual AWS settings (`AWS_REGION`, `AWS_PROFILE`, an instance or function role, ...).
    pub fn from_env() -> std::result::Result<DynamoConfig, String> {
        let table = std::env::var("CHUCK_DYNAMODB_TABLE").ok().filter(|t| !t.is_empty()).ok_or("set CHUCK_DYNAMODB_TABLE to the table's name")?;
        Ok(DynamoConfig {
            table,
            endpoint: std::env::var("CHUCK_DYNAMODB_ENDPOINT").ok().filter(|e| !e.is_empty()),
            create_table: std::env::var("CHUCK_DYNAMODB_CREATE").as_deref() == Ok("1"),
            namespace: String::new(),
        })
    }
}

struct Inner {
    config: DynamoConfig,
    keys: Keys,
    /// Made on first use: building an AWS client reads configuration asynchronously.
    client: AsyncMutex<Option<Client>>,
    /// One lock per owner: units of work for the same owner in this process take turns.
    owner_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

pub struct DynamoStore {
    inner: Arc<Inner>,
    models: ModelCache,
}

fn other(what: &str, e: impl std::fmt::Display) -> StoreError {
    StoreError::Other(format!("dynamodb {what}: {e}"))
}

/// The full error text, which the SDK's display form leaves out.
fn sdk(what: &str, e: impl std::error::Error) -> StoreError {
    let mut text = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        text.push_str(": ");
        text.push_str(&s.to_string());
        src = s.source();
    }
    other(what, text)
}

impl DynamoStore {
    pub fn new(config: DynamoConfig) -> DynamoStore {
        DynamoStore {
            inner: Arc::new(Inner { keys: Keys { ns: config.namespace.clone() }, config, client: AsyncMutex::new(None), owner_locks: Mutex::new(HashMap::new()) }),
            models: ModelCache::default(),
        }
    }

    pub fn table(&self) -> &str {
        &self.inner.config.table
    }

    async fn client(&self) -> Result<Client> {
        self.inner.client().await
    }

    /// Deletes the table and everything in it. For tests and for tearing down a trial.
    pub async fn delete_table(&self) -> Result<()> {
        let c = self.client().await?;
        c.delete_table().table_name(self.table()).send().await.map_err(|e| sdk("delete table", e))?;
        Ok(())
    }
}

impl Inner {
    async fn client(&self) -> Result<Client> {
        let mut slot = self.client.lock().await;
        if let Some(c) = slot.as_ref() {
            return Ok(c.clone());
        }
        let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
        if let Some(ep) = &self.config.endpoint {
            loader = loader.endpoint_url(ep);
            if std::env::var("AWS_ACCESS_KEY_ID").is_err() {
                loader = loader.credentials_provider(aws_sdk_dynamodb::config::Credentials::new("local", "local", None, None, "chuck-local"));
            }
            if std::env::var("AWS_REGION").is_err() && std::env::var("AWS_DEFAULT_REGION").is_err() {
                loader = loader.region(aws_config::Region::new("us-east-1"));
            }
        }
        let client = Client::new(&loader.load().await);
        if self.config.create_table {
            ensure_table(&client, &self.config.table).await?;
        }
        *slot = Some(client.clone());
        Ok(client)
    }

    fn owner_lock(&self, owner: &str) -> Arc<AsyncMutex<()>> {
        chuck_core::sync::lock(&self.owner_locks).entry(owner.to_string()).or_insert_with(|| Arc::new(AsyncMutex::new(()))).clone()
    }
}

/// Creates the table and its two indexes if they are missing, and waits until it can be used.
async fn ensure_table(c: &Client, table: &str) -> Result<()> {
    let exists = c.describe_table().table_name(table).send().await.is_ok();
    if !exists {
        let attr = |n: &str| AttributeDefinition::builder().attribute_name(n).attribute_type(ScalarAttributeType::S).build().map_err(|e| other("table", e));
        let key = |n: &str, t: KeyType| KeySchemaElement::builder().attribute_name(n).key_type(t).build().map_err(|e| other("table", e));
        let due = GlobalSecondaryIndex::builder()
            .index_name("due")
            .key_schema(key("due_pk", KeyType::Hash)?)
            .key_schema(key("due_sk", KeyType::Range)?)
            .projection(Projection::builder().projection_type(ProjectionType::All).build())
            .build()
            .map_err(|e| other("table", e))?;
        let files = GlobalSecondaryIndex::builder()
            .index_name("files")
            .key_schema(key("file_pk", KeyType::Hash)?)
            .key_schema(key("file_sk", KeyType::Range)?)
            .projection(Projection::builder().projection_type(ProjectionType::Include).non_key_attributes("blob_key").non_key_attributes("thumb_key").build())
            .build()
            .map_err(|e| other("table", e))?;
        let made = c
            .create_table()
            .table_name(table)
            .billing_mode(BillingMode::PayPerRequest)
            .attribute_definitions(attr("pk")?)
            .attribute_definitions(attr("sk")?)
            .attribute_definitions(attr("due_pk")?)
            .attribute_definitions(attr("due_sk")?)
            .attribute_definitions(attr("file_pk")?)
            .attribute_definitions(attr("file_sk")?)
            .key_schema(key("pk", KeyType::Hash)?)
            .key_schema(key("sk", KeyType::Range)?)
            .global_secondary_indexes(due)
            .global_secondary_indexes(files)
            .send()
            .await;
        if let Err(e) = made {
            // someone else may have created it at the same moment
            if c.describe_table().table_name(table).send().await.is_err() {
                return Err(sdk("create table", e));
            }
        }
    }
    for _ in 0..120 {
        let d = c.describe_table().table_name(table).send().await.map_err(|e| sdk("describe table", e))?;
        let t = d.table();
        let ready = t.and_then(|t| t.table_status()) == Some(&TableStatus::Active)
            && t.map(|t| t.global_secondary_indexes().iter().all(|g| g.index_status() == Some(&aws_sdk_dynamodb::types::IndexStatus::Active))).unwrap_or(false);
        if ready {
            return Ok(());
        }
        futures_timer(std::time::Duration::from_secs(1)).await;
    }
    Err(other("create table", "the table did not become active within two minutes"))
}

/// A sleep that needs no runtime of our own.
async fn futures_timer(d: std::time::Duration) {
    let _ = chuck_core::blocking::run(move || std::thread::sleep(d)).await;
}

// ---------------------------------------------------------------- item conversion

fn s(v: impl Into<String>) -> AttributeValue {
    AttributeValue::S(v.into())
}

fn n(v: i64) -> AttributeValue {
    AttributeValue::N(v.to_string())
}

fn get_s(i: &Item, k: &str) -> Option<String> {
    match i.get(k) {
        Some(AttributeValue::S(v)) => Some(v.clone()),
        _ => None,
    }
}

fn get_n(i: &Item, k: &str) -> Option<i64> {
    match i.get(k) {
        Some(AttributeValue::N(v)) => v.parse().ok(),
        _ => None,
    }
}

fn get_bool(i: &Item, k: &str) -> bool {
    matches!(i.get(k), Some(AttributeValue::Bool(true)))
}

fn req_s(i: &Item, k: &str) -> Result<String> {
    get_s(i, k).ok_or_else(|| other("read", format!("an item has no `{k}`")))
}

fn opt_n(item: &mut Item, k: &str, v: Option<i64>) {
    if let Some(v) = v {
        item.insert(k.into(), n(v));
    }
}

fn opt_s(item: &mut Item, k: &str, v: &Option<String>) {
    if let Some(v) = v {
        item.insert(k.into(), s(v.clone()));
    }
}

/// Partition keys, all behind the store's namespace.
#[derive(Clone)]
struct Keys {
    ns: String,
}

impl Keys {
    fn owner(&self, owner: &str) -> String {
        format!("{}O#{owner}", self.ns)
    }
    fn owner_of<'a>(&self, pk: &'a str) -> Option<&'a str> {
        pk.strip_prefix(self.ns.as_str())?.strip_prefix("O#")
    }
    fn accounts(&self) -> String {
        format!("{}U", self.ns)
    }
    fn settings(&self) -> String {
        format!("{}S", self.ns)
    }
    fn due(&self) -> String {
        format!("{}DUE", self.ns)
    }
    fn files(&self) -> String {
        format!("{}FILES", self.ns)
    }
}

/// A due reminder sorts by time, then id. Times are positive (the service refuses others), so zero padding keeps the order.
fn due_sk(at: i64, id: &str) -> String {
    format!("{:020}#{id}", at.max(0))
}

fn note_item(k: &Keys, owner: &str, r: &NoteRecord) -> Item {
    let mut i = Item::new();
    i.insert("pk".into(), s(k.owner(owner)));
    i.insert("sk".into(), s(format!("N#{}", r.id)));
    i.insert("id".into(), s(r.id.clone()));
    i.insert("body".into(), s(r.body.clone()));
    i.insert("created_at".into(), n(r.created_at));
    i.insert("updated_at".into(), n(r.updated_at));
    opt_n(&mut i, "remind_at", r.schedule.remind_at);
    opt_s(&mut i, "repeat", &r.schedule.repeat);
    i.insert("reminder_done".into(), AttributeValue::Bool(r.schedule.reminder_done));
    opt_n(&mut i, "due_at", r.schedule.due_at);
    i.insert("open_todos".into(), n(r.open_todos));
    i.insert("position".into(), s(r.position.clone()));
    let mut tags = r.tags.clone();
    tags.sort();
    tags.dedup();
    i.insert("tags".into(), AttributeValue::L(tags.into_iter().map(s).collect()));
    if let (Some(at), false) = (r.schedule.remind_at, r.schedule.reminder_done) {
        i.insert("due_pk".into(), s(k.due()));
        i.insert("due_sk".into(), s(due_sk(at, &r.id)));
    }
    i
}

fn note_from(i: &Item) -> Result<NoteRecord> {
    let tags = match i.get("tags") {
        Some(AttributeValue::L(l)) => l.iter().filter_map(|v| if let AttributeValue::S(t) = v { Some(t.clone()) } else { None }).collect(),
        _ => vec![],
    };
    Ok(NoteRecord {
        id: req_s(i, "id")?,
        body: req_s(i, "body")?,
        created_at: get_n(i, "created_at").unwrap_or(0),
        updated_at: get_n(i, "updated_at").unwrap_or(0),
        schedule: Schedule { remind_at: get_n(i, "remind_at"), repeat: get_s(i, "repeat"), reminder_done: get_bool(i, "reminder_done"), due_at: get_n(i, "due_at") },
        open_todos: get_n(i, "open_todos").unwrap_or(0),
        position: req_s(i, "position")?,
        tags,
        attachments: vec![],
    })
}

fn attachment_item(k: &Keys, owner: &str, seq: i64, a: &AttachmentRecord) -> Item {
    let mut i = Item::new();
    i.insert("pk".into(), s(k.owner(owner)));
    i.insert("sk".into(), s(format!("A#{}", a.id)));
    i.insert("id".into(), s(a.id.clone()));
    i.insert("note_id".into(), s(a.note_id.clone()));
    i.insert("seq".into(), n(seq));
    i.insert("mime".into(), s(a.mime.clone()));
    i.insert("bytes".into(), n(a.bytes));
    opt_n(&mut i, "width", a.width);
    opt_n(&mut i, "height", a.height);
    opt_n(&mut i, "duration_ms", a.duration_ms);
    opt_s(&mut i, "name", &a.name);
    i.insert("sha256".into(), s(a.sha256.clone()));
    i.insert("blob_key".into(), s(a.file.key()));
    if let Some(p) = &a.preview {
        i.insert("thumb_key".into(), s(p.key()));
    }
    i.insert("file_pk".into(), s(k.files()));
    i.insert("file_sk".into(), s(format!("{owner}#{}", a.id)));
    i
}

fn attachment_from(i: &Item) -> Result<(i64, AttachmentRecord)> {
    Ok((
        get_n(i, "seq").unwrap_or(0),
        AttachmentRecord {
            id: req_s(i, "id")?,
            note_id: req_s(i, "note_id")?,
            mime: req_s(i, "mime")?,
            bytes: get_n(i, "bytes").unwrap_or(0),
            width: get_n(i, "width"),
            height: get_n(i, "height"),
            duration_ms: get_n(i, "duration_ms"),
            name: get_s(i, "name"),
            sha256: get_s(i, "sha256").unwrap_or_default(),
            file: BlobRef::from_stored(req_s(i, "blob_key")?),
            preview: get_s(i, "thumb_key").map(BlobRef::from_stored),
        },
    ))
}

fn rule_item(k: &Keys, owner: &str, r: &Rule) -> Item {
    let mut i = Item::new();
    i.insert("pk".into(), s(k.owner(owner)));
    i.insert("sk".into(), s(format!("R#{}", r.id)));
    i.insert("id".into(), s(r.id.clone()));
    i.insert("pattern".into(), s(r.pattern.clone()));
    i.insert("tag".into(), s(r.tag.clone()));
    i
}

fn rule_from(i: &Item) -> Result<Rule> {
    Ok(Rule { id: req_s(i, "id")?, pattern: req_s(i, "pattern")?, tag: req_s(i, "tag")? })
}

fn user_item(k: &Keys, u: &User) -> Item {
    let mut i = Item::new();
    i.insert("pk".into(), s(k.accounts()));
    i.insert("sk".into(), s(u.id.clone()));
    i.insert("id".into(), s(u.id.clone()));
    opt_s(&mut i, "display_name", &u.display_name);
    i.insert("role".into(), s(u.role.clone()));
    i.insert("status".into(), s(u.status.clone()));
    i.insert("created_at".into(), n(u.created_at));
    opt_n(&mut i, "last_seen_at", u.last_seen_at);
    i
}

fn user_from(i: &Item) -> Result<User> {
    Ok(User {
        id: req_s(i, "id")?,
        display_name: get_s(i, "display_name"),
        role: get_s(i, "role").unwrap_or_else(|| "user".into()),
        status: get_s(i, "status").unwrap_or_else(|| "disabled".into()),
        created_at: get_n(i, "created_at").unwrap_or(0),
        last_seen_at: get_n(i, "last_seen_at"),
    })
}

fn key(pk: &str, sk: &str) -> Item {
    HashMap::from([("pk".to_string(), s(pk)), ("sk".to_string(), s(sk))])
}

/// A target's key can be a long URL, longer than a sort key may be, so the item is named by a hash of it.
fn target_sk(channel: &str, key: &str) -> String {
    format!("T#{channel}#{}", &chuck_data::blob::sha256_hex(key.as_bytes())[..40])
}

// ---------------------------------------------------------------- reading

impl Inner {
    /// Every item in a partition whose sort key starts with `prefix`, read consistently.
    async fn query_prefix(&self, pk: &str, prefix: &str) -> Result<Vec<Item>> {
        let c = self.client().await?;
        let mut out = Vec::new();
        let mut start: Option<Item> = None;
        loop {
            let mut q = c.query().table_name(&self.config.table).consistent_read(true).expression_attribute_values(":pk", s(pk));
            // an empty prefix means the whole partition (DynamoDB refuses an empty string in a key condition)
            q = if prefix.is_empty() {
                q.key_condition_expression("pk = :pk")
            } else {
                q.key_condition_expression("pk = :pk AND begins_with(sk, :p)").expression_attribute_values(":p", s(prefix))
            };
            if let Some(k) = start.take() {
                q = q.set_exclusive_start_key(Some(k));
            }
            let r = q.send().await.map_err(|e| sdk("query", e))?;
            out.extend(r.items().iter().cloned());
            match r.last_evaluated_key() {
                Some(k) if !k.is_empty() => start = Some(k.clone()),
                _ => return Ok(out),
            }
        }
    }

    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>> {
        let c = self.client().await?;
        let r = c.get_item().table_name(&self.config.table).set_key(Some(key(pk, sk))).consistent_read(true).send().await.map_err(|e| sdk("get", e))?;
        Ok(r.item().cloned())
    }

    /// The owner's revision and text version.
    async fn version_item(&self, owner: &str) -> Result<(Option<i64>, u64)> {
        let v = self.get(&self.keys.owner(owner), "V").await?;
        Ok((v.as_ref().and_then(|i| get_n(i, "rev")), v.as_ref().and_then(|i| get_n(i, "tv")).unwrap_or(0).max(0) as u64))
    }

    /// One owner's cards, files and rules, as one consistent picture: the revision is read before and after, and a write in
    /// between means reading again.
    async fn load_owner(&self, owner: &str) -> Result<Loaded> {
        for _ in 0..10 {
            let (rev, _) = self.version_item(owner).await?;
            let pk = self.keys.owner(owner);
            let (notes, atts, rules) = futures_util::try_join!(self.query_prefix(&pk, "N#"), self.query_prefix(&pk, "A#"), self.query_prefix(&pk, "R#"))?;
            if self.version_item(owner).await?.0 != rev {
                continue;
            }
            let mut ws = WorkingSet::default();
            for i in &notes {
                let r = note_from(i)?;
                ws.notes.insert(r.id.clone(), (owner.to_string(), r));
            }
            for i in &atts {
                let (seq, a) = attachment_from(i)?;
                ws.attachments.insert(a.id.clone(), (owner.to_string(), seq, a));
            }
            for i in &rules {
                let r = rule_from(i)?;
                ws.rules.insert(r.id.clone(), (owner.to_string(), r));
            }
            return Ok(Loaded { base: snapshot(&self.keys, owner, &ws), work: ws, rev });
        }
        Err(StoreError::Conflict("the data kept changing while it was being read; try again".into()))
    }
}

/// What a working set looks like as items, by sort key, so a commit can write only what changed.
fn snapshot(k: &Keys, owner: &str, ws: &WorkingSet) -> BTreeMap<String, Item> {
    let mut out = BTreeMap::new();
    for (_, (o, r)) in ws.notes.iter().filter(|(_, (o, _))| o == owner) {
        let i = note_item(k, o, r);
        out.insert(format!("N#{}", r.id), i);
    }
    for (_, (o, seq, a)) in ws.attachments.iter().filter(|(_, (o, _, _))| o == owner) {
        out.insert(format!("A#{}", a.id), attachment_item(k, o, *seq, a));
    }
    for (_, (o, r)) in ws.rules.iter().filter(|(_, (o, _))| o == owner) {
        out.insert(format!("R#{}", r.id), rule_item(k, o, r));
    }
    out
}

/// One owner's records inside a unit of work.
struct Loaded {
    /// As read, by sort key.
    base: BTreeMap<String, Item>,
    work: WorkingSet,
    /// The owner's revision when read (None: never written).
    rev: Option<i64>,
}

// ---------------------------------------------------------------- units of work

pub struct DynamoTx {
    inner: Arc<Inner>,
    /// Owners touched so far, each with its lock held until the unit of work ends.
    owners: BTreeMap<String, (Loaded, OwnedMutexGuard<()>)>,
}

impl DynamoTx {
    async fn ws(&mut self, owner: &str) -> Result<&mut WorkingSet> {
        if !self.owners.contains_key(owner) {
            let guard = self.inner.owner_lock(owner).lock_owned().await;
            let loaded = self.inner.load_owner(owner).await?;
            self.owners.insert(owner.to_string(), (loaded, guard));
        }
        Ok(&mut self.owners.get_mut(owner).expect("just loaded").0.work)
    }
}

#[async_trait]
impl RecordTx for DynamoTx {
    async fn insert_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        self.ws(owner).await?.insert_note(owner, n)
    }
    async fn get_note(&mut self, owner: &str, id: &str) -> Result<Option<NoteRecord>> {
        self.ws(owner).await?.get_note(owner, id)
    }
    async fn update_note(&mut self, owner: &str, n: &NoteRecord) -> Result<()> {
        self.ws(owner).await?.update_note(owner, n)
    }
    async fn set_tags(&mut self, owner: &str, id: &str, tags: &[String]) -> Result<()> {
        self.ws(owner).await?.set_tags(owner, id, tags)
    }
    async fn touch_note(&mut self, owner: &str, id: &str, updated_at: i64) -> Result<()> {
        self.ws(owner).await?.touch_note(owner, id, updated_at)
    }
    async fn delete_note(&mut self, owner: &str, id: &str) -> Result<bool> {
        self.ws(owner).await?.delete_note(owner, id)
    }
    async fn query_notes(&mut self, owner: &str, q: &RecordQuery) -> Result<Vec<NoteRecord>> {
        self.ws(owner).await?.query_notes(owner, q)
    }
    async fn slot(&mut self, owner: &str, id: &str) -> Result<Option<Slot>> {
        self.ws(owner).await?.slot(owner, id)
    }
    async fn slots(&mut self, owner: &str) -> Result<Vec<(String, Slot)>> {
        self.ws(owner).await?.slots(owner)
    }
    async fn set_position(&mut self, owner: &str, id: &str, position: &str) -> Result<()> {
        self.ws(owner).await?.set_position(owner, id, position)
    }
    async fn tag_counts(&mut self, owner: &str) -> Result<Vec<TagCount>> {
        self.ws(owner).await?.tag_counts(owner)
    }
    async fn rules(&mut self, owner: &str) -> Result<Vec<Rule>> {
        self.ws(owner).await?.rules(owner)
    }
    async fn insert_rule(&mut self, owner: &str, id: &str, pattern: &str, tag: &str, created_at: i64) -> Result<Rule> {
        self.ws(owner).await?.insert_rule(owner, id, pattern, tag, created_at)
    }
    async fn delete_rule(&mut self, owner: &str, id: &str) -> Result<bool> {
        self.ws(owner).await?.delete_rule(owner, id)
    }
    async fn count_attachments(&mut self, owner: &str, note_id: &str) -> Result<i64> {
        self.ws(owner).await?.count_attachments(owner, note_id)
    }
    async fn insert_attachment(&mut self, owner: &str, id: &str, note_id: &str, a: &NewAttachment, created_at: i64) -> Result<AttachmentRecord> {
        self.ws(owner).await?.insert_attachment(owner, id, note_id, a, created_at)
    }
    async fn get_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        self.ws(owner).await?.get_attachment(owner, id)
    }
    async fn set_thumb(&mut self, owner: &str, id: &str, preview: &BlobRef) -> Result<()> {
        self.ws(owner).await?.set_thumb(owner, id, preview)
    }
    async fn delete_attachment(&mut self, owner: &str, id: &str) -> Result<Option<AttachmentRecord>> {
        self.ws(owner).await?.delete_attachment(owner, id)
    }

    async fn commit(self: Box<Self>) -> Result<()> {
        let this = *self;
        let c = this.inner.client().await?;
        for (owner, (loaded, _guard)) in &this.owners {
            let k = &this.inner.keys;
            let after = snapshot(k, owner, &loaded.work);
            let mut actions: Vec<TransactWriteItem> = Vec::new();
            for (sk, item) in &after {
                if loaded.base.get(sk) != Some(item) {
                    let put = Put::builder().table_name(&this.inner.config.table).set_item(Some(item.clone())).build().map_err(|e| other("commit", e))?;
                    actions.push(TransactWriteItem::builder().put(put).build());
                }
            }
            for sk in loaded.base.keys().filter(|k| !after.contains_key(*k)) {
                let del = Delete::builder().table_name(&this.inner.config.table).set_key(Some(key(&k.owner(owner), sk))).build().map_err(|e| other("commit", e))?;
                actions.push(TransactWriteItem::builder().delete(del).build());
            }
            if actions.is_empty() {
                continue;
            }
            if actions.len() > MAX_CHANGES {
                return Err(StoreError::Invalid(format!(
                    "this would change {} items at once; this storage can change at most {MAX_CHANGES} in one go",
                    actions.len()
                )));
            }
            let text_changed = loaded.work.changed.contains(owner);
            actions.push(TransactWriteItem::builder().update(rev_update(&this.inner.config.table, &k.owner(owner), loaded.rev, text_changed)?).build());
            c.transact_write_items().set_transact_items(Some(actions)).send().await.map_err(|e| {
                if e.as_service_error().is_some_and(|s| s.is_transaction_canceled_exception()) {
                    StoreError::Conflict("someone else changed this at the same time; look again and retry".into())
                } else {
                    sdk("commit", e)
                }
            })?;
        }
        Ok(())
    }
}

/// Moves the owner's revision on, only if it is still the one that was read.
fn rev_update(table: &str, owner_pk: &str, rev: Option<i64>, text_changed: bool) -> Result<Update> {
    let mut u = Update::builder()
        .table_name(table)
        .set_key(Some(key(owner_pk, "V")))
        .update_expression("SET rev = :new ADD tv :bump")
        .expression_attribute_values(":new", n(rev.unwrap_or(0) + 1))
        .expression_attribute_values(":bump", n(text_changed as i64));
    u = match rev {
        Some(r) => u.condition_expression("rev = :old").expression_attribute_values(":old", n(r)),
        None => u.condition_expression("attribute_not_exists(rev)"),
    };
    u.build().map_err(|e| other("commit", e))
}

#[async_trait]
impl NoteRecords for DynamoStore {
    async fn begin(&self) -> Result<Box<dyn RecordTx>> {
        Ok(Box::new(DynamoTx { inner: self.inner.clone(), owners: BTreeMap::new() }))
    }
}

impl HasRecords for DynamoStore {
    type R = DynamoStore;
    fn records(&self) -> &DynamoStore {
        self
    }
}

impl HasTagModel for DynamoStore {
    fn tag_model(&self) -> TagModelService<'_> {
        TagModelService::new(self, &self.models)
    }
}

// ---------------------------------------------------------------- the rest of the store

impl DynamoStore {
    async fn put(&self, item: Item) -> Result<()> {
        let c = self.client().await?;
        c.put_item().table_name(self.table()).set_item(Some(item)).send().await.map_err(|e| sdk("put", e))?;
        Ok(())
    }

    async fn delete_keys(&self, keys: Vec<Item>) -> Result<()> {
        let c = self.client().await?;
        for chunk in keys.chunks(25) {
            let mut reqs: Vec<WriteRequest> = Vec::new();
            for k in chunk {
                let d = DeleteRequest::builder().set_key(Some(k.clone())).build().map_err(|e| other("delete", e))?;
                reqs.push(WriteRequest::builder().delete_request(d).build());
            }
            let mut pending = HashMap::from([(self.table().to_string(), reqs)]);
            for attempt in 0..8 {
                let r = c.batch_write_item().set_request_items(Some(pending.clone())).send().await.map_err(|e| sdk("delete", e))?;
                match r.unprocessed_items() {
                    Some(u) if !u.is_empty() && u.values().any(|v| !v.is_empty()) => {
                        pending = u.clone();
                        futures_timer(std::time::Duration::from_millis(50 << attempt)).await;
                    }
                    _ => {
                        pending.clear();
                        break;
                    }
                }
            }
            if !pending.is_empty() {
                return Err(other("delete", "some items were not deleted; try again"));
            }
        }
        Ok(())
    }

    /// Every item of the given kind across the table (a scan). Only the command-line tools use this.
    async fn scan_prefix(&self, prefix: &str, projection: &str) -> Result<Vec<Item>> {
        let c = self.client().await?;
        let mut out = Vec::new();
        let mut start: Option<Item> = None;
        loop {
            let mut q = c
                .scan()
                .table_name(self.table())
                .filter_expression("begins_with(sk, :p)")
                .expression_attribute_values(":p", s(prefix))
                .projection_expression(projection);
            if let Some(k) = start.take() {
                q = q.set_exclusive_start_key(Some(k));
            }
            let r = q.send().await.map_err(|e| sdk("scan", e))?;
            out.extend(r.items().iter().cloned());
            match r.last_evaluated_key() {
                Some(k) if !k.is_empty() => start = Some(k.clone()),
                _ => return Ok(out),
            }
        }
    }

    /// Every item in an index (paged).
    async fn query_index(&self, index: &str, cond: &str, values: Vec<(&str, AttributeValue)>, limit: Option<i32>) -> Result<(Vec<Item>, bool)> {
        let c = self.client().await?;
        let mut q = c.query().table_name(self.table()).index_name(index).key_condition_expression(cond);
        for (k, v) in values {
            q = q.expression_attribute_values(k, v);
        }
        if let Some(l) = limit {
            q = q.limit(l);
        }
        let mut out = Vec::new();
        let mut start: Option<Item> = None;
        loop {
            let mut page = q.clone();
            if let Some(k) = start.take() {
                page = page.set_exclusive_start_key(Some(k));
            }
            let r = page.send().await.map_err(|e| sdk("query index", e))?;
            out.extend(r.items().iter().cloned());
            match r.last_evaluated_key() {
                Some(k) if !k.is_empty() => {
                    if limit.is_some() {
                        return Ok((out, true));
                    }
                    start = Some(k.clone());
                }
                _ => return Ok((out, false)),
            }
        }
    }
}

#[async_trait]
impl TagSource for DynamoStore {
    async fn training_version(&self, owner: &str) -> Result<u64> {
        Ok(self.inner.version_item(owner).await?.1)
    }

    async fn bodies(&self, owner: &str) -> Result<Vec<String>> {
        Ok(self.inner.query_prefix(&self.inner.keys.owner(owner), "N#").await?.iter().filter_map(|i| get_s(i, "body")).collect())
    }

    async fn rule_pairs(&self, owner: &str) -> Result<Vec<(String, String)>> {
        let mut rules: Vec<Rule> = self.inner.query_prefix(&self.inner.keys.owner(owner), "R#").await?.iter().map(rule_from).collect::<Result<_>>()?;
        rules.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(rules.into_iter().map(|r| (r.pattern, r.tag)).collect())
    }

    async fn feedback_counts(&self, owner: &str) -> Result<Vec<FeedbackCount>> {
        let mut by: BTreeMap<String, (u32, u32)> = BTreeMap::new();
        for i in self.inner.query_prefix(&self.inner.keys.owner(owner), "F#").await? {
            let e = by.entry(get_s(&i, "tag").unwrap_or_default()).or_default();
            if get_s(&i, "action").as_deref() == Some("accepted") {
                e.0 += 1;
            } else {
                e.1 += 1;
            }
        }
        Ok(by.into_iter().map(|(tag, (accepted, dismissed))| FeedbackCount { tag, accepted, dismissed }).collect())
    }

    async fn record_feedback(&self, owner: &str, tag: &str, accepted: bool, confidence: f64, at: i64) -> Result<()> {
        let mut i = key(&self.inner.keys.owner(owner), &format!("F#{}", chuck_data::ids::new_id()));
        i.insert("tag".into(), s(tag));
        i.insert("action".into(), s(if accepted { "accepted" } else { "dismissed" }));
        i.insert("confidence".into(), AttributeValue::N(confidence.to_string()));
        i.insert("created_at".into(), n(at));
        self.put(i).await
    }

    async fn feedback_log(&self, owner: &str) -> Result<Vec<FeedbackEvent>> {
        // sort keys are increasing ids, so the query returns them oldest first
        Ok(self
            .inner
            .query_prefix(&self.inner.keys.owner(owner), "F#")
            .await?
            .iter()
            .map(|i| FeedbackEvent {
                tag: get_s(i, "tag").unwrap_or_default(),
                action: get_s(i, "action").unwrap_or_default(),
                confidence: match i.get("confidence") {
                    Some(AttributeValue::N(v)) => v.parse().unwrap_or(0.0),
                    _ => 0.0,
                },
                created_at: get_n(i, "created_at").unwrap_or(0),
            })
            .collect())
    }

    async fn owners(&self) -> Result<Vec<(String, i64)>> {
        let mut by: BTreeMap<String, i64> = BTreeMap::new();
        for i in self.scan_prefix("N#", "pk").await? {
            if let Some(o) = get_s(&i, "pk").as_deref().and_then(|p| self.inner.keys.owner_of(p)) {
                *by.entry(o.to_string()).or_default() += 1;
            }
        }
        Ok(by.into_iter().collect())
    }
}

#[async_trait]
impl AccountRecords for DynamoStore {
    async fn account(&self, id: &str) -> Result<Option<User>> {
        self.inner.get(&self.inner.keys.accounts(), id).await?.as_ref().map(user_from).transpose()
    }

    async fn insert_account_if_absent(&self, u: &User) -> Result<bool> {
        let c = self.client().await?;
        let r = c.put_item().table_name(self.table()).set_item(Some(user_item(&self.inner.keys, u))).condition_expression("attribute_not_exists(pk)").send().await;
        match r {
            Ok(_) => Ok(true),
            Err(e) if e.as_service_error().is_some_and(|s| s.is_conditional_check_failed_exception()) => Ok(false),
            Err(e) => Err(sdk("insert account", e)),
        }
    }

    async fn update_account_profile(&self, id: &str, display_name: Option<&str>, role: &str, last_seen_at: Option<i64>) -> Result<()> {
        let c = self.client().await?;
        let mut sets = vec!["#r = :r"];
        let mut removes = Vec::new();
        let mut q = c.update_item().table_name(self.table()).set_key(Some(key(&self.inner.keys.accounts(), id))).expression_attribute_names("#r", "role").expression_attribute_values(":r", s(role));
        match display_name {
            Some(d) => {
                sets.push("display_name = :d");
                q = q.expression_attribute_values(":d", s(d));
            }
            None => removes.push("display_name"),
        }
        match last_seen_at {
            Some(l) => {
                sets.push("last_seen_at = :l");
                q = q.expression_attribute_values(":l", n(l));
            }
            None => removes.push("last_seen_at"),
        }
        let mut expr = format!("SET {}", sets.join(", "));
        if !removes.is_empty() {
            expr.push_str(&format!(" REMOVE {}", removes.join(", ")));
        }
        let r = q.update_expression(expr).condition_expression("attribute_exists(pk)").send().await;
        match r {
            Ok(_) => Ok(()),
            Err(e) if e.as_service_error().is_some_and(|s| s.is_conditional_check_failed_exception()) => Ok(()),
            Err(e) => Err(sdk("update account", e)),
        }
    }

    async fn set_account_status(&self, id: &str, status: &str) -> Result<bool> {
        let c = self.client().await?;
        let r = c
            .update_item()
            .table_name(self.table())
            .set_key(Some(key(&self.inner.keys.accounts(), id)))
            .update_expression("SET #s = :s")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":s", s(status))
            .condition_expression("attribute_exists(pk)")
            .send()
            .await;
        match r {
            Ok(_) => Ok(true),
            Err(e) if e.as_service_error().is_some_and(|s| s.is_conditional_check_failed_exception()) => Ok(false),
            Err(e) => Err(sdk("set status", e)),
        }
    }

    async fn list_accounts(&self) -> Result<Vec<User>> {
        let mut v: Vec<User> = self.inner.query_prefix(&self.inner.keys.accounts(), "").await?.iter().map(user_from).collect::<Result<_>>()?;
        v.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        Ok(v)
    }

    async fn remove_account(&self, id: &str) -> Result<bool> {
        let c = self.client().await?;
        let r = c
            .delete_item()
            .table_name(self.table())
            .set_key(Some(key(&self.inner.keys.accounts(), id)))
            .return_values(aws_sdk_dynamodb::types::ReturnValue::AllOld)
            .send()
            .await
            .map_err(|e| sdk("remove account", e))?;
        Ok(r.attributes().is_some_and(|a| !a.is_empty()))
    }
}

#[async_trait]
impl OwnerRecords for DynamoStore {
    async fn usage(&self, owner: &str) -> Result<Usage> {
        let pk = self.inner.keys.owner(owner);
        let (notes, atts) = futures_util::try_join!(self.inner.query_prefix(&pk, "N#"), self.inner.query_prefix(&pk, "A#"))?;
        Ok(Usage { notes: notes.len() as i64, attachments: atts.len() as i64, storage_bytes: atts.iter().filter_map(|i| get_n(i, "bytes")).sum() })
    }

    async fn blob_keys(&self, owner: &str) -> Result<Vec<String>> {
        let pk = self.inner.keys.owner(owner);
        let (atts, links) = futures_util::try_join!(self.inner.query_prefix(&pk, "A#"), self.inner.query_prefix(&pk, "L#"))?;
        let mut keys: Vec<String> = atts.iter().chain(links.iter()).flat_map(|i| get_s(i, "blob_key").into_iter().chain(get_s(i, "thumb_key"))).collect();
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    async fn all_blob_keys(&self) -> Result<Vec<String>> {
        let (items, _) = self.query_index("files", "file_pk = :f", vec![(":f", s(self.inner.keys.files()))], None).await?;
        let mut keys: Vec<String> = items.iter().flat_map(|i| get_s(i, "blob_key").into_iter().chain(get_s(i, "thumb_key"))).collect();
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    async fn purge_rows(&self, owner: &str) -> Result<()> {
        let _turn = self.inner.owner_lock(owner).lock_owned().await;
        let items = self.inner.query_prefix(&self.inner.keys.owner(owner), "").await?;
        let keys: Vec<Item> = items.iter().filter_map(|i| Some(key(&get_s(i, "pk")?, &get_s(i, "sk")?))).collect();
        self.delete_keys(keys).await?;
        self.models.forget(owner);
        Ok(())
    }
}

#[async_trait]
impl LinkRecords for DynamoStore {
    async fn get_link(&self, owner: &str, id: &str) -> Result<Option<LinkPreview>> {
        let Some(i) = self.inner.get(&self.inner.keys.owner(owner), &format!("L#{id}")).await? else { return Ok(None) };
        Ok(Some(LinkPreview {
            id: req_s(&i, "id")?,
            url: req_s(&i, "url")?,
            title: get_s(&i, "title"),
            description: get_s(&i, "description"),
            site: get_s(&i, "site"),
            image: get_s(&i, "blob_key").map(BlobRef::from_stored),
            image_width: get_n(&i, "image_w"),
            image_height: get_n(&i, "image_h"),
            ok: get_bool(&i, "ok"),
            fetched_at: get_n(&i, "fetched_at").unwrap_or(0),
        }))
    }

    async fn put_link(&self, owner: &str, p: &LinkPreview) -> Result<()> {
        let k = &self.inner.keys;
        let mut i = key(&k.owner(owner), &format!("L#{}", p.id));
        i.insert("id".into(), s(p.id.clone()));
        i.insert("url".into(), s(p.url.clone()));
        opt_s(&mut i, "title", &p.title);
        opt_s(&mut i, "description", &p.description);
        opt_s(&mut i, "site", &p.site);
        opt_n(&mut i, "image_w", p.image_width);
        opt_n(&mut i, "image_h", p.image_height);
        i.insert("ok".into(), AttributeValue::Bool(p.ok));
        i.insert("fetched_at".into(), n(p.fetched_at));
        if let Some(img) = &p.image {
            // in the `files` index, so the sweeper keeps the picture
            i.insert("blob_key".into(), s(img.key()));
            i.insert("file_pk".into(), s(k.files()));
            i.insert("file_sk".into(), s(format!("{owner}#L{}", p.id)));
        }
        self.put(i).await
    }
}

#[async_trait]
impl NotifyRecords for DynamoStore {
    async fn put_target(&self, owner: &str, t: &Target) -> Result<()> {
        let sk = target_sk(&t.channel, &t.key);
        let created = match self.inner.get(&self.inner.keys.owner(owner), &sk).await? {
            Some(i) => get_n(&i, "created_at").unwrap_or(0),
            None => chuck_data::service::system_now(),
        };
        let mut i = key(&self.inner.keys.owner(owner), &sk);
        i.insert("channel".into(), s(t.channel.clone()));
        i.insert("key".into(), s(t.key.clone()));
        i.insert("data".into(), s(t.data.clone()));
        i.insert("tz".into(), s(t.tz.clone()));
        i.insert("created_at".into(), n(created));
        // the order targets were added in, for ties in created_at
        i.insert("seq".into(), s(chuck_data::ids::new_id()));
        self.put(i).await
    }

    async fn targets(&self, owner: &str) -> Result<Vec<Target>> {
        let mut v: Vec<(i64, String, Target)> = self
            .inner
            .query_prefix(&self.inner.keys.owner(owner), "T#")
            .await?
            .iter()
            .filter_map(|i| {
                Some((
                    get_n(i, "created_at").unwrap_or(0),
                    get_s(i, "seq").unwrap_or_default(),
                    Target { channel: get_s(i, "channel")?, key: get_s(i, "key")?, data: get_s(i, "data").unwrap_or_default(), tz: get_s(i, "tz").unwrap_or_default() },
                ))
            })
            .collect();
        v.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        Ok(v.into_iter().map(|(_, _, t)| t).collect())
    }

    async fn delete_target(&self, owner: &str, channel: &str, key_: &str) -> Result<bool> {
        let c = self.client().await?;
        let r = c
            .delete_item()
            .table_name(self.table())
            .set_key(Some(key(&self.inner.keys.owner(owner), &target_sk(channel, key_))))
            .return_values(aws_sdk_dynamodb::types::ReturnValue::AllOld)
            .send()
            .await
            .map_err(|e| sdk("delete target", e))?;
        Ok(r.attributes().is_some_and(|a| get_s(a, "key").as_deref() == Some(key_)))
    }

    async fn due_reminders(&self, now: i64, limit: usize) -> Result<Vec<DueReminder>> {
        // The index holds only pending reminders, soonest first. It is updated shortly after each write, not with it, so a
        // reminder can appear a moment late; `advance_reminder` checks the card itself before moving it on.
        let (items, _) = self.query_index("due", "due_pk = :d AND due_sk <= :t", vec![(":d", s(self.inner.keys.due())), (":t", s(format!("{:020}#~", now.max(0))))], None).await?;
        let mut reachable: HashMap<String, bool> = HashMap::new();
        let mut out = Vec::new();
        for i in items {
            let Some(owner) = get_s(&i, "pk").as_deref().and_then(|p| self.inner.keys.owner_of(p)).map(String::from) else { continue };
            if !reachable.contains_key(&owner) {
                let has = !self.inner.query_prefix(&self.inner.keys.owner(&owner), "T#").await?.is_empty();
                reachable.insert(owner.clone(), has);
            }
            if !reachable[&owner] {
                continue;
            }
            let r = note_from(&i)?;
            let (Some(at), false) = (r.schedule.remind_at, r.schedule.reminder_done) else { continue };
            if at > now {
                continue;
            }
            out.push(DueReminder { owner, id: r.id, body: r.body, remind_at: at, repeat: r.schedule.repeat.filter(|x| !x.is_empty()) });
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    async fn advance_reminder(&self, owner: &str, id: &str, expect_remind_at: i64, remind_at: i64, done: bool, now: i64) -> Result<bool> {
        let _turn = self.inner.owner_lock(owner).lock_owned().await;
        let c = self.client().await?;
        let (rev, _) = self.inner.version_item(owner).await?;
        let mut u = Update::builder()
            .table_name(self.table())
            .set_key(Some(key(&self.inner.keys.owner(owner), &format!("N#{id}"))))
            .condition_expression("remind_at = :exp AND reminder_done = :no")
            .expression_attribute_values(":exp", n(expect_remind_at))
            .expression_attribute_values(":no", AttributeValue::Bool(false))
            .expression_attribute_values(":at", n(remind_at))
            .expression_attribute_values(":done", AttributeValue::Bool(done))
            .expression_attribute_values(":now", n(now));
        u = if done {
            u.update_expression("SET remind_at = :at, reminder_done = :done, updated_at = :now REMOVE due_pk, due_sk")
        } else {
            u.update_expression("SET remind_at = :at, reminder_done = :done, updated_at = :now, due_pk = :dp, due_sk = :ds")
                .expression_attribute_values(":dp", s(self.inner.keys.due()))
                .expression_attribute_values(":ds", s(due_sk(remind_at, id)))
        };
        let card = u.build().map_err(|e| other("advance", e))?;
        // The revision moves too, so a unit of work that read the card before this cannot write its old time back.
        let actions = vec![TransactWriteItem::builder().update(card).build(), TransactWriteItem::builder().update(rev_update(self.table(), &self.inner.keys.owner(owner), rev, false)?).build()];
        match c.transact_write_items().set_transact_items(Some(actions)).send().await {
            Ok(_) => Ok(true),
            Err(e) if e.as_service_error().is_some_and(|s| s.is_transaction_canceled_exception()) => Ok(false),
            Err(e) => Err(sdk("advance reminder", e)),
        }
    }

    async fn setting_or_init(&self, key_: &str, init: String) -> Result<String> {
        let c = self.client().await?;
        let mut i = key(&self.inner.keys.settings(), key_);
        i.insert("value".into(), s(init));
        let r = c.put_item().table_name(self.table()).set_item(Some(i)).condition_expression("attribute_not_exists(pk)").send().await;
        if let Err(e) = r {
            if !e.as_service_error().is_some_and(|s| s.is_conditional_check_failed_exception()) {
                return Err(sdk("setting", e));
            }
        }
        let got = self.inner.get(&self.inner.keys.settings(), key_).await?.ok_or_else(|| other("setting", "missing after write"))?;
        req_s(&got, "value")
    }
}

