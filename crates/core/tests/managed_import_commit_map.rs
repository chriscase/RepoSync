//! Managed import writers must tag `commit_map.repo_id` for every mapping row.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use tokio::sync::RwLock;

use reposync_core::db::import_operations::import_target_fingerprint;
use reposync_core::db::Database;
use reposync_core::file_policy::FilePolicy;
use reposync_core::git::GitClient;
use reposync_core::identity::mapper::IdentityMapper;
use reposync_core::import::{
    ImportConfig, ImportOutcome, ImportPhase, ImportProgress, ImportRunState,
};
use reposync_core::models::Repository;
use reposync_core::snapshot::{resolve_snapshot_pin, SnapshotRevision};
use reposync_core::svn::SvnClient;
use reposync_core::writer_fence;
use tempfile::TempDir;

fn toolchain_available() -> bool {
    ["svn", "svnadmin", "git"].iter().all(|tool| {
        Command::new(tool)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

fn create_svn_repo(dir: &Path) -> String {
    let repo_dir = dir.join("svn_repo");
    assert!(Command::new("svnadmin")
        .args(["create", repo_dir.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    let hook = repo_dir.join("hooks/pre-revprop-change");
    std::fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    format!("file://{}", repo_dir.display())
}

fn svn_checkout(url: &str, wc_path: &Path) {
    assert!(Command::new("svn")
        .args([
            "checkout",
            url,
            wc_path.to_str().unwrap(),
            "--non-interactive"
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .status()
        .unwrap()
        .success());
}

fn svn_commit_file(wc_path: &Path, filename: &str, content: &str, message: &str) -> i64 {
    let file_path = wc_path.join(filename);
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&file_path, content).unwrap();
    let status = Command::new("svn")
        .args(["status", file_path.to_str().unwrap()])
        .output()
        .unwrap();
    if String::from_utf8_lossy(&status.stdout).contains('?') {
        assert!(Command::new("svn")
            .args(["add", file_path.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
    }
    let output = Command::new("svn")
        .args([
            "commit",
            "-m",
            message,
            wc_path.to_str().unwrap(),
            "--non-interactive",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Committed revision ")
                .map(|rev| rev.trim_end_matches('.').parse::<i64>().unwrap())
        })
        .expect("committed revision")
}

fn setup_git_with_bare_origin(
    work_dir: &Path,
    bare_dir: &Path,
) -> Arc<std::sync::Mutex<GitClient>> {
    git2::Repository::init_bare(bare_dir).unwrap();
    let git_client = GitClient::init(work_dir).unwrap();
    let repo = git2::Repository::open(work_dir).unwrap();
    repo.remote("origin", bare_dir.to_str().unwrap()).unwrap();
    // Match `import_config().branch` (`main`) so publication can succeed.
    assert!(Command::new("git")
        .args(["checkout", "-B", "main"])
        .current_dir(work_dir)
        .status()
        .unwrap()
        .success());
    Arc::new(std::sync::Mutex::new(git_client))
}

fn insert_managed_repo(
    db: &Database,
    repo_id: &str,
    svn_url: &str,
    git_workdir: &Path,
) -> Repository {
    let now = chrono::Utc::now().to_rfc3339();
    let repo = Repository {
        id: repo_id.into(),
        name: "Managed".into(),
        svn_url: svn_url.into(),
        svn_branch: String::new(),
        svn_username: String::new(),
        git_provider: "local".into(),
        git_api_url: format!("file://{}", git_workdir.display()),
        git_repo: "managed/repo".into(),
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
    db.insert_repository(&repo).unwrap();
    repo
}

fn assert_commit_map_rows_tagged(db: &Database, repo_id: &str) {
    let null_rows: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM commit_map WHERE direction='svn_to_git' AND repo_id IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        null_rows, 0,
        "managed import must not leave NULL-repo_id commit_map rows"
    );
    let tagged_rows: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM commit_map WHERE direction='svn_to_git' AND repo_id = ?1",
            [repo_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        tagged_rows > 0,
        "managed import must write at least one scoped commit_map row"
    );
}

fn import_run_state(repo_id: &str, operation_id: &str) -> ImportRunState {
    ImportRunState {
        progress: Arc::new(RwLock::new(ImportProgress::default())),
        ws_broadcast: None,
        repo_id: Some(repo_id.to_string()),
        operation_id: Some(operation_id.to_string()),
        cancel_signal: None,
    }
}

fn import_config() -> ImportConfig {
    ImportConfig {
        committer_name: "Test User".into(),
        committer_email: "test@example.com".into(),
        remote_name: "origin".into(),
        branch: "main".into(),
        push_token: None,
        message_prefix: None,
        trunk_path: String::new(),
    }
}

#[tokio::test]
async fn managed_imports_tag_commit_map_repo_id() {
    let _serial = managed_import_test_lock().lock().await;
    if !toolchain_available() {
        eprintln!("SKIPPED: svn/svnadmin/git not found in PATH");
        return;
    }

    managed_snapshot_import_tags_commit_map_repo_id().await;
    managed_full_import_tags_commit_map_repo_id().await;
}

async fn managed_snapshot_import_tags_commit_map_repo_id() {
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("svn_wc");
    svn_checkout(&svn_url, &wc);
    svn_commit_file(&wc, "snapshot.txt", "snapshot baseline\n", "snapshot r1");

    let git_work = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work, &bare);

    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db = Database::new(data_dir.join("state.db")).unwrap();
    db.initialize().unwrap();
    let _fence = writer_fence::claim(&db, &data_dir).unwrap();

    let repo_id = "managed-snapshot";
    let repo = insert_managed_repo(&db, repo_id, &svn_url, &git_work);
    let fingerprint = import_target_fingerprint(&repo, &git_work);
    let op = db
        .create_import_operation(repo_id, "admin", "snapshot-import", &fingerprint)
        .unwrap();
    let pin = resolve_snapshot_pin(&SvnClient::new(&svn_url, "", ""), SnapshotRevision::Head)
        .await
        .unwrap();
    db.pin_snapshot_import(repo_id, &op.id, pin.clone())
        .unwrap();
    db.start_import_operation(repo_id, &op.id).unwrap();

    let outcome = reposync_core::import::run_snapshot_import(
        &SvnClient::new(&svn_url, "", ""),
        &git_client,
        &db,
        &FilePolicy::new(0, Vec::new()),
        &import_config(),
        &pin,
        import_run_state(repo_id, &op.id),
    )
    .await
    .expect("snapshot import must succeed");
    assert!(
        matches!(
            outcome,
            ImportOutcome::Completed { commits: 1, .. }
                | ImportOutcome::ReconciliationRequired { commits: 1, .. }
        ),
        "snapshot import outcome: {:?}",
        outcome
    );
    assert_commit_map_rows_tagged(&db, repo_id);
}

async fn managed_full_import_tags_commit_map_repo_id() {
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("svn_wc");
    svn_checkout(&svn_url, &wc);
    svn_commit_file(&wc, "one.txt", "first\n", "r1");
    svn_commit_file(&wc, "two.txt", "second\n", "r2");

    let git_work = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work, &bare);

    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db = Database::new(data_dir.join("state.db")).unwrap();
    db.initialize().unwrap();
    let _fence = writer_fence::claim(&db, &data_dir).unwrap();

    let repo_id = "managed-full";
    let repo = insert_managed_repo(&db, repo_id, &svn_url, &git_work);
    let fingerprint = import_target_fingerprint(&repo, &git_work);
    let op = db
        .create_import_operation(repo_id, "admin", "full-import", &fingerprint)
        .unwrap();
    db.start_import_operation(repo_id, &op.id).unwrap();

    let identity_mapper =
        IdentityMapper::new(&reposync_core::config::IdentityConfig::default()).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let outcome = reposync_core::import::run_full_import(
        &SvnClient::new(&svn_url, "", ""),
        &git_client,
        &identity_mapper,
        &db,
        &FilePolicy::new(0, Vec::new()),
        &import_config(),
        ImportRunState {
            progress: Arc::new(RwLock::new(ImportProgress {
                phase: ImportPhase::Importing,
                ..ImportProgress::default()
            })),
            ws_broadcast: None,
            repo_id: Some(repo_id.to_string()),
            operation_id: Some(op.id.clone()),
            cancel_signal: Some(cancel),
        },
    )
    .await
    .expect("full import must succeed");
    assert!(
        matches!(
            outcome,
            ImportOutcome::Completed { commits, .. } if commits >= 1
        ) || matches!(
            outcome,
            ImportOutcome::ReconciliationRequired { commits, .. } if commits >= 1
        ),
        "full import outcome: {:?}",
        outcome
    );
    assert_commit_map_rows_tagged(&db, repo_id);
}

fn run_checked(program: &str, dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Every commit of a full-history import holds exactly what SVN holds at its
/// revision: binary files, bytes that are not UTF-8, carriage returns and empty
/// files included. A text patch cannot carry these, so each such revision must
/// come from the export.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_import_commits_hold_exact_svn_content_at_every_revision() {
    if !toolchain_available() {
        panic!("svn, svnadmin and git are required");
    }
    let _guard = managed_import_test_lock().lock().await;
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("svn_wc");
    svn_checkout(&svn_url, &wc);
    let binary = |seed: u8| -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0".to_vec();
        bytes.extend((0..3000u32).map(|i| (i as u8).wrapping_mul(29).wrapping_add(seed)));
        bytes
    };
    let revisions: Vec<Vec<(&str, Option<Vec<u8>>)>> = vec![
        vec![("plain.txt", Some(b"first\n".to_vec()))],
        vec![
            ("logo.png", Some(binary(1))),
            ("plain.txt", Some(b"first\nsecond\n".to_vec())),
        ],
        vec![("latin1.txt", Some(b"caf\xe9\n".to_vec()))],
        vec![("latin1.txt", Some(b"caf\xe9\nna\xefve\n".to_vec()))],
        vec![("crlf.txt", Some(b"one\r\ntwo\r\n".to_vec()))],
        vec![(
            "crlf.txt",
            Some(b"one\r\ntwo changed\r\nthree\r\n".to_vec()),
        )],
        vec![("empty.txt", Some(Vec::new()))],
        vec![("logo.png", Some(binary(2)))],
        vec![
            ("logo.png", None),
            ("empty.txt", Some(b"filled\n".to_vec())),
        ],
    ];
    for (index, files) in revisions.iter().enumerate() {
        for (name, content) in files {
            match content {
                Some(bytes) => std::fs::write(wc.join(name), bytes).unwrap(),
                None => {
                    run_checked("svn", &wc, &["rm", "--quiet", name]);
                }
            }
        }
        run_checked("svn", &wc, &["add", "--force", "--quiet", "."]);
        run_checked(
            "svn",
            &wc,
            &[
                "commit",
                "--quiet",
                "-m",
                &format!("revision {}", index + 1),
                "--username",
                "fixture",
                "--non-interactive",
            ],
        );
    }

    let git_work = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work, &bare);
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db = Database::new(data_dir.join("state.db")).unwrap();
    db.initialize().unwrap();
    let _fence = writer_fence::claim(&db, &data_dir).unwrap();
    let repo_id = "managed-full-content";
    let repo = insert_managed_repo(&db, repo_id, &svn_url, &git_work);
    let fingerprint = import_target_fingerprint(&repo, &git_work);
    let op = db
        .create_import_operation(repo_id, "admin", "full-import-content", &fingerprint)
        .unwrap();
    db.start_import_operation(repo_id, &op.id).unwrap();
    let identity_mapper =
        IdentityMapper::new(&reposync_core::config::IdentityConfig::default()).unwrap();
    let outcome = reposync_core::import::run_full_import(
        &SvnClient::new(&svn_url, "", ""),
        &git_client,
        &identity_mapper,
        &db,
        &FilePolicy::new(0, Vec::new()),
        &import_config(),
        ImportRunState {
            progress: Arc::new(RwLock::new(ImportProgress {
                phase: ImportPhase::Importing,
                ..ImportProgress::default()
            })),
            ws_broadcast: None,
            repo_id: Some(repo_id.to_string()),
            operation_id: Some(op.id.clone()),
            cancel_signal: Some(Arc::new(AtomicBool::new(false))),
        },
    )
    .await
    .expect("full import must succeed");
    assert!(
        matches!(
            outcome,
            ImportOutcome::Completed { commits, .. }
                | ImportOutcome::ReconciliationRequired { commits, .. } if commits as usize == revisions.len()
        ),
        "full import outcome: {outcome:?}"
    );

    // One commit per revision, oldest first, each compared with SVN's own export.
    let mut rows: Vec<(i64, String)> = {
        let conn = db.conn();
        let mut statement = conn
            .prepare(
                "SELECT svn_rev, git_sha FROM commit_map \
                 WHERE direction = 'svn_to_git' AND repo_id = ?1 ORDER BY svn_rev",
            )
            .unwrap();
        let rows = statement
            .query_map([repo_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        rows
    };
    rows.dedup();
    assert_eq!(
        rows.iter().map(|(rev, _)| *rev).collect::<Vec<_>>(),
        (1..=revisions.len() as i64).collect::<Vec<_>>()
    );
    for (revision, sha) in rows {
        let export = tmp.path().join(format!("export-{revision}"));
        run_checked(
            "svn",
            tmp.path(),
            &[
                "export",
                "--quiet",
                "-r",
                &revision.to_string(),
                &format!("{svn_url}@{revision}"),
                export.to_str().unwrap(),
            ],
        );
        let mut expected = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(&export).unwrap() {
            let entry = entry.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            expected.insert(
                entry.file_name().into_string().unwrap(),
                std::fs::read(entry.path()).unwrap(),
            );
        }
        let listing = run_checked("git", &bare, &["ls-tree", "-r", "--name-only", &sha]);
        let mut actual = std::collections::BTreeMap::new();
        for name in String::from_utf8(listing).unwrap().lines() {
            actual.insert(
                name.to_string(),
                run_checked("git", &bare, &["show", &format!("{sha}:{name}")]),
            );
        }
        assert_eq!(
            actual.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>(),
            "files at r{revision}"
        );
        for (name, bytes) in &expected {
            assert!(
                actual[name] == *bytes,
                "r{revision} {name}: Git holds {} bytes, SVN holds {} bytes, or the bytes differ",
                actual[name].len(),
                bytes.len()
            );
        }
    }
}

/// A real snapshot is an authenticated starting frontier, not an instruction
/// to skip the first later SVN revision or replay the baseline into SVN.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs68_snapshot_continues_bidirectionally_and_restarts_without_replay() {
    snapshot_continuation(false, SnapshotGitPayload::Regular).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs68_snapshot_checkpoint_failure_reopens_and_reconciles_without_republication() {
    snapshot_continuation(true, SnapshotGitPayload::Regular).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs68_missing_lfs_object_after_snapshot_never_writes_pointer_text_to_svn() {
    snapshot_continuation(false, SnapshotGitPayload::MissingLfs).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs68_literal_pointer_text_without_filter_remains_a_regular_file() {
    snapshot_continuation(false, SnapshotGitPayload::LiteralPointer).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs68_explicit_filter_named_unspecified_is_not_treated_as_absent() {
    snapshot_continuation(false, SnapshotGitPayload::AmbiguousFilter).await;
}

enum SnapshotGitPayload {
    Regular,
    MissingLfs,
    LiteralPointer,
    AmbiguousFilter,
}

async fn snapshot_continuation(fail_checkpoint: bool, payload: SnapshotGitPayload) {
    let _serial = managed_import_test_lock().lock().await;
    assert!(toolchain_available(), "real SVN/Git tools are required");
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("svn_wc");
    svn_checkout(&svn_url, &wc);
    svn_commit_file(&wc, "history.txt", "old history\n", "r1");
    let selected = svn_commit_file(&wc, "history.txt", "selected baseline\n", "r2");
    let git_work = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work, &bare);
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("state.db");
    let db = Database::new(&db_path).unwrap();
    db.initialize().unwrap();
    let _fence = writer_fence::claim(&db, &data_dir).unwrap();
    let repo_id = "snapshot-continuation";
    let mut repo = insert_managed_repo(&db, repo_id, &svn_url, &git_work);
    // Reconciliation checks the actual origin against registered configuration.
    // The older mapping-only fixture did not need a matching remote identity.
    repo.git_api_url = format!("file://{}", tmp.path().display());
    repo.git_repo = "origin".into();
    db.update_repository(&repo).unwrap();
    checked_git(
        &git_work,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("file://{}", bare.display()),
        ],
    );
    let op = db
        .create_import_operation(
            repo_id,
            "fixture",
            "snapshot-continuation",
            &import_target_fingerprint(&repo, &git_work),
        )
        .unwrap();
    let svn = SvnClient::new(&svn_url, "", "");
    let pin = resolve_snapshot_pin(&svn, SnapshotRevision::Number(selected))
        .await
        .unwrap();
    db.pin_snapshot_import(repo_id, &op.id, pin.clone())
        .unwrap();
    db.start_import_operation(repo_id, &op.id).unwrap();
    // Advance after pinning: the baseline must remain r2 and r3 must remain
    // genuine pending work for the ordinary engine.
    let later = svn_commit_file(&wc, "later.txt", "later SVN bytes\n", "r3 after pin");
    let outcome = reposync_core::import::run_snapshot_import(
        &svn,
        &git_client,
        &db,
        &FilePolicy::new(0, Vec::new()),
        &import_config(),
        &pin,
        import_run_state(repo_id, &op.id),
    )
    .await
    .unwrap();
    let ImportOutcome::Completed {
        commits,
        svn_rev,
        git_sha,
    } = outcome
    else {
        panic!("snapshot must complete: {outcome:?}");
    };
    assert_eq!((commits, svn_rev), (1, selected));
    if fail_checkpoint {
        db.conn().execute_batch("CREATE TRIGGER rs68_checkpoint_failure BEFORE UPDATE OF last_svn_rev ON repositories BEGIN SELECT RAISE(ABORT,'rs68 checkpoint failure'); END;").unwrap();
        assert!(db
            .complete_import_operation(repo_id, &op.id, svn_rev, &git_sha)
            .is_err());
        assert_eq!(db.get_repo_watermark(repo_id).unwrap(), (0, String::new()));
        assert_eq!(
            db.conn()
                .query_row(
                    "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1",
                    [repo_id],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        // The published ref is real, but the failed transaction must not make
        // it an accepted checkpoint. Reopen exactly as startup does.
        let reopened = Database::new(&db_path).unwrap();
        reopened.initialize().unwrap();
        reopened.hold_interrupted_imports().unwrap();
        reopened
            .conn()
            .execute_batch("DROP TRIGGER rs68_checkpoint_failure")
            .unwrap();
        let before = checked_git(
            tmp.path(),
            &["--git-dir", bare.to_str().unwrap(), "rev-parse", "main"],
        );
        let result =
            reposync_core::import::apply_import_reconciliation(&reopened, &repo, &op.id, &git_work)
                .await
                .unwrap();
        assert!(result.finalized, "{result:?}");
        assert_eq!(result.observed_sha.as_deref(), Some(git_sha.as_str()));
        assert_eq!(
            checked_git(
                tmp.path(),
                &["--git-dir", bare.to_str().unwrap(), "rev-parse", "main"]
            ),
            before
        );
        let repeated =
            reposync_core::import::apply_import_reconciliation(&reopened, &repo, &op.id, &git_work)
                .await
                .unwrap();
        assert_eq!(repeated.operation.id, op.id);
        assert!(repeated.finalized);
    } else {
        db.complete_import_operation(repo_id, &op.id, svn_rev, &git_sha)
            .unwrap();
    }
    assert_eq!(
        db.get_repo_watermark(repo_id).unwrap(),
        (selected, git_sha.clone())
    );
    assert_eq!(
        std::fs::read(git_work.join("history.txt")).unwrap(),
        b"selected baseline\n"
    );
    assert!(!git_work.join("later.txt").exists());
    assert_eq!(
        git2::Repository::open(&git_work)
            .unwrap()
            .find_commit(git2::Oid::from_str(&git_sha).unwrap())
            .unwrap()
            .parent_count(),
        0
    );
    drop(git_client);
    drop(db);

    let reopen = || snapshot_engine(&db_path, &data_dir, &svn_url, &git_work, repo_id);
    let engine = reopen();
    let first = engine
        .run_sync_cycle()
        .await
        .expect("later SVN work must sync after snapshot");
    assert_eq!((first.svn_to_git_count, first.git_to_svn_count), (1, 0));
    assert_eq!(
        std::fs::read(git_work.join("later.txt")).unwrap(),
        b"later SVN bytes\n"
    );
    assert_eq!(engine.db().get_repo_watermark(repo_id).unwrap().0, later);
    let developer = tmp.path().join("developer");
    checked_git(
        tmp.path(),
        &[
            "clone",
            "-b",
            "main",
            bare.to_str().unwrap(),
            developer.to_str().unwrap(),
        ],
    );
    let literal_pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1234\n",
        "b".repeat(64)
    );
    let from_git: &[u8] = if matches!(
        payload,
        SnapshotGitPayload::LiteralPointer | SnapshotGitPayload::AmbiguousFilter
    ) {
        literal_pointer.as_bytes()
    } else {
        b"Git continuation\n"
    };
    std::fs::write(developer.join("from-git.txt"), from_git).unwrap();
    checked_git(&developer, &["add", "from-git.txt"]);
    if matches!(payload, SnapshotGitPayload::AmbiguousFilter) {
        std::fs::write(
            developer.join(".gitattributes"),
            b"from-git.txt filter=unspecified\n",
        )
        .unwrap();
        checked_git(&developer, &["add", ".gitattributes"]);
    }
    if matches!(payload, SnapshotGitPayload::MissingLfs) {
        // A real Git commit containing a valid LFS pointer, with no object in
        // either checkout. Build the tree through libgit2 so the negative
        // fixture does not require installing an LFS clean/smudge filter.
        std::fs::write(
            developer.join(".gitattributes"),
            b"asset.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        std::fs::write(
            developer.join("asset.bin"),
            format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1234\n",
                "a".repeat(64)
            ),
        )
        .unwrap();
        GitClient::new(&developer)
            .unwrap()
            .commit(
                "Missing LFS object",
                "Fixture",
                "fixture@example.invalid",
                "Fixture",
                "fixture@example.invalid",
            )
            .unwrap();
        // Model a checkout that deliberately leaves LFS pointer blobs in the
        // working tree (the observable result of skip-smudge). These inert
        // fixture filters do not claim a real LFS lifecycle or tool install.
        // Safety must not depend on checkout smudging before the engine reads
        // committed blobs for SVN publication.
        checked_git(&git_work, &["config", "filter.lfs.process", ""]);
        checked_git(&git_work, &["config", "filter.lfs.smudge", "cat"]);
        checked_git(&git_work, &["config", "filter.lfs.clean", "cat"]);
        checked_git(&git_work, &["config", "filter.lfs.required", "false"]);
        // A later commit removes the filter. The engine must inspect the
        // pointer-producing commit's attributes, not the reset batch tip.
        std::fs::write(developer.join(".gitattributes"), b"asset.bin -filter\n").unwrap();
        GitClient::new(&developer)
            .unwrap()
            .commit(
                "Later filter removal must not rewrite earlier meaning",
                "Fixture",
                "fixture@example.invalid",
                "Fixture",
                "fixture@example.invalid",
            )
            .unwrap();
    } else {
        checked_git(&developer, &["commit", "-m", "Git work after snapshot"]);
    }
    let source_sha = checked_git(&developer, &["rev-parse", "HEAD"]);
    checked_git(&developer, &["push", "origin", "main"]);
    let checkpoint_before = engine.db().get_repo_watermark(repo_id).unwrap();
    let second = engine.run_sync_cycle().await;
    if matches!(
        payload,
        SnapshotGitPayload::MissingLfs | SnapshotGitPayload::AmbiguousFilter
    ) {
        let error =
            second.expect_err("missing LFS objects must never be published as pointer text");
        // A complete pointer whose object cannot be had is held under its own
        // name; a filter that is not Git LFS stays an unsupported commit.
        let expected = if matches!(payload, SnapshotGitPayload::MissingLfs) {
            "lfs_object_missing"
        } else {
            "unsupported_git_semantics"
        };
        assert!(
            matches!(&error, reposync_core::errors::SyncError::HistoryBlocked { reason, detail }
            if reason == expected && detail.contains("LFS")),
            "{error}"
        );
        assert_eq!(
            SvnClient::new(&svn_url, "", "")
                .info()
                .await
                .unwrap()
                .latest_rev,
            later
        );
        assert_eq!(
            engine.db().get_repo_watermark(repo_id).unwrap(),
            checkpoint_before
        );
        assert!(engine
            .db()
            .active_svn_commit_operation(repo_id)
            .unwrap()
            .is_none());
        assert_eq!(
            engine
                .db()
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND direction='git_to_svn'",
                    [repo_id],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        assert_eq!(
            checked_git(
                tmp.path(),
                &["--git-dir", bare.to_str().unwrap(), "rev-parse", "main"]
            )
            .trim(),
            source_sha.trim()
        );
        drop(engine);
        let reopened = reopen();
        assert!(
            matches!(reopened.run_sync_cycle().await, Err(reposync_core::errors::SyncError::HistoryBlocked { reason, .. }) if reason == expected)
        );
        assert_eq!(
            reopened.db().get_repo_watermark(repo_id).unwrap(),
            checkpoint_before
        );
        assert_eq!(
            SvnClient::new(&svn_url, "", "")
                .info()
                .await
                .unwrap()
                .latest_rev,
            later
        );
        return;
    }
    let second = second.expect("Git work must sync onto SVN snapshot lineage");
    assert_eq!(second.git_to_svn_count, 1);
    let current = SvnClient::new(&svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    assert_eq!(current, later + 1);
    let export = tmp.path().join("independent-export");
    SvnClient::new(&svn_url, "", "")
        .export("", current, &export)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(export.join("from-git.txt")).unwrap(),
        from_git
    );
    assert_eq!(
        std::fs::read(export.join("history.txt")).unwrap(),
        b"selected baseline\n"
    );
    let applied: i64 = engine.db().conn().query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND git_sha=?2 AND direction='git_to_svn' AND status='applied'",
        rusqlite::params![repo_id, source_sha.trim()], |row| row.get(0),
    ).unwrap();
    assert_eq!(applied, 1);
    drop(engine);
    let engine = reopen();
    let quiet = engine.run_sync_cycle().await.unwrap();
    assert_eq!((quiet.svn_to_git_count, quiet.git_to_svn_count), (0, 0));
    let before = (
        engine.db().get_repo_watermark(repo_id).unwrap(),
        checked_git(&git_work, &["rev-parse", "HEAD"]),
    );
    let mapping_count: i64 = engine
        .db()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1",
            [repo_id],
            |row| row.get(0),
        )
        .unwrap();
    drop(engine);
    let engine = reopen();
    let quiet = engine.run_sync_cycle().await.unwrap();
    assert_eq!((quiet.svn_to_git_count, quiet.git_to_svn_count), (0, 0));
    assert_eq!(engine.db().get_repo_watermark(repo_id).unwrap(), before.0);
    assert_eq!(checked_git(&git_work, &["rev-parse", "HEAD"]), before.1);
    assert_eq!(
        SvnClient::new(&svn_url, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        current
    );
    assert_eq!(
        engine
            .db()
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1",
                [repo_id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        mapping_count
    );
}

fn checked_git(workdir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(workdir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Snapshot fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Snapshot fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Requires the real git-lfs already installed by the hosted CI profile. No
/// fallback, generated pointer substitute, package installation or skipped pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs68_snapshot_real_lfs_publication_fetch_and_missing_object_verification() {
    use sha2::{Digest, Sha256};
    let _serial = managed_import_test_lock().lock().await;
    assert!(toolchain_available(), "real SVN/Git tools are required");
    let available = Command::new("git")
        .args(["lfs", "version"])
        .output()
        .unwrap();
    assert!(
        available.status.success(),
        "real git-lfs is required for this qualification case"
    );
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("svn_wc");
    svn_checkout(&svn_url, &wc);
    svn_commit_file(&wc, ".gitignore", "target/\n", "SVN origin");
    let raw: Vec<u8> = (0..1_100_000).map(|i| (i % 251) as u8).collect();
    std::fs::write(wc.join("asset.bin"), &raw).unwrap();
    let added = Command::new("svn")
        .args(["add", "asset.bin"])
        .current_dir(&wc)
        .output()
        .unwrap();
    assert!(added.status.success());
    let committed = Command::new("svn")
        .args(["commit", "-m", "binary snapshot", "--username", "fixture"])
        .current_dir(&wc)
        .output()
        .unwrap();
    assert!(
        committed.status.success(),
        "{}",
        String::from_utf8_lossy(&committed.stderr)
    );
    let git_work = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git = setup_git_with_bare_origin(&git_work, &bare);
    let data = tmp.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let db = Database::new(data.join("state.db")).unwrap();
    db.initialize().unwrap();
    let _fence = writer_fence::claim(&db, &data).unwrap();
    let mut repo = insert_managed_repo(&db, "snapshot-lfs", &svn_url, &git_work);
    repo.lfs_threshold_mb = 1;
    repo.git_api_url = format!("file://{}", tmp.path().display());
    repo.git_repo = "origin".into();
    db.update_repository(&repo).unwrap();
    checked_git(
        &git_work,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("file://{}", bare.display()),
        ],
    );
    let op = db
        .create_import_operation(
            &repo.id,
            "fixture",
            "snapshot-lfs",
            &import_target_fingerprint(&repo, &git_work),
        )
        .unwrap();
    let svn = SvnClient::new(&svn_url, "", "");
    let pin = resolve_snapshot_pin(&svn, SnapshotRevision::Head)
        .await
        .unwrap();
    db.pin_snapshot_import(&repo.id, &op.id, pin.clone())
        .unwrap();
    db.start_import_operation(&repo.id, &op.id).unwrap();
    let outcome = reposync_core::import::run_snapshot_import(
        &svn,
        &git,
        &db,
        &FilePolicy::with_lfs(0, Vec::new(), 1024 * 1024, &[]),
        &import_config(),
        &pin,
        import_run_state(&repo.id, &op.id),
    )
    .await
    .unwrap();
    let ImportOutcome::Completed {
        commits,
        svn_rev,
        git_sha,
    } = outcome
    else {
        panic!("real LFS publication must complete: {outcome:?}");
    };
    assert_eq!(commits, 1);
    db.complete_import_operation(&repo.id, &op.id, svn_rev, &git_sha)
        .unwrap();
    let pointer = checked_git(&git_work, &["show", "HEAD:asset.bin"]);
    let parsed =
        reposync_core::lfs::parse_lfs_pointer(pointer.as_bytes()).expect("committed LFS pointer");
    assert_eq!(parsed.oid, hex::encode(Sha256::digest(&raw)));
    assert_eq!(parsed.size, raw.len() as u64);
    assert_eq!(
        std::fs::read(reposync_core::lfs::local_lfs_object_path(
            &git_work,
            &parsed.oid
        ))
        .unwrap(),
        raw
    );
    assert_eq!(
        checked_git(&git_work, &["rev-list", "--count", "HEAD"]).trim(),
        "1"
    );
    let fetched = tmp.path().join("fresh-lfs-reader");
    let clone = Command::new("git")
        .args([
            "clone",
            "-b",
            "main",
            bare.to_str().unwrap(),
            fetched.to_str().unwrap(),
        ])
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        clone.status.success(),
        "{}",
        String::from_utf8_lossy(&clone.stderr)
    );
    // This configures only the new temporary clone using already-installed
    // tooling, matching the existing snapshot worker's --local setup.
    checked_git(&fetched, &["lfs", "install", "--local"]);
    checked_git(&fetched, &["lfs", "pull"]);
    assert_eq!(std::fs::read(fetched.join("asset.bin")).unwrap(), raw);
    assert_eq!(
        std::fs::read(fetched.join(".gitignore")).unwrap(),
        b"target/\n"
    );
    // Ordinary text work must still synchronize after an LFS-backed snapshot,
    // without substituting its unchanged pointer for the SVN binary bytes.
    std::fs::write(fetched.join("note.txt"), b"Git note after LFS snapshot\n").unwrap();
    checked_git(&fetched, &["add", "note.txt"]);
    checked_git(
        &fetched,
        &["commit", "-m", "Text work on LFS-backed baseline"],
    );
    checked_git(&fetched, &["push", "origin", "main"]);
    let mut engine = snapshot_engine(&data.join("state.db"), &data, &svn_url, &git_work, &repo.id);
    engine.set_lfs_threshold_bytes(1024 * 1024);
    let outbound = engine.run_sync_cycle().await.unwrap();
    assert_eq!(outbound.git_to_svn_count, 1);
    let after_git = SvnClient::new(&svn_url, "", "")
        .info()
        .await
        .unwrap()
        .latest_rev;
    assert_eq!(after_git, pin.operative_rev + 1);
    let export = tmp.path().join("after-git-export");
    SvnClient::new(&svn_url, "", "")
        .export("", after_git, &export)
        .await
        .unwrap();
    assert_eq!(std::fs::read(export.join("asset.bin")).unwrap(), raw);
    assert_eq!(
        std::fs::read(export.join("note.txt")).unwrap(),
        b"Git note after LFS snapshot\n"
    );
    let update = Command::new("svn")
        .arg("update")
        .current_dir(&wc)
        .output()
        .unwrap();
    assert!(update.status.success());
    let after_svn = svn_commit_file(
        &wc,
        "later.txt",
        "SVN note after LFS snapshot\n",
        "SVN continuation",
    );
    let inbound = engine.run_sync_cycle().await.unwrap();
    assert_eq!((inbound.svn_to_git_count, inbound.git_to_svn_count), (1, 0));
    assert_eq!(checked_git(&git_work, &["show", "HEAD:asset.bin"]), pointer);
    let final_checkpoint = engine.db().get_repo_watermark(&repo.id).unwrap();
    assert_eq!(final_checkpoint.0, after_svn);
    drop(engine);
    let mut reopened =
        snapshot_engine(&data.join("state.db"), &data, &svn_url, &git_work, &repo.id);
    reopened.set_lfs_threshold_bytes(1024 * 1024);
    let quiet = reopened.run_sync_cycle().await.unwrap();
    assert_eq!((quiet.svn_to_git_count, quiet.git_to_svn_count), (0, 0));
    assert_eq!(
        reopened.db().get_repo_watermark(&repo.id).unwrap(),
        final_checkpoint
    );
    let object = reposync_core::lfs::local_lfs_object_path(&fetched, &parsed.oid);
    assert_eq!(std::fs::read(&object).unwrap(), raw);
    // Deliberately remove only this fixture's fetched object. A real object
    // check must now fail; neither pointer bytes nor the hydrated worktree may
    // be substituted as proof that the LFS object remains available.
    std::fs::remove_file(&object).unwrap();
    assert!(!object.exists());
    let missing = Command::new("git")
        .args(["lfs", "fsck", "--objects", "HEAD"])
        .current_dir(&fetched)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        !missing.status.success(),
        "missing real object must fail fsck"
    );
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&missing.stdout),
        String::from_utf8_lossy(&missing.stderr)
    );
    assert!(
        diagnostic.contains(&parsed.oid),
        "fsck must identify the actual missing object: {diagnostic}"
    );
    assert_eq!(db.get_repo_watermark(&repo.id).unwrap(), final_checkpoint);
    eprintln!(
        "RELIABILITY_EVIDENCE {}",
        serde_json::json!({"case":"RS68_REAL_LFS_LIFECYCLE","raw_bytes":raw.len(),"pointer_bytes":pointer.len(),"oid":parsed.oid,"fresh_fetch_bytes_match":true,"missing_object_check_failed":true,"baseline_commits":1})
    );
}

fn snapshot_engine(
    db_path: &Path,
    data_dir: &Path,
    svn_url: &str,
    git_work: &Path,
    repo_id: &str,
) -> reposync_core::sync_engine::SyncEngine {
    use reposync_core::config::{AppConfig, IdentityConfig, SvnLayout};
    use reposync_core::sync_engine::SyncEngine;
    let mut config: AppConfig = toml::from_str(&format!(
        r#"
[daemon]
data_dir = "{}"
[svn]
url = "{}"
username = ""
password_env = "RS68_SYNTHETIC_UNUSED"
[github]
repo = "fixture/snapshot"
token_env = "RS68_SYNTHETIC_UNUSED"
"#,
        data_dir.display(),
        svn_url
    ))
    .unwrap();
    config.svn.layout = SvnLayout::Custom;
    config.svn.password = Some(String::new());
    config.github.token = Some(String::new());
    let db = Database::new(db_path).unwrap();
    db.initialize().unwrap();
    db.hold_interrupted_svn_commits().unwrap();
    db.hold_interrupted_git_pushes().unwrap();
    let mut engine = SyncEngine::new(
        config,
        db,
        SvnClient::new(svn_url, "", ""),
        GitClient::new(git_work).unwrap(),
        Arc::new(
            IdentityMapper::new(&IdentityConfig {
                email_domain: Some("example.invalid".into()),
                ..Default::default()
            })
            .unwrap(),
        ),
    );
    engine.set_repo_id(repo_id.into());
    engine
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rs68_cancel_before_snapshot_effects_preserves_uninitialized_target_across_reopen() {
    use reposync_core::db::import_operations::ImportOperationState;
    let _serial = managed_import_test_lock().lock().await;
    assert!(toolchain_available(), "real SVN/Git tools are required");
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("svn_wc");
    svn_checkout(&svn_url, &wc);
    let revision = svn_commit_file(&wc, "source.txt", "SVN origin\n", "origin");
    let git_work = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git = setup_git_with_bare_origin(&git_work, &bare);
    let data = tmp.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let path = data.join("state.db");
    let db = Database::new(&path).unwrap();
    db.initialize().unwrap();
    let _fence = writer_fence::claim(&db, &data).unwrap();
    let repo = insert_managed_repo(&db, "snapshot-cancel", &svn_url, &git_work);
    let op = db
        .create_import_operation(
            &repo.id,
            "fixture",
            "snapshot-cancel",
            &import_target_fingerprint(&repo, &git_work),
        )
        .unwrap();
    let svn = SvnClient::new(&svn_url, "", "");
    let pin = resolve_snapshot_pin(&svn, SnapshotRevision::Head)
        .await
        .unwrap();
    db.pin_snapshot_import(&repo.id, &op.id, pin.clone())
        .unwrap();
    db.start_import_operation(&repo.id, &op.id).unwrap();
    db.request_import_cancel(&repo.id, &op.id).unwrap();
    let mut state = import_run_state(&repo.id, &op.id);
    state.cancel_signal = Some(Arc::new(AtomicBool::new(true)));
    let result = reposync_core::import::run_snapshot_import(
        &svn,
        &git,
        &db,
        &FilePolicy::new(0, Vec::new()),
        &import_config(),
        &pin,
        state,
    )
    .await
    .unwrap();
    assert!(matches!(result, ImportOutcome::Cancelled { commits: 0 }));
    db.finish_import_operation(
        &repo.id,
        &op.id,
        ImportOperationState::Cancelled,
        "fixture observed cancellation before any snapshot effect",
    )
    .unwrap();
    assert_eq!(db.get_repo_watermark(&repo.id).unwrap(), (0, String::new()));
    assert!(git2::Repository::open(&git_work).unwrap().head().is_err());
    assert!(git2::Repository::open_bare(&bare)
        .unwrap()
        .find_reference("refs/heads/main")
        .is_err());
    assert_eq!(
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM commit_map WHERE repo_id=?1",
                [&repo.id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1",
                [&repo.id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    drop(git);
    drop(db);
    let reopened = Database::new(&path).unwrap();
    reopened.initialize().unwrap();
    reopened.hold_interrupted_imports().unwrap();
    assert_eq!(
        reopened
            .get_import_operation(&repo.id, &op.id)
            .unwrap()
            .unwrap()
            .state,
        ImportOperationState::Cancelled
    );
    assert_eq!(
        reopened.get_repo_watermark(&repo.id).unwrap(),
        (0, String::new())
    );
    assert_eq!(
        SvnClient::new(&svn_url, "", "")
            .info()
            .await
            .unwrap()
            .latest_rev,
        revision
    );
    assert!(git2::Repository::open_bare(&bare)
        .unwrap()
        .find_reference("refs/heads/main")
        .is_err());
}

// WriterFenceGuard owns one process-wide local identity, even when the fixture
// databases are distinct. Keep each fixture's lease, asynchronous work and guard
// destruction inside one lifetime; libtest may still schedule tests in parallel.
fn managed_import_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    &LOCK
}

/// What a tree holds, without following links: path to Git mode and bytes (a
/// link's bytes are its target).
type TypedTree = std::collections::BTreeMap<String, (&'static str, Vec<u8>)>;

/// SVN's tree at `revision` as SVN stores it: keywords unexpanded, links as links.
#[cfg(unix)]
fn svn_stored_tree(scratch: &Path, svn_url: &str, revision: i64) -> TypedTree {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let export = scratch.join(format!("stored-export-{revision}-{}", uuid::Uuid::new_v4()));
    run_checked(
        "svn",
        scratch,
        &[
            "export",
            "--quiet",
            "--ignore-keywords",
            "--native-eol",
            "LF",
            "-r",
            &revision.to_string(),
            &format!("{svn_url}@{revision}"),
            export.to_str().unwrap(),
        ],
    );
    fn walk(root: &Path, dir: &Path, tree: &mut TypedTree) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                tree.insert(rel, ("120000", target.as_os_str().as_bytes().to_vec()));
            } else if meta.is_dir() {
                walk(root, &path, tree);
            } else {
                let mode = if meta.permissions().mode() & 0o111 != 0 {
                    "100755"
                } else {
                    "100644"
                };
                tree.insert(rel, (mode, std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut tree = TypedTree::new();
    walk(&export, &export, &mut tree);
    tree
}

/// What a Git commit holds, read from the object store.
fn git_typed_tree(repo: &Path, commit: &str) -> TypedTree {
    let listing = run_checked("git", repo, &["ls-tree", "-r", "-z", commit]);
    let mut tree = TypedTree::new();
    for record in listing.split(|byte| *byte == 0).filter(|r| !r.is_empty()) {
        let record = std::str::from_utf8(record).unwrap();
        let (meta, path) = record.split_once('\t').unwrap();
        let mode = match meta.split(' ').next().unwrap() {
            "120000" => "120000",
            "100755" => "100755",
            "100644" => "100644",
            other => panic!("unexpected Git mode {other} at {path}"),
        };
        let bytes = run_checked(
            "git",
            repo,
            &["cat-file", "blob", &format!("{commit}:{path}")],
        );
        tree.insert(path.to_string(), (mode, bytes));
    }
    tree
}

#[cfg(unix)]
fn assert_same_typed_tree(git: &TypedTree, svn: &TypedTree, what: &str) {
    assert_eq!(
        git.keys().collect::<Vec<_>>(),
        svn.keys().collect::<Vec<_>>(),
        "{what}: paths"
    );
    for (path, (mode, bytes)) in svn {
        assert_eq!(git[path].0, *mode, "{what}: type of {path}");
        assert!(
            git[path].1 == *bytes,
            "{what}: {path} differs: Git holds {:?}, SVN holds {:?}",
            String::from_utf8_lossy(&git[path].1),
            String::from_utf8_lossy(bytes)
        );
    }
}

#[cfg(unix)]
struct TeamLinkImport {
    tmp: TempDir,
    svn_url: String,
    wc: std::path::PathBuf,
    git_work: std::path::PathBuf,
    bare: std::path::PathBuf,
    data_dir: std::path::PathBuf,
    db_path: std::path::PathBuf,
    sentinel: std::path::PathBuf,
    repo_id: &'static str,
    revisions: i64,
    /// Held for the life of the fixture, as a running service holds it.
    _fence: Box<dyn std::any::Any>,
}

/// An SVN history with links, keywords and an executable file, imported by the
/// Team full import and completed.
#[cfg(unix)]
async fn team_link_import(repo_id: &'static str) -> TeamLinkImport {
    assert!(toolchain_available(), "svn, svnadmin and git are required");
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("svn_wc");
    svn_checkout(&svn_url, &wc);
    let sentinel = tmp.path().join("outside-sentinel.txt");
    std::fs::write(&sentinel, "SENTINEL-OUTSIDE-THE-REPOSITORY\n").unwrap();
    let svn = |args: &[&str]| {
        run_checked("svn", &wc, args);
    };
    let commit = |message: &str| {
        run_checked("svn", &wc, &["add", "--force", "--quiet", "."]);
        run_checked(
            "svn",
            &wc,
            &[
                "commit",
                "--quiet",
                "-m",
                message,
                "--username",
                "fixture",
                "--non-interactive",
            ],
        );
        run_checked("svn", &wc, &["update", "--quiet"]);
    };
    let link = |path: &str, target: &str| {
        let full = wc.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, full).unwrap();
    };

    // r1: plain, executable, keyword (one fixed-width) and native line-ending files.
    std::fs::write(wc.join("plain.txt"), "plain\n").unwrap();
    std::fs::write(wc.join("tool.sh"), "#!/bin/sh\necho tool\n").unwrap();
    std::fs::write(
        wc.join("version.txt"),
        "$Id$\n$Rev::          $\n$Author$\nline one\n",
    )
    .unwrap();
    std::fs::write(wc.join("native.txt"), "one\ntwo\n").unwrap();
    svn(&[
        "add",
        "--quiet",
        "plain.txt",
        "tool.sh",
        "version.txt",
        "native.txt",
    ]);
    svn(&["propset", "--quiet", "svn:executable", "*", "tool.sh"]);
    svn(&[
        "propset",
        "--quiet",
        "svn:keywords",
        "Id Rev Author",
        "version.txt",
    ]);
    svn(&[
        "propset",
        "--quiet",
        "svn:eol-style",
        "native",
        "native.txt",
    ]);
    commit("r1 files");
    // r2: links, among them dangling, absolute and upward ones.
    link("link", "plain.txt");
    link("dangling", "no-such-target");
    link("absolute", sentinel.to_str().unwrap());
    link("nested/dir/upward", "../../../outside-sentinel.txt");
    link("to-folder", "nested");
    commit("r2 links");
    // r3: retarget a link and edit the keyword file.
    std::fs::remove_file(wc.join("link")).unwrap();
    link("link", "tool.sh");
    let version = std::fs::read_to_string(wc.join("version.txt")).unwrap();
    std::fs::write(wc.join("version.txt"), format!("{version}line two\n")).unwrap();
    commit("r3 retarget and keyword edit");
    // r4: a link becomes a file and a file becomes a link, in one revision.
    svn(&["rm", "--quiet", "link", "plain.txt"]);
    std::fs::write(wc.join("link"), "now a file\n").unwrap();
    link("plain.txt", "tool.sh");
    commit("r4 swap file and link");
    // r5: links are deleted, and a folder becomes a link.
    svn(&["rm", "--quiet", "dangling", "absolute", "nested"]);
    link("nested", "tool.sh");
    commit("r5 delete links, folder to link");
    // r6: an ordinary text edit after all that.
    std::fs::write(wc.join("native.txt"), "one\ntwo\nthree\n").unwrap();
    commit("r6 text edit");

    let git_work = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work, &bare);
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("state.db");
    let db = Database::new(&db_path).unwrap();
    db.initialize().unwrap();
    let fence = writer_fence::claim(&db, &data_dir).unwrap();
    let mut repo = insert_managed_repo(&db, repo_id, &svn_url, &git_work);
    repo.git_api_url = format!("file://{}", tmp.path().display());
    repo.git_repo = "origin".into();
    db.update_repository(&repo).unwrap();
    checked_git(
        &git_work,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("file://{}", bare.display()),
        ],
    );
    let op = db
        .create_import_operation(
            repo_id,
            "fixture",
            "team-link-import",
            &import_target_fingerprint(&repo, &git_work),
        )
        .unwrap();
    db.start_import_operation(repo_id, &op.id).unwrap();
    let identity_mapper =
        IdentityMapper::new(&reposync_core::config::IdentityConfig::default()).unwrap();
    let outcome = reposync_core::import::run_full_import(
        &SvnClient::new(&svn_url, "", "").for_team_import(),
        &git_client,
        &identity_mapper,
        &db,
        &FilePolicy::new(0, Vec::new()),
        &import_config(),
        import_run_state(repo_id, &op.id),
    )
    .await
    .expect("the Team import of a history with links must succeed");
    let ImportOutcome::Completed {
        commits,
        svn_rev,
        git_sha,
    } = outcome
    else {
        panic!("the import must complete: {outcome:?}");
    };
    assert_eq!((commits, svn_rev), (6, 6));
    db.complete_import_operation(repo_id, &op.id, svn_rev, &git_sha)
        .unwrap();
    drop(git_client);
    drop(db);
    TeamLinkImport {
        tmp,
        svn_url,
        wc,
        git_work,
        bare,
        data_dir,
        db_path,
        sentinel,
        repo_id,
        revisions: 6,
        _fence: Box::new(fence),
    }
}

/// A Team full import carries links as links and files as SVN stores them. Every
/// imported commit equals SVN's stored tree at its revision in bytes, type, link
/// target and executable bit, and nothing outside the repository is read or touched.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_full_import_holds_links_and_stored_keywords_at_every_revision() {
    let _guard = managed_import_test_lock().lock().await;
    let import = team_link_import("team-link-import").await;
    let db = Database::new(&import.db_path).unwrap();
    let mut rows: Vec<(i64, String)> = {
        let conn = db.conn();
        let mut statement = conn
            .prepare(
                "SELECT svn_rev, git_sha FROM commit_map \
                 WHERE direction = 'svn_to_git' AND repo_id = ?1 ORDER BY svn_rev",
            )
            .unwrap();
        let rows = statement
            .query_map([import.repo_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        rows
    };
    rows.dedup();
    assert_eq!(
        rows.iter().map(|(rev, _)| *rev).collect::<Vec<_>>(),
        (1..=import.revisions).collect::<Vec<_>>()
    );
    for (revision, sha) in &rows {
        let svn = svn_stored_tree(import.tmp.path(), &import.svn_url, *revision);
        let git = git_typed_tree(&import.bare, sha);
        assert_same_typed_tree(&git, &svn, &format!("r{revision}"));
        for (path, (_, bytes)) in &git {
            assert!(
                !String::from_utf8_lossy(bytes).contains("SENTINEL-OUTSIDE"),
                "r{revision}: {path} holds content from outside the repository"
            );
        }
    }
    // The shapes the history is meant to exercise are really there.
    let at = |revision: i64| git_typed_tree(&import.bare, &rows[revision as usize - 1].1);
    let r2 = at(2);
    assert_eq!(r2["link"], ("120000", b"plain.txt".to_vec()));
    assert_eq!(r2["dangling"], ("120000", b"no-such-target".to_vec()));
    assert_eq!(
        r2["absolute"],
        (
            "120000",
            import.sentinel.to_str().unwrap().as_bytes().to_vec()
        )
    );
    assert_eq!(
        r2["nested/dir/upward"],
        ("120000", b"../../../outside-sentinel.txt".to_vec())
    );
    assert_eq!(r2["tool.sh"].0, "100755");
    assert_eq!(at(3)["link"], ("120000", b"tool.sh".to_vec()));
    let r4 = at(4);
    assert_eq!(r4["link"], ("100644", b"now a file\n".to_vec()));
    assert_eq!(r4["plain.txt"], ("120000", b"tool.sh".to_vec()));
    let r5 = at(5);
    assert!(!r5.contains_key("dangling") && !r5.contains_key("absolute"));
    assert_eq!(r5["nested"], ("120000", b"tool.sh".to_vec()));
    assert_eq!(
        at(3)["version.txt"].1,
        b"$Id$\n$Rev::          $\n$Author$\nline one\nline two\n"
    );
    assert_eq!(
        std::fs::read_to_string(&import.sentinel).unwrap(),
        "SENTINEL-OUTSIDE-THE-REPOSITORY\n"
    );
    assert_eq!(
        checked_git(&import.git_work, &["status", "--porcelain"]),
        ""
    );
}

/// After such an import Team sync continues in both directions: Git edits to a
/// keyword file and a link land in SVN, SVN edits to them arrive in Git, and the
/// sides stay equal.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_sync_continues_both_ways_after_an_import_with_links_and_keywords() {
    let _guard = managed_import_test_lock().lock().await;
    let import = team_link_import("team-link-continue").await;
    let engine = snapshot_engine(
        &import.db_path,
        &import.data_dir,
        &import.svn_url,
        &import.git_work,
        import.repo_id,
    );
    let quiet = engine
        .run_sync_cycle()
        .await
        .expect("first cycle after import");
    assert_eq!((quiet.svn_to_git_count, quiet.git_to_svn_count), (0, 0));

    // Git: edit the imported keyword file and retarget an imported link.
    let developer = import.tmp.path().join("developer");
    checked_git(
        import.tmp.path(),
        &[
            "clone",
            "-b",
            "main",
            import.bare.to_str().unwrap(),
            developer.to_str().unwrap(),
        ],
    );
    checked_git(&developer, &["config", "user.name", "Dev"]);
    checked_git(&developer, &["config", "user.email", "dev@example.invalid"]);
    let version = std::fs::read_to_string(developer.join("version.txt")).unwrap();
    assert!(
        version.starts_with("$Id$\n"),
        "Git holds the stored form: {version}"
    );
    std::fs::write(
        developer.join("version.txt"),
        format!("{version}line from Git\n"),
    )
    .unwrap();
    std::fs::remove_file(developer.join("to-folder")).unwrap();
    std::os::unix::fs::symlink("native.txt", developer.join("to-folder")).unwrap();
    checked_git(&developer, &["add", "--all"]);
    checked_git(&developer, &["commit", "--quiet", "-m", "Git edits"]);
    checked_git(&developer, &["push", "--quiet", "origin", "main"]);
    let from_git = engine
        .run_sync_cycle()
        .await
        .expect("a Git edit to an imported keyword file and link lands");
    assert_eq!(
        (from_git.svn_to_git_count, from_git.git_to_svn_count),
        (0, 1)
    );
    let head = import.revisions + 1;
    let svn = svn_stored_tree(import.tmp.path(), &import.svn_url, head);
    assert_eq!(svn["to-folder"], ("120000", b"native.txt".to_vec()));
    assert!(svn["version.txt"].1.ends_with(b"line from Git\n"));
    assert_same_typed_tree(
        &git_typed_tree(&import.bare, "refs/heads/main"),
        &svn,
        "after the Git edits",
    );

    // SVN: edit the same keyword file and retarget another link.
    run_checked("svn", &import.wc, &["update", "--quiet"]);
    let expanded = std::fs::read_to_string(import.wc.join("version.txt")).unwrap();
    std::fs::write(
        import.wc.join("version.txt"),
        format!("{expanded}line from SVN\n"),
    )
    .unwrap();
    std::fs::remove_file(import.wc.join("nested")).unwrap();
    std::os::unix::fs::symlink("link", import.wc.join("nested")).unwrap();
    run_checked(
        "svn",
        &import.wc,
        &[
            "commit",
            "--quiet",
            "-m",
            "SVN edits",
            "--username",
            "fixture",
            "--non-interactive",
        ],
    );
    let before = checked_git(&import.git_work, &["rev-parse", "HEAD"]);
    let before = before.trim();
    let from_svn = engine
        .run_sync_cycle()
        .await
        .expect("an SVN edit to an imported keyword file and link arrives");
    assert_eq!(
        (from_svn.svn_to_git_count, from_svn.git_to_svn_count),
        (1, 0)
    );
    let svn = svn_stored_tree(import.tmp.path(), &import.svn_url, head + 1);
    let git = git_typed_tree(&import.bare, "refs/heads/main");
    assert_same_typed_tree(&git, &svn, "after the SVN edits");
    assert_eq!(git["nested"], ("120000", b"link".to_vec()));
    // The SVN edit is a small change in Git, not a rewrite of the keyword lines.
    let stat = checked_git(
        &import.git_work,
        &["diff", "--numstat", before, "HEAD", "--", "version.txt"],
    );
    assert_eq!(
        stat.split_whitespace().take(2).collect::<Vec<_>>(),
        ["1", "0"]
    );
    let quiet = engine.run_sync_cycle().await.expect("quiet at the end");
    assert_eq!((quiet.svn_to_git_count, quiet.git_to_svn_count), (0, 0));
    assert_eq!(
        std::fs::read_to_string(&import.sentinel).unwrap(),
        "SENTINEL-OUTSIDE-THE-REPOSITORY\n"
    );
}

/// Run a Team full import of an SVN history and return the outcome with the Git
/// checkout. `build` makes the first revision and `later`, if given, the second.
#[cfg(unix)]
async fn team_import_of(
    repo_id: &'static str,
    build: impl Fn(&Path, &Path),
    later: Option<&dyn Fn(&Path)>,
) -> (TempDir, std::path::PathBuf, anyhow::Result<ImportOutcome>) {
    assert!(toolchain_available(), "svn, svnadmin and git are required");
    let tmp = TempDir::new().unwrap();
    let svn_url = create_svn_repo(tmp.path());
    let wc = tmp.path().join("svn_wc");
    svn_checkout(&svn_url, &wc);
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    build(&wc, &outside);
    run_checked("svn", &wc, &["add", "--force", "--quiet", "."]);
    run_checked("svn", &wc, &["commit", "--quiet", "-m", "r1"]);
    if let Some(later) = later {
        later(&wc);
        run_checked("svn", &wc, &["add", "--force", "--quiet", "."]);
        run_checked("svn", &wc, &["commit", "--quiet", "-m", "r2"]);
    }

    let git_work = tmp.path().join("git_work");
    let bare = tmp.path().join("origin.git");
    let git_client = setup_git_with_bare_origin(&git_work, &bare);
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db = Database::new(&data_dir.join("state.db")).unwrap();
    db.initialize().unwrap();
    let _fence = writer_fence::claim(&db, &data_dir).unwrap();
    let mut repo = insert_managed_repo(&db, repo_id, &svn_url, &git_work);
    repo.git_api_url = format!("file://{}", tmp.path().display());
    repo.git_repo = "origin".into();
    db.update_repository(&repo).unwrap();
    checked_git(
        &git_work,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("file://{}", bare.display()),
        ],
    );
    let op = db
        .create_import_operation(
            repo_id,
            "fixture",
            "team-control-names",
            &import_target_fingerprint(&repo, &git_work),
        )
        .unwrap();
    db.start_import_operation(repo_id, &op.id).unwrap();
    let identity_mapper =
        IdentityMapper::new(&reposync_core::config::IdentityConfig::default()).unwrap();
    let outcome = reposync_core::import::run_full_import(
        &SvnClient::new(&svn_url, "", "").for_team_import(),
        &git_client,
        &identity_mapper,
        &db,
        &FilePolicy::new(0, Vec::new()),
        &import_config(),
        import_run_state(repo_id, &op.id),
    )
    .await;
    (tmp, git_work, outcome)
}

/// A link named like a file Git reads for its own rules is refused: Git's library
/// would read the file it points at, outside the checkout.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_full_import_refuses_a_link_named_like_a_git_rules_file() {
    let _guard = managed_import_test_lock().lock().await;
    for name in [".gitignore", ".gitattributes", ".gitmodules"] {
        let (_tmp, git_work, outcome) = team_import_of(
            "team-control-link",
            |wc, outside| {
                std::fs::write(outside.join("rules"), "hidden.txt\n*.crlf text eol=lf\n").unwrap();
                std::fs::create_dir_all(wc.join("sub")).unwrap();
                std::os::unix::fs::symlink(outside.join("rules"), wc.join("sub").join(name))
                    .unwrap();
                std::fs::write(wc.join("sub/hidden.txt"), "must not go missing\n").unwrap();
                std::fs::write(wc.join("sub/f.crlf"), "x\r\ny\r\n").unwrap();
            },
            None,
        )
        .await;
        let error = format!("{:#}", outcome.expect_err("the link must be refused"));
        assert!(
            error.contains(&format!("sub/{name}")) && error.contains("link"),
            "{name}: {error}"
        );
        assert_eq!(
            checked_git(&git_work, &["rev-list", "--all", "--count"]).trim(),
            "0",
            "{name}: nothing was committed"
        );
    }
}

/// An ignore rule held in SVN does not keep SVN's files or links out of Git, and a Git
/// attribute held in SVN that would rewrite a file stops the import by name.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_full_import_reads_each_commit_back_against_svn() {
    let _guard = managed_import_test_lock().lock().await;
    let (_tmp, git_work, outcome) = team_import_of(
        "team-ignored-paths",
        |wc, _| {
            std::fs::write(wc.join(".gitignore"), "ign-link\nignored.txt\nbuild/\n").unwrap();
            std::fs::write(wc.join("a.txt"), "a\n").unwrap();
            std::fs::write(wc.join("ignored.txt"), "still SVN content\n").unwrap();
            std::fs::create_dir_all(wc.join("build")).unwrap();
            std::fs::write(wc.join("build/out.bin"), [0u8, 1, 2]).unwrap();
            std::os::unix::fs::symlink("a.txt", wc.join("ign-link")).unwrap();
            // Names Git would read as quoted if they were passed to it bare.
            std::fs::write(wc.join("\"quoted\""), "quoted\r\n").unwrap();
            std::fs::write(wc.join("\"open"), "open\n").unwrap();
        },
        Some(&|wc: &Path| {
            // Ignored paths that first appear after the first revision.
            std::fs::write(
                wc.join(".gitignore"),
                "ign-link\nignored.txt\nbuild/\n*.log\n",
            )
            .unwrap();
            std::fs::write(wc.join("kept.log"), "a log SVN holds\n").unwrap();
            std::os::unix::fs::symlink("a.txt", wc.join("link.log")).unwrap();
            std::fs::write(wc.join("build/later.bin"), [3u8, 4]).unwrap();
        }),
    )
    .await;
    assert!(
        matches!(outcome, Ok(ImportOutcome::Completed { .. })),
        "{outcome:?}"
    );
    let tree = checked_git(&git_work, &["ls-tree", "-r", "-z", "HEAD"]);
    for (mode, path) in [
        ("100644", "ignored.txt"),
        ("100644", "build/out.bin"),
        ("120000", "ign-link"),
        ("100644", "kept.log"),
        ("120000", "link.log"),
        ("100644", "build/later.bin"),
        ("100644", "\"quoted\""),
        ("100644", "\"open"),
    ] {
        assert!(
            tree.split('\0')
                .any(|line| line.starts_with(mode) && line.ends_with(&format!("\t{path}"))),
            "{path} is missing from the import:\n{tree}"
        );
    }
    assert_eq!(
        checked_git(&git_work, &["status", "--porcelain"]).trim(),
        ""
    );
    assert_eq!(
        checked_git(&git_work, &["cat-file", "blob", "HEAD:\"quoted\""]),
        "quoted\r\n",
        "a name that starts with a quote holds its own bytes"
    );
    assert_eq!(
        checked_git(&git_work, &["rev-list", "--count", "HEAD"]).trim(),
        "2"
    );

    let (_tmp, _git_work, outcome) = team_import_of(
        "team-rewriting-attribute",
        |wc, _| {
            std::fs::create_dir_all(wc.join("sub")).unwrap();
            std::fs::write(wc.join("sub/.gitattributes"), "*.crlf text eol=lf\n").unwrap();
            std::fs::write(wc.join("sub/f.crlf"), "x\r\ny\r\n").unwrap();
        },
        None,
    )
    .await;
    let error = format!("{:#}", outcome.expect_err("Git would store other bytes"));
    assert!(
        error.contains("sub/f.crlf") && error.contains("does not hold the bytes SVN stores"),
        "{error}"
    );
}
