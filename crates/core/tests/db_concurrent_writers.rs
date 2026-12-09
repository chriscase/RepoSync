//! The daemon keeps several SQLite connections to one database file (the
//! engine, the web API, the scheduler). A write on one of them must wait for a
//! write on another, never fail with "database is locked".

use reposync_core::db::Database;
use std::sync::{Arc, Barrier};

fn hammer(db: Database, start: Arc<Barrier>, name: &'static str, rounds: usize) -> Vec<String> {
    let mut failures = Vec::new();
    start.wait();
    for round in 0..rounds {
        let key = format!("{name}_{}", round % 7);
        if let Err(error) = db.set_state(&key, &round.to_string()) {
            failures.push(format!("{name} set_state round {round}: {error}"));
        }
        if let Err(error) = db.set_watermark(&key, &round.to_string()) {
            failures.push(format!("{name} set_watermark round {round}: {error}"));
        }
        if let Err(error) = db.delete_kv_state(&key) {
            failures.push(format!("{name} delete_kv_state round {round}: {error}"));
        }
    }
    failures
}

#[test]
fn writes_on_separate_connections_wait_for_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let (first, _owner) = Database::open_with_exclusive_owner(dir.path()).unwrap();
    let path = dir.path().join("reposync.db");
    let names = ["engine", "web", "scheduler", "other"];
    let start = Arc::new(Barrier::new(names.len()));
    let mut handles = Vec::new();
    let mut first = Some(first);
    for name in names {
        let db = first
            .take()
            .unwrap_or_else(|| Database::new(&path).unwrap());
        let start = Arc::clone(&start);
        handles.push(std::thread::spawn(move || hammer(db, start, name, 400)));
    }
    let failures: Vec<String> = handles
        .into_iter()
        .flat_map(|handle| handle.join().unwrap())
        .collect();
    assert!(
        failures.is_empty(),
        "{} writes failed, first: {}",
        failures.len(),
        failures[0]
    );
}
