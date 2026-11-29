//! `reposync sync now` through the shipped binary: refused once a pair is registered,
//! before the engine is built, and still admitted on a data directory without pairs.
use reposync_core::db::Database;
use reposync_core::models::Repository;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn config(root: &Path, data: &Path) -> PathBuf {
    let path = root.join("config.toml");
    std::fs::write(
        &path,
        format!(
            r#"
[daemon]
data_dir = {data:?}
[svn]
url = "file:///reposync-sync-now-fixture-does-not-exist"
username = "fixture"
password_env = "REPOSYNC_SYNC_NOW_SVN_PASSWORD"
[github]
api_url = "http://127.0.0.1:1/api"
git_base_url = "http://127.0.0.1:1"
repo = "fixture/repo"
token_env = "REPOSYNC_SYNC_NOW_GIT_TOKEN"
"#
        ),
    )
    .unwrap();
    path
}

/// A data directory with the top-level checkout the command opens, so that without the
/// refusal it would go on to build an engine.
fn data_dir(root: &Path) -> PathBuf {
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .arg(data.join("git-repo"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(status.success());
    data
}

fn sync_now(config: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_reposync"))
        .arg("--config")
        .arg(config)
        .args(["sync", "now"])
        .env(
            "REPOSYNC_SYNC_NOW_SVN_PASSWORD",
            "disposable-fixture-password",
        )
        .env("REPOSYNC_SYNC_NOW_GIT_TOKEN", "disposable-fixture-token")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap()
}

fn pair() -> Repository {
    serde_json::from_value(serde_json::json!({
        "id": "registered", "name": "registered",
        "svn_url": "file:///reposync-sync-now-fixture-does-not-exist", "svn_branch": "",
        "svn_username": "fixture", "git_provider": "github",
        "git_api_url": "http://127.0.0.1:1/api", "git_repo": "fixture/repo",
        "git_branch": "main", "sync_mode": "direct", "poll_interval_secs": 60,
        "lfs_threshold_mb": 0, "auto_merge": true, "enabled": false,
        "created_by": null,
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
    }))
    .unwrap()
}

#[test]
fn sync_now_is_refused_once_a_pair_is_registered() {
    let root = tempfile::tempdir().unwrap();
    let data = data_dir(root.path());
    let config = config(root.path(), &data);
    {
        let db = Database::new(data.join("reposync.db")).unwrap();
        db.initialize().unwrap();
        db.insert_repository(&pair()).unwrap();
    }

    let out = sync_now(&config);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stdout}\n{stderr}");
    assert!(stderr.contains("1 registered pair"), "{stderr}");
    assert!(stderr.contains("Nothing was run"), "{stderr}");
    assert!(
        !stdout.contains("Triggering"),
        "the cycle was started: {stdout}"
    );
    // The pair is as it was stored.
    let db = Database::new(data.join("reposync.db")).unwrap();
    let stored = db.get_repository("registered").unwrap().unwrap();
    assert_eq!(stored.last_svn_rev, 0);
    assert_eq!(stored.total_syncs, 0);
    assert_eq!(stored.total_errors, 0);
}

#[test]
fn sync_now_is_still_admitted_without_registered_pairs() {
    let root = tempfile::tempdir().unwrap();
    let data = data_dir(root.path());
    let config = config(root.path(), &data);

    let out = sync_now(&config);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("Triggering immediate sync cycle"),
        "{stdout}\n{stderr}"
    );
    assert!(!stderr.contains("registered pair"), "{stderr}");
}
