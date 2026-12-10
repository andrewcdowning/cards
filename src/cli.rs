//! Command-line helpers that run against a local database instead of starting the server.

use crate::tagmodel::training_docs;
use crate::{tagging, Options, DEFAULT_BACKEND};

const USAGE: &str = "usage: cards eval-tags [--db PATH] [--owner ID]

Leave-one-out evaluation of tag suggestions on your own notes: how often the hidden tag is suggested,
precision and recall at each confidence cutoff, and whether the stated confidence matches reality.
--db defaults to $CARDS_DB or cards.db. --owner is only needed when the database holds several owners.
Uses the storage backend named by $CARDS_STORE (default sqlite).";

/// Returns the process exit code.
pub async fn eval_tags(args: &[String]) -> i32 {
    let mut opts = Options::from_env();
    let mut owner: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--db" => match it.next() {
                Some(v) => opts.db = v.clone(),
                None => return usage_error("--db needs a value"),
            },
            "--owner" => match it.next() {
                Some(v) => owner = Some(v.clone()),
                None => return usage_error("--owner needs a value"),
            },
            "-h" | "--help" => {
                println!("{USAGE}");
                return 0;
            }
            other => return usage_error(&format!("unknown argument `{other}`")),
        }
    }
    let db = opts.db.clone();
    // A mistyped path must not quietly create an empty database; only a file-based backend has a path to check.
    if opts.backend == DEFAULT_BACKEND && !std::path::Path::new(&db).exists() {
        eprintln!("database not found: {db}\n{USAGE}");
        return 2;
    }
    let store = match opts.open_store() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot open the data: {e}");
            return 2;
        }
    };
    let owners = match store.owners().await {
        Ok(o) => o,
        Err(e) => {
            eprintln!("cannot read {db}: {e:?}");
            return 2;
        }
    };
    let owner = match (owner, owners.as_slice()) {
        (Some(o), _) => o,
        (None, [(only, _)]) => only.clone(),
        (None, []) => {
            eprintln!("{db} has no notes yet");
            return 2;
        }
        (None, many) => {
            eprintln!("{db} holds several owners; pick one with --owner:");
            for (o, n) in many {
                eprintln!("  {o}  ({n} notes)");
            }
            return 2;
        }
    };
    match training_docs(&*store, &owner).await {
        Ok(docs) => {
            println!("owner: {owner}\n");
            print!("{}", tagging::evaluate(&docs));
            0
        }
        Err(e) => {
            eprintln!("cannot read notes: {e:?}");
            2
        }
    }
}

fn usage_error(msg: &str) -> i32 {
    eprintln!("{msg}\n{USAGE}");
    2
}
