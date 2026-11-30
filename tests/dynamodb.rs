//! The store contract and the concurrency checks, run against DynamoDB.
//!
//! Where it runs, in order of preference:
//!
//! * real DynamoDB, when `CHUCK_DYNAMODB_TEST_AWS=1`: a new table is made in the account and region the usual AWS settings
//!   point at (`AWS_PROFILE`, `AWS_REGION`, ...), every case runs in it, and the table is deleted at the end, also when cases
//!   fail. Costs a few cents at most (on-demand billing). `CHUCK_DYNAMODB_TEST_ACCOUNT` must name the account the
//!   credentials belong to, so a test never creates anything in an account it was not meant for.
//! * DynamoDB Local, when it can be found: `CHUCK_DYNAMODB_LOCAL_DIR` or `target/dynamodb-local` holding `DynamoDBLocal.jar`,
//!   and Java 17 or later (`JAVA_HOME`, Homebrew's `openjdk@17`, or `java` on the path). Started in memory on a free port and
//!   stopped afterwards. `scripts/dynamodb-local.sh` downloads it.
//! * otherwise the test says why and passes, unless `CHUCK_REQUIRE_DYNAMODB=1`.
//!
//! All cases share one table; each gets its own key namespace, so they cannot see each other's data.

use chuck::control::Store;
use chuck_store_dynamodb::{DynamoConfig, DynamoStore};
use chuck_testkit::conformance as c;
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Local(Child);
impl Drop for Local {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn java() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(h) = std::env::var("JAVA_HOME") {
        candidates.push(Path::new(&h).join("bin/java"));
    }
    for p in ["/opt/homebrew/opt/openjdk@17/bin/java", "/opt/homebrew/opt/openjdk/bin/java", "/usr/local/opt/openjdk@17/bin/java", "/usr/local/opt/openjdk/bin/java"] {
        candidates.push(PathBuf::from(p));
    }
    candidates.push(PathBuf::from("java"));
    candidates.into_iter().find(|j| Command::new(j).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false))
}

fn local_dir() -> PathBuf {
    std::env::var("CHUCK_DYNAMODB_LOCAL_DIR").map(PathBuf::from).unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("target/dynamodb-local"))
}

fn start_local() -> Result<(Local, String), String> {
    let dir = local_dir();
    if !dir.join("DynamoDBLocal.jar").exists() {
        return Err(format!("no DynamoDB Local in {} (run scripts/dynamodb-local.sh)", dir.display()));
    }
    let java = java().ok_or("no Java runtime found (Java 17 or later; set JAVA_HOME)")?;
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let child = Command::new(java)
        .current_dir(&dir)
        .args(["-Djava.library.path=./DynamoDBLocal_lib", "-jar", "DynamoDBLocal.jar", "-inMemory", "-port", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("starting DynamoDB Local: {e}"))?;
    let local = Local(child);
    let start = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        if start.elapsed() > Duration::from_secs(30) {
            return Err("DynamoDB Local did not start".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok((local, format!("http://127.0.0.1:{port}")))
}

fn skip(why: &str) {
    if std::env::var("CHUCK_REQUIRE_DYNAMODB").as_deref() == Ok("1") {
        panic!("the DynamoDB tests are required but cannot run: {why}");
    }
    eprintln!("skipping the DynamoDB tests: {why} (set CHUCK_REQUIRE_DYNAMODB=1 to make this an error)");
}

macro_rules! cases {
    ($($name:ident),* $(,)?) => {
        const CASES: &[&str] = &[$(stringify!($name)),*];
        async fn run_case(name: &str, make: &c::Make) {
            match name {
                $( stringify!($name) => c::$name(make).await, )*
                other => panic!("unknown case {other}"),
            }
        }
    };
}

cases!(
    crud_tags_and_isolation,
    reminders,
    todo_cards_pin_and_due,
    auto_tag_rules,
    attachments_are_owned_ordered_and_cascade,
    manual_order_within_groups,
    many_moves_into_one_gap,
    search_contract,
    update_semantics,
    paging,
    paging_groups,
    notify_records,
    link_records,
    card_kinds,
    attachment_cap,
    ownership_is_checked_first,
    rule_cap,
    ids_are_opaque_and_never_reused,
    tag_suggestions_confidence_and_feedback,
    account_lifecycle
);

#[test]
fn every_conformance_case_runs_on_dynamodb() {
    let src = include_str!("../crates/chuck-testkit/src/conformance.rs");
    for n in src.lines().filter_map(|l| l.strip_prefix("pub async fn ")).filter_map(|l| l.split('(').next()) {
        if matches!(n, "run_all" | "run_notes") {
            continue;
        }
        assert!(CASES.contains(&n), "case {n} is not run against DynamoDB");
    }
}

/// Sixty tasks across three owners, all at once. Within one process they take turns per owner, so none conflicts.
async fn a_crowd_of_requests_all_complete(store: Arc<dyn Store>) {
    let mut tasks = Vec::new();
    for i in 0..60 {
        let s = store.clone();
        tasks.push(tokio::spawn(async move {
            let owner = format!("user{}", i % 3);
            s.create(&owner, &chuck::store::NoteInput { body: format!("note {i} #tag{}", i % 4), ..Default::default() }).await.unwrap();
            s.list_page(&owner, &Default::default()).await.unwrap();
            s.add_rule(&owner, &format!("kw{i}"), "t").await.unwrap();
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    for u in 0..3 {
        let owner = format!("user{u}");
        assert_eq!(store.list(&owner, &Default::default()).await.unwrap().len(), 20);
        assert_eq!(store.rules(&owner).await.unwrap().len(), 20);
    }
}

/// Two stores on the same table stand for two servers. A write based on what was read before the other server's write is
/// refused as a conflict instead of overwriting it.
async fn two_servers_cannot_overwrite_each_other(a: Arc<DynamoStore>, b: Arc<DynamoStore>) {
    use chuck::records::NoteRecords;
    use chuck::store::NoteStore;
    let card = a.create("me", &chuck::store::NoteInput { body: "v1".into(), ..Default::default() }).await.unwrap();
    // server A starts a unit of work and reads the card
    let mut tx = a.begin().await.unwrap();
    let mut seen = tx.get_note("me", &card.id).await.unwrap().unwrap();
    // meanwhile server B changes it
    b.update("me", &card.id, &chuck::store::NoteInput { body: "from b".into(), ..Default::default() }).await.unwrap();
    // A writes what it computed from its older read
    seen.body = "from a".into();
    tx.update_note("me", &seen).await.unwrap();
    let r = tx.commit().await;
    assert!(matches!(r, Err(chuck::store::StoreError::Conflict(_))), "{r:?}");
    assert_eq!(b.get("me", &card.id).await.unwrap().body, "from b", "B's change stands");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_store_contract_holds_on_dynamodb() {
    let aws = std::env::var("CHUCK_DYNAMODB_TEST_AWS").as_deref() == Ok("1");
    let mut _local = None;
    let endpoint = if aws {
        let want = std::env::var("CHUCK_DYNAMODB_TEST_ACCOUNT").expect("set CHUCK_DYNAMODB_TEST_ACCOUNT to the AWS account id the test may use");
        let conf = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
        let who = aws_sdk_sts::Client::new(&conf).get_caller_identity().send().await.expect("ask AWS which account these credentials belong to");
        let got = who.account().unwrap_or_default();
        assert_eq!(got, want, "the AWS credentials belong to account {got}, not {want}; nothing was created");
        eprintln!("DynamoDB tests: AWS account {got}, region {}", conf.region().map(|r| r.to_string()).unwrap_or_else(|| "(none)".into()));
        None
    } else {
        match start_local() {
            Ok((l, ep)) => {
                _local = Some(l);
                Some(ep)
            }
            Err(why) => return skip(&why),
        }
    };
    let table = format!("chuck-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs());
    let config = {
        let (table, endpoint) = (table.clone(), endpoint.clone());
        move |ns: String, create: bool| DynamoConfig { table: table.clone(), endpoint: endpoint.clone(), create_table: create, namespace: ns }
    };
    let setup = DynamoStore::new(config(String::new(), true));
    // making the client creates the table
    use chuck::control::AccountRecords;
    if let Err(e) = setup.list_accounts().await {
        panic!("could not create the test table {table}: {e:?}");
    }
    eprintln!("DynamoDB tests: table {table} on {}", endpoint.as_deref().unwrap_or("AWS"));
    let config = Arc::new(config);

    let counter = Arc::new(AtomicUsize::new(0));
    let mut failed = Vec::new();
    let started = Instant::now();
    for name in CASES {
        let (counter, config) = (counter.clone(), config.clone());
        let make = move || -> Arc<dyn Store> { Arc::new(DynamoStore::new(config(format!("{name}-{}#", counter.fetch_add(1, Ordering::SeqCst)), false))) };
        let t = Instant::now();
        let outcome = AssertUnwindSafe(run_case(name, &make)).catch_unwind().await;
        eprintln!("  {name}: {} ({:.1}s)", if outcome.is_ok() { "ok" } else { "FAILED" }, t.elapsed().as_secs_f64());
        if outcome.is_err() {
            failed.push(name.to_string());
        }
    }
    let crowd = AssertUnwindSafe(a_crowd_of_requests_all_complete(Arc::new(DynamoStore::new(config("crowd#".into(), false))))).catch_unwind().await;
    eprintln!("  a_crowd_of_requests_all_complete: {}", if crowd.is_ok() { "ok" } else { "FAILED" });
    if crowd.is_err() {
        failed.push("a_crowd_of_requests_all_complete".into());
    }
    let two = AssertUnwindSafe(two_servers_cannot_overwrite_each_other(
        Arc::new(DynamoStore::new(config("two#".into(), false))),
        Arc::new(DynamoStore::new(config("two#".into(), false))),
    ))
    .catch_unwind()
    .await;
    eprintln!("  two_servers_cannot_overwrite_each_other: {}", if two.is_ok() { "ok" } else { "FAILED" });
    if two.is_err() {
        failed.push("two_servers_cannot_overwrite_each_other".into());
    }
    eprintln!("DynamoDB tests took {:.0}s", started.elapsed().as_secs_f64());

    // always clean up, pass or fail
    let deleted = setup.delete_table().await;
    if aws {
        eprintln!("deleted table {table}: {}", if deleted.is_ok() { "yes".to_string() } else { format!("NO: {deleted:?}") });
    }
    assert!(failed.is_empty(), "failed on DynamoDB: {failed:?}");
    deleted.expect("delete the test table");
}
