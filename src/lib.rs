//! Chuck as a library. The `chuck` binary is a thin wrapper over `run`. To plug in your own authentication
//! (or storage) without forking, depend on this crate and write your own `main`; see `examples/custom_auth.rs`.

pub mod cli;

// The server is a workspace of crates (see docs/specs/service-layer.md). These re-exports keep the module paths the
// library has always had, so `chuck::store::NoteStore` and `chuck::api::router` still work.
pub use chuck_control as control;
pub use chuck_core::{domain, export, media, tagging, zip};
pub use chuck_data::{links, notify, blob, owner, records, service, store, tagmodel};
pub use chuck_http::{api, auth};
pub use chuck_mgmt as admin;
pub use chuck_store_sqlite as sqlite;

use std::sync::Arc;

/// How to open a storage backend from the configuration. It reads what it needs from the `Options` (for SQLite, `db`) and
/// its own environment variables.
pub type StoreFactory = Arc<dyn Fn(&Options) -> Result<Arc<dyn control::Store>, String> + Send + Sync>;

pub struct Options {
    /// Where the data is, as the chosen backend reads it: for SQLite, the path of the database file (`CHUCK_DB`).
    pub db: String,
    pub addr: String,
    /// Which storage backend to open (`CHUCK_STORE`, default `sqlite`). See `with_backend` to add one.
    pub backend: String,
    pub backends: std::collections::HashMap<String, StoreFactory>,
    /// Used as the store when set, instead of opening one by name.
    pub store: Option<Arc<dyn control::Store>>,
    /// Replaces the default attachment folder when set (for example with an S3 store).
    pub blobs: Option<Arc<dyn blob::BlobStore>>,
    /// Folder for attachments; defaults to `<database name>-media` beside the database.
    pub media_dir: Option<String>,
    /// Administrators: owner ids allowed to manage accounts (`CHUCK_ADMINS`, comma separated). In local mode the one
    /// local user is always an administrator.
    pub admins: Vec<String>,
    /// How long a signed-in account is reused before its record is read again (`CHUCK_ACCOUNT_CACHE_SECS`, default 30).
    /// Disabling an account takes effect at once in this process and within this time anywhere else.
    pub account_cache: std::time::Duration,
    /// How often unused files are deleted (`CHUCK_SWEEP_MINUTES`, default 10; 0 turns the scheduled sweep off).
    pub sweep_interval: Option<std::time::Duration>,
    pub providers: auth::Providers,
    /// Browser push alerts for reminders (`CHUCK_PUSH`, default on; `0` turns it off). The signing key is made on first use and
    /// kept in the database.
    pub push: bool,
    /// Who push services should contact about this server: a `mailto:` or `https:` address (`CHUCK_PUSH_SUBJECT`).
    pub push_subject: String,
    /// How often due reminders are sent (`CHUCK_PUSH_SECONDS`, default 30; 0 turns the sender off).
    pub push_interval: Option<std::time::Duration>,
    /// Extra ways of telling people about reminders, beside browser push. See `with_channel`.
    pub channels: Vec<Arc<dyn notify::Channel>>,
    /// Most threads for blocking work: file reads and writes, address checks, push deliveries (`CHUCK_BLOCKING_THREADS`,
    /// default 32). Work beyond that waits its turn.
    pub blocking_threads: usize,
    /// Previews of links on cards, fetched by the server (`CHUCK_LINK_PREVIEWS`, default on; `0` turns them off).
    pub link_previews: bool,
    /// Replaces the built-in fetcher for link previews (for tests, or a fetcher that goes through a proxy).
    pub unfurler: Option<Arc<dyn chuck_data::links::Unfurler>>,
}

impl Options {
    /// `CHUCK_DB` (default `chuck.db`), `CHUCK_ADDR` (default `127.0.0.1:3000`), `CHUCK_MEDIA_DIR` (default: a
    /// `<database name>-media` folder beside the database).
    pub fn from_env() -> Self {
        Self {
            db: std::env::var("CHUCK_DB").unwrap_or_else(|_| "chuck.db".into()),
            addr: std::env::var("CHUCK_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".into()),
            backend: std::env::var("CHUCK_STORE").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| DEFAULT_BACKEND.into()),
            backends: std::collections::HashMap::from([
                (
                    DEFAULT_BACKEND.to_string(),
                    Arc::new(|o: &Options| -> Result<Arc<dyn control::Store>, String> {
                        Ok(Arc::new(sqlite::SqliteStore::open(&o.db).map_err(|e| format!("open database {}: {e:?}", o.db))?))
                    }) as StoreFactory,
                ),
                (
                    "dynamodb".to_string(),
                    // reads CHUCK_DYNAMODB_TABLE and the usual AWS settings; see docs/specs/dynamodb.md
                    Arc::new(|_: &Options| -> Result<Arc<dyn control::Store>, String> {
                        Ok(Arc::new(chuck_store_dynamodb::DynamoStore::new(chuck_store_dynamodb::DynamoConfig::from_env()?)))
                    }) as StoreFactory,
                ),
            ]),
            store: None,
            blobs: None,
            media_dir: std::env::var("CHUCK_MEDIA_DIR").ok().filter(|v| !v.is_empty()),
            admins: std::env::var("CHUCK_ADMINS").unwrap_or_default().split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
            account_cache: std::env::var("CHUCK_ACCOUNT_CACHE_SECS").ok().and_then(|v| v.trim().parse().ok()).map(std::time::Duration::from_secs).unwrap_or(control::DEFAULT_ACCOUNT_CACHE),
            sweep_interval: match std::env::var("CHUCK_SWEEP_MINUTES").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
                Some(0) => None,
                Some(m) => Some(std::time::Duration::from_secs(m * 60)),
                None => Some(std::time::Duration::from_secs(600)),
            },
            providers: auth::Providers::default(),
            push: std::env::var("CHUCK_PUSH").map(|v| !matches!(v.trim(), "0" | "off" | "false")).unwrap_or(true),
            push_subject: std::env::var("CHUCK_PUSH_SUBJECT").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "mailto:chuck-admin@localhost".into()),
            push_interval: match std::env::var("CHUCK_PUSH_SECONDS").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
                Some(0) => None,
                Some(s) => Some(std::time::Duration::from_secs(s)),
                None => Some(std::time::Duration::from_secs(30)),
            },
            channels: Vec::new(),
            link_previews: std::env::var("CHUCK_LINK_PREVIEWS").map(|v| !matches!(v.trim(), "0" | "off" | "false")).unwrap_or(true),
            unfurler: None,
            blocking_threads: std::env::var("CHUCK_BLOCKING_THREADS").ok().and_then(|v| v.trim().parse().ok()).filter(|n: &usize| *n > 0).unwrap_or(chuck_core::blocking::DEFAULT_THREADS),
        }
    }

    /// Adds a way of delivering reminders (email, a chat app, ...). People register targets for it by channel name; the
    /// sender uses it for every target with that name. Implement `notify::Channel`.
    pub fn with_channel(mut self, channel: Arc<dyn notify::Channel>) -> Self {
        self.channels.push(channel);
        self
    }

    /// Makes `CHUCK_AUTH=<name>` select this provider. `build` runs at startup and should read its own settings
    /// and return a clear error for bad configuration.
    pub fn with_provider<F>(mut self, name: &str, build: F) -> Self
    where
        F: Fn() -> Result<Arc<dyn auth::Authenticator>, String> + Send + Sync + 'static,
    {
        self.providers.register(name, Box::new(build)).expect("invalid provider registration");
        self
    }

    pub fn with_store(mut self, store: Arc<dyn control::Store>) -> Self {
        self.store = Some(store);
        self
    }

    /// Makes `CHUCK_STORE=<name>` select a storage backend. `open` runs at start-up and should read its own settings and
    /// return a clear error for bad configuration. Implement `control::Store` for your database (docs/BACKENDS.md).
    pub fn with_backend<F>(mut self, name: &str, open: F) -> Self
    where
        F: Fn(&Options) -> Result<Arc<dyn control::Store>, String> + Send + Sync + 'static,
    {
        self.backends.insert(name.to_string(), Arc::new(open));
        self
    }

    /// The store to serve: the one given with `with_store`, else the backend named by `backend`.
    pub fn open_store(&self) -> Result<Arc<dyn control::Store>, String> {
        if let Some(s) = &self.store {
            return Ok(s.clone());
        }
        match self.backends.get(&self.backend) {
            Some(open) => open(self),
            None => {
                let mut known: Vec<&str> = self.backends.keys().map(String::as_str).collect();
                known.sort();
                Err(format!("unknown storage backend `{}` (CHUCK_STORE); available: {}", self.backend, known.join(", ")))
            }
        }
    }

    pub fn with_admins(mut self, admins: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.admins = admins.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_blobs(mut self, blobs: Arc<dyn blob::BlobStore>) -> Self {
        self.blobs = Some(blobs);
        self
    }
}

/// The backend used when `CHUCK_STORE` is not set.
pub const DEFAULT_BACKEND: &str = "sqlite";

pub async fn run(opts: Options) -> Result<(), String> {
    if !chuck_core::blocking::configure(opts.blocking_threads) {
        eprintln!("note: the blocking pool was already in use; CHUCK_BLOCKING_THREADS={} is ignored", opts.blocking_threads);
    }
    let store = opts.open_store()?;
    let blobs: Arc<dyn blob::BlobStore> = match opts.blobs {
        Some(b) => b,
        None => {
            let dir = opts.media_dir.map(std::path::PathBuf::from).unwrap_or_else(|| blob::FsBlobStore::default_dir(&opts.db));
            Arc::new(blob::FsBlobStore::open(&dir).map_err(|e| format!("open media folder {}: {e}", dir.display()))?)
        }
    };
    let cfg = auth::from_env(&opts.providers).map_err(|e| format!("auth config error: {e}"))?;

    // Refuse to serve unauthenticated on a non-loopback address unless the operator says so explicitly.
    let addr = opts.addr;
    let loopback = addr.parse::<std::net::SocketAddr>().map(|a| a.ip().is_loopback()).unwrap_or(false);
    if cfg.is_local_only && !loopback {
        if std::env::var("CHUCK_ALLOW_INSECURE").as_deref() == Ok("1") {
            eprintln!("WARNING: serving without authentication on {addr} (CHUCK_ALLOW_INSECURE=1)");
        } else {
            return Err(format!("refusing to listen on {addr} without authentication: set CHUCK_AUTH or CHUCK_ALLOW_INSECURE=1"));
        }
    }

    let mut admins: std::collections::HashSet<String> = opts.admins.into_iter().collect();
    if cfg.is_local_only {
        admins.insert("local".into());
    }
    if admins.is_empty() {
        eprintln!("note: no administrators configured (CHUCK_ADMINS); nobody can manage accounts");
    }
    let records: Arc<dyn notify::NotifyRecords> = store.clone();
    let mut state = api::AppState::new(store, cfg.auth, blobs).with_admins(admins).with_account_cache(opts.account_cache);
    if opts.link_previews {
        let u: Arc<dyn chuck_data::links::Unfurler> = match opts.unfurler {
            Some(u) => u,
            // Never for a real server: lets the browser tests preview a fake site on this machine.
            None if std::env::var("CHUCK_LINK_PREVIEWS_ALLOW_LOCAL").as_deref() == Ok("1") => {
                eprintln!("WARNING: link previews may fetch from this machine and private networks (CHUCK_LINK_PREVIEWS_ALLOW_LOCAL=1); for tests only");
                Arc::new(chuck_unfurl::WebUnfurler::allowing_local())
            }
            None => Arc::new(chuck_unfurl::WebUnfurler::new()),
        };
        state = state.with_link_previews(u);
    }
    let mut channels = opts.channels;
    if opts.push {
        let subject = opts.push_subject;
        let key = records.setting_or_init("webpush_vapid_key", chuck_webpush::Vapid::generate(&subject).private_key()).await.map_err(|e| format!("push key: {e:?}"))?;
        let push = Arc::new(chuck_webpush::WebPush::new(chuck_webpush::Vapid::from_private_key(&key, &subject).map_err(|e| format!("push key: {e}"))?));
        state = state.with_webpush(push.clone());
        channels.push(push);
    }
    if let (Some(every), false) = (opts.push_interval, channels.is_empty()) {
        spawn_reminder_sender(Arc::new(admin::reminders::ReminderDispatcher::new(records, channels)), every);
    }
    if let Some(every) = opts.sweep_interval {
        spawn_sweeper(state.admin.clone(), every);
    }
    let app = api::router(state);
    let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| format!("bind {addr}: {e}"))?;
    println!("chuck listening on http://{addr} (auth: {})", cfg.names.join(","));
    axum::serve(listener, app).await.map_err(|e| e.to_string())
}

/// Sends due reminders to the people who asked to be told, for as long as the server runs.
fn spawn_reminder_sender(dispatcher: Arc<admin::reminders::ReminderDispatcher>, every: std::time::Duration) {
    tokio::spawn(async move {
        loop {
            match dispatcher.tick().await {
                Ok(r) if r.delivered > 0 || r.targets_removed > 0 => println!("sent reminders: {} delivered, {} left, {} devices removed", r.delivered, r.left, r.targets_removed),
                Ok(_) => {}
                Err(e) => eprintln!("sending reminders failed: {e:?}"),
            }
            tokio::time::sleep(every).await;
        }
    });
}

/// Deletes unused files now and then, for as long as the server runs. The first pass waits a little so that start-up is
/// not slowed down.
fn spawn_sweeper(admin: Arc<admin::AdminService>, every: std::time::Duration) {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(30).min(every)).await;
        loop {
            match admin.sweep_unattended(admin::SWEEP_GRACE_SECS).await {
                Ok(r) if r.removed > 0 || r.failed > 0 => println!("swept unused files: {} removed, {} failed", r.removed, r.failed),
                Ok(_) => {}
                Err(e) => eprintln!("sweeping unused files failed: {e:?}"),
            }
            tokio::time::sleep(every).await;
        }
    });
}
