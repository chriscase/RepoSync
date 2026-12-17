//! #404: compare what was recorded to raw, published commit objects, never
//! the configured mapping or Git's mailmap-aware display. Local fixtures only.
use reposync_core::{
    auto_reconcile::reconcile_held_external_writes,
    config::{AppConfig, IdentityConfig, SvnLayout},
    db::{
        git_push_operations::GitPushOperationState, import_operations::import_target_fingerprint,
        Database,
    },
    errors::SyncError,
    file_policy::FilePolicy,
    git::GitClient,
    git_push::apply_git_push_reconciliation,
    identity::IdentityMapper,
    import::{run_full_import, ImportConfig, ImportOutcome, ImportRunState},
    models::Repository,
    svn::SvnClient,
    sync_engine::SyncEngine,
};
use std::{
    fs,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
};

const EDGES: &[&str] = &["lead", "trail", "quoted"];
const ID: &str = "author-404";
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn run(dir: &Path, program: &str, args: &[&str]) -> String {
    let out = Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("NOT RUN: {program} is required: {e}"));
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn submit(dir: &Path, user: &str) {
    let wc = dir.join("wc");
    fs::write(wc.join(user), user).unwrap();
    run(&wc, "svn", &["add", user]);
    run(
        &wc,
        "svn",
        &[
            "commit",
            "--username",
            user,
            "--non-interactive",
            "-m",
            &format!("Add {user}"),
        ],
    );
    assert_eq!(run(dir, "svnlook", &["author", "svn"]).trim_end(), user);
    assert_eq!(run(dir, "svnlook", &["cat", "svn", user]), user);
}

fn published_author(dir: &Path, sha: &str, user: &str) -> String {
    let bare = dir.join("origin.git");
    assert_eq!(run(&bare, "git", &["show", &format!("{sha}:{user}")]), user);
    let raw = run(&bare, "git", &["cat-file", "-p", sha]);
    let author = raw
        .lines()
        .find_map(|s| s.strip_prefix("author "))
        .unwrap()
        .rsplitn(3, ' ')
        .nth(2)
        .unwrap();
    assert_eq!(author, format!("Ada  Example <{user}@example.invalid>"));
    author.to_owned()
}

fn mapping_errors(
    dir: &Path,
    db: &Database,
    repo: Option<&str>,
    rev: i64,
    sha: &str,
    user: &str,
) -> Vec<String> {
    let author = published_author(dir, sha, user);
    let conn = db.conn();
    let mut q = conn
        .prepare(
            "SELECT git_sha, svn_author, git_author FROM commit_map
        WHERE repo_id IS ?1 AND svn_rev=?2 AND direction='svn_to_git'",
        )
        .unwrap();
    let authors = q
        .query_map(rusqlite::params![repo, rev], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    if authors == [(sha.to_owned(), user.to_owned(), author.to_owned())] {
        vec![]
    } else {
        vec![format!(
            "r{rev} {user}: commit {author:?}, commit_map {authors:?}"
        )]
    }
}

async fn check(import_users: &[&str], team_users: &[&str]) {
    let _serial = SERIAL.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    exercise(tmp.path(), import_users, team_users, Run::Managed).await;
}

#[derive(PartialEq)]
enum Run {
    Managed,
    DirectImport,
    LostReply,
}

async fn exercise(root: &Path, import_users: &[&str], team_users: &[&str], mode: Run) {
    let bridge = root.join("bridge");
    let bare = root.join("origin.git");
    let data = root.join("data");
    fs::create_dir(&data).unwrap();
    let url = reqwest::Url::from_directory_path(root.join("svn"))
        .unwrap()
        .to_string();
    let url = url.trim_end_matches('/');
    run(root, "svnadmin", &["create", "svn"]);
    run(root, "svn", &["checkout", url, "wc"]);
    for user in import_users {
        submit(root, user);
    }
    run(
        root,
        "git",
        &["init", "--bare", "--initial-branch=main", "origin.git"],
    );
    run(root, "git", &["init", "--initial-branch=main", "bridge"]);
    run(
        &bridge,
        "git",
        &[
            "remote",
            "add",
            "origin",
            reqwest::Url::from_directory_path(&bare)
                .unwrap()
                .as_str()
                .trim_end_matches('/'),
        ],
    );

    let mapping_file = root.join("authors.toml");
    fs::write(
        &mapping_file,
        r#"[authors]
plain = {name = 'Ada  Example', email = 'plain@example.invalid'}
lead = {name = ' Ada  Example', email = 'lead@example.invalid'}
trail = {name = 'Ada  Example ', email = 'trail@example.invalid'}
quoted = {name = '"Ada  Example"', email = 'quoted@example.invalid'}
empty = {name = ' " " ', email = 'empty@example.invalid'}
"#,
    )
    .unwrap();
    let mapper = IdentityMapper::new(&IdentityConfig {
        mapping_file: Some(mapping_file),
        ..Default::default()
    })
    .unwrap();
    let db = Database::open_cli_writer(&data).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    let repo = Repository {
        id: ID.into(),
        name: ID.into(),
        svn_url: url.into(),
        svn_branch: String::new(),
        svn_username: String::new(),
        git_provider: "local".into(),
        git_api_url: format!("file://{}", root.display()),
        git_repo: "origin".into(),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 5,
        lfs_threshold_mb: 0,
        auto_merge: false,
        enabled: true,
        created_by: None,
        parent_id: None,
        created_at: now.clone(),
        updated_at: now,
        last_svn_rev: 0,
        last_git_sha: String::new(),
        last_sync_at: None,
        sync_status: "idle".into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    };
    let repo_id = (mode != Run::DirectImport).then_some(ID);
    let operation_id = repo_id.map(|id| {
        db.insert_repository(&repo).unwrap();
        let op = db
            .create_import_operation(
                id,
                "fixture",
                "author-import",
                &import_target_fingerprint(&repo, &bridge),
            )
            .unwrap();
        db.start_import_operation(id, &op.id).unwrap();
        op.id
    });
    let svn = SvnClient::new(url, "", "");
    let result = run_full_import(
        &svn.for_team_import(),
        &Arc::new(Mutex::new(GitClient::new(&bridge).unwrap())),
        &mapper,
        &db,
        &FilePolicy::new(0, Vec::new()),
        &ImportConfig {
            committer_name: "Fixture".into(),
            committer_email: "fixture@example.invalid".into(),
            remote_name: "origin".into(),
            branch: "main".into(),
            push_token: None,
            message_prefix: None,
            trunk_path: String::new(),
        },
        ImportRunState {
            progress: Default::default(),
            ws_broadcast: None,
            repo_id: repo_id.map(str::to_owned),
            operation_id: operation_id.clone(),
            cancel_signal: None,
        },
    )
    .await;
    if import_users == ["empty"] {
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("Git import commit failed"), "{error}");
        assert_eq!(run(&bare, "git", &["for-each-ref", "refs/heads/"]), "");
        assert_eq!(
            db.conn()
                .query_row("SELECT count(*) FROM commit_map", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        return;
    }
    let ImportOutcome::Completed {
        commits,
        svn_rev,
        git_sha,
    } = result.unwrap()
    else {
        panic!("import not completed")
    };
    assert_eq!(commits as usize, import_users.len());
    if let Some(op) = operation_id {
        db.complete_import_operation(ID, &op, svn_rev, &git_sha)
            .unwrap();
    }
    let history = run(&bare, "git", &["rev-list", "--reverse", "refs/heads/main"]);
    assert_eq!(history.lines().count(), import_users.len());
    let mut errors = Vec::new();
    for (i, (sha, user)) in history.lines().zip(import_users).enumerate() {
        errors.extend(mapping_errors(root, &db, repo_id, i as i64 + 1, sha, user));
    }
    if !team_users.is_empty() {
        let mut config: AppConfig = toml::from_str(&format!(
            r#"
[daemon]
data_dir = "{}"
[svn]
url = "{url}"
username = ""
[github]
repo = "fixture/author"
"#,
            data.display()
        ))
        .unwrap();
        config.svn.layout = SvnLayout::Custom;
        config.svn.password = Some(String::new());
        config.github.token = Some(String::new());
        let mut engine = SyncEngine::new(
            config,
            db,
            svn,
            GitClient::new(&bridge).unwrap(),
            Arc::new(mapper),
        );
        engine.set_repo_id(ID.into());
        let quiet = engine.run_sync_cycle().await.unwrap();
        assert_eq!((quiet.svn_to_git_count, quiet.git_to_svn_count), (0, 0));
        for (i, user) in team_users.iter().copied().enumerate() {
            submit(root, user);
            let rev = svn_rev + i as i64 + 1;
            if mode == Run::LostReply {
                assert!(errors.is_empty(), "{}", errors.join("\n"));
                let failure = engine.run_sync_cycle().await.unwrap_err();
                assert!(
                    matches!(
                        &failure,
                        SyncError::GitPushHeld { reason, .. } if reason == "lost_push_reply"
                    ),
                    "{failure}"
                );
                // Leave the durable intent and writer lease for a fresh process.
                std::process::exit(42);
            }
            if user == "empty" {
                let failure = engine.run_sync_cycle().await.unwrap_err().to_string();
                assert!(failure.contains("git commit failed"), "{failure}");
                assert_eq!(
                    run(&bare, "git", &["rev-parse", "refs/heads/main"]).trim_end(),
                    git_sha
                );
                assert!(engine.db().latest_git_push_operation(ID).unwrap().is_none());
                assert_eq!(
                    engine
                        .db()
                        .conn()
                        .query_row("SELECT count(*) FROM commit_map", [], |r| r
                            .get::<_, i64>(0))
                        .unwrap(),
                    1
                );
                break;
            }
            let stats = engine.run_sync_cycle().await.unwrap();
            assert_eq!((stats.svn_to_git_count, stats.git_to_svn_count), (1, 0));
            let sha = run(&bare, "git", &["rev-parse", "refs/heads/main"]);
            let sha = sha.trim_end();
            let receipt = engine.db().latest_git_push_operation(ID).unwrap().unwrap();
            assert_eq!(receipt.state, GitPushOperationState::Completed);
            assert_eq!(receipt.last_confirmed_git_sha.as_deref(), Some(sha));
            assert_eq!(receipt.source_svn_rev, rev);
            assert_eq!(
                receipt.source_svn_author, user,
                "SVN source identity must not be replaced by Git identity"
            );
            errors.extend(mapping_errors(root, engine.db(), repo_id, rev, sha, user));
            assert_eq!(
                serde_json::to_value(&receipt).unwrap()["git_author"],
                published_author(root, sha, user)
            );
            let audit_author: String = engine
                .db()
                .conn()
                .query_row(
                    "SELECT author FROM audit_log WHERE repo_id=?1 AND svn_rev=?2 AND git_sha=?3
                 AND action='sync_cycle' AND direction='svn_to_git' AND success=1",
                    rusqlite::params![ID, rev, sha],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(audit_author, user);
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_import_records_the_published_git_author() {
    check(EDGES, &[]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_cycle_records_the_published_git_author() {
    check(&["plain"], EDGES).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_author_preserves_internal_spaces() {
    check(&["plain"], &[]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_edge_name_rejected_without_a_mapping() {
    check(&["empty"], &[]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_rejects_all_edge_name_before_publication() {
    check(&["plain"], &["empty"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_import_records_the_published_git_author() {
    let _serial = SERIAL.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    exercise(tmp.path(), EDGES, &[], Run::DirectImport).await;
}

const CHILD_DIR: &str = "REPOSYNC_404_CHILD_DIR";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_recovers_one_mapping_after_lost_push_reply() {
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        exercise(Path::new(&dir), &["plain"], &["quoted"], Run::LostReply).await;
        panic!("the child must stop before finalization");
    }
    restart(Recovery::Automatic).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_recovers_old_intent_by_published_oid() {
    restart(Recovery::OldIntent).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_recovery_preserves_existing_mappings() {
    restart(Recovery::ConflictingRow).await;
    restart(Recovery::MatchingRow).await;
}

#[derive(PartialEq)]
enum Recovery {
    Automatic,
    OldIntent,
    ConflictingRow,
    MatchingRow,
}

async fn restart(case: Recovery) {
    let _serial = SERIAL.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // Only this child and this pair see the existing debug hook. Never change
    // the test runner's environment or keep the child's engine in memory.
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "team_recovers_one_mapping_after_lost_push_reply",
            "--nocapture",
        ])
        .env(CHILD_DIR, root)
        .env(format!("REPOSYNC_GIT_PUSH_LOST_REPLY__{ID}"), "1")
        .output()
        .unwrap();
    assert_eq!(child.status.code(), Some(42), "{child:?}");

    let bare = root.join("origin.git");
    let bridge = root.join("bridge");
    let tip = run(&bare, "git", &["rev-parse", "refs/heads/main"]);
    let sha = tip.trim_end();
    let author = published_author(root, sha, "quoted");
    let db = Database::open_cli_writer(root.join("data")).unwrap();
    let _busy = reposync_core::busy::try_acquire(ID).unwrap();
    let held = db.active_git_push_operation(ID).unwrap().unwrap();
    assert_eq!(held.state, GitPushOperationState::ReconciliationRequired);
    assert_eq!(held.intended_local_git_sha, sha);
    assert_eq!(held.source_svn_rev, 2);
    assert_eq!(held.source_svn_author, "quoted");
    let key = format!("svn_to_git_push_v1:document:{}", held.id);
    if case == Recovery::OldIntent {
        let mut doc: serde_json::Value =
            serde_json::from_str(&db.get_state(&key).unwrap().unwrap()).unwrap();
        doc.as_object_mut().unwrap().remove("git_author");
        doc["state"] = "running".into();
        doc["outcome_detail"] = serde_json::Value::Null;
        db.set_state(&key, &doc.to_string()).unwrap();
        // The checkout no longer names the published commit and the mapping
        // file is gone. The old journal still pins the right object.
        run(
            &bridge,
            "git",
            &["checkout", "--detach", &held.pre_push_git_sha],
        );
        fs::remove_file(root.join("authors.toml")).unwrap();
    }
    db.hold_interrupted_git_pushes().unwrap();
    let repo = db.get_repository(ID).unwrap().unwrap();
    assert_eq!(repo.last_svn_rev, 1);
    assert_eq!(repo.last_git_sha, held.pre_push_git_sha);
    assert_eq!(db.list_commit_map(10).unwrap().len(), 1);
    let git = GitClient::new(&bridge).unwrap();
    if case == Recovery::Automatic {
        let svn = SvnClient::new(&repo.svn_url, "", "");
        let result = reconcile_held_external_writes(&db, &repo, &svn, Some(&bridge))
            .await
            .unwrap();
        assert_eq!(result.attempts.len(), 1);
        assert!(result.attempts[0].finalized, "{result:?}");
    } else {
        let existing = match case {
            Recovery::ConflictingRow => Some("Old Author <old@example.invalid>"),
            Recovery::MatchingRow => Some(author.as_str()),
            _ => None,
        };
        if let Some(prior) = existing {
            db.conn().execute(
                "INSERT INTO commit_map (repo_id, svn_rev, git_sha, direction, svn_author, git_author, synced_at)
                 VALUES (?1, 2, ?2, 'svn_to_git', 'quoted', ?3, '2025-01-01T00:00:00Z')",
                [ID, sha, prior],
            ).unwrap();
        }
        let result = apply_git_push_reconciliation(&db, ID, &held.id, &git).unwrap();
        assert!(!result.resume_authorized);
        if let Some(prior) = existing {
            let rows = db.list_commit_map(10).unwrap();
            assert_eq!(rows.len(), 2);
            let row = rows.iter().find(|r| r.svn_rev == 2).unwrap();
            assert_eq!(row.git_author, prior);
            assert_eq!(row.synced_at, "2025-01-01T00:00:00Z");
        }
        if case == Recovery::ConflictingRow {
            assert!(!result.finalized);
            assert_eq!(
                db.active_git_push_operation(ID).unwrap().unwrap().id,
                held.id
            );
            assert_eq!(db.get_repo_watermark(ID).unwrap(), (1, repo.last_git_sha));
            let records: i64 = db
                .conn()
                .query_row(
                    "SELECT count(*) FROM sync_records WHERE repo_id=?1 AND svn_rev=2",
                    [ID],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(records, 0);
            assert_eq!(run(&bare, "git", &["rev-parse", "refs/heads/main"]), tip);
            return;
        }
        assert!(result.finalized);
    }
    assert!(db.active_git_push_operation(ID).unwrap().is_none());
    let done = db.latest_git_push_operation(ID).unwrap().unwrap();
    assert_eq!(done.id, held.id);
    assert_eq!(done.state, GitPushOperationState::Completed);
    assert_eq!(done.last_confirmed_git_sha.as_deref(), Some(sha));
    assert_eq!(done.source_svn_author, "quoted");
    // A repeated admin request must return the same receipt without another write.
    let repeated = apply_git_push_reconciliation(&db, ID, &held.id, &git).unwrap();
    assert_eq!(repeated.operation, done);
    assert_eq!(run(&bare, "git", &["rev-parse", "refs/heads/main"]), tip);
    assert_eq!(run(root, "svnlook", &["youngest", "svn"]).trim_end(), "2");
    assert_eq!(db.get_repo_watermark(ID).unwrap(), (2, sha.to_owned()));
    assert_eq!(
        db.get_repository(ID).unwrap().unwrap().total_syncs,
        repo.total_syncs + 1
    );
    let records: (i64, String) = db
        .conn()
        .query_row(
            "SELECT count(*), author FROM sync_records WHERE repo_id=?1 AND svn_rev=2
         AND git_sha=?2 AND status='applied' AND direction='svn_to_git'",
            [ID, sha],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(records, (1, "quoted".into()));
    let errors = mapping_errors(root, &db, Some(ID), 2, sha, "quoted");
    assert!(errors.is_empty(), "{}", errors.join("\n"));
    let stored: serde_json::Value =
        serde_json::from_str(&db.get_state(&key).unwrap().unwrap()).unwrap();
    assert_eq!(stored["git_author"], author);
}
