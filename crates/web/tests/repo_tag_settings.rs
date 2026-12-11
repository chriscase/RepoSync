//! `/api/repos/:id/tags`: a pair's Git→SVN tag sync settings (#416).
//!
//! Off by default; only an administrator changes it; the SVN tags path must
//! lie inside the repository, beside the pair's branch and apart from every
//! other pair's branch, and tag sync cannot be turned on without one (set,
//! or derived from a standard layout).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use reposync_core::config::{AppConfig, IdentityConfig};
use reposync_core::db::pair_tags::state;
use reposync_core::db::Database;
use reposync_core::git::GitClient;
use reposync_core::identity::IdentityMapper;
use reposync_core::import::ImportProgress;
use reposync_core::models::{Repository, Session, User};
use reposync_core::svn::SvnClient;
use reposync_core::sync_engine::SyncEngine;
use reposync_web::api;
use reposync_web::AppState;
use serde_json::{json, Value};
use tempfile::TempDir;

fn repo(id: &str, svn_branch: &str) -> Repository {
    let now = chrono::Utc::now().to_rfc3339();
    Repository {
        id: id.into(),
        name: id.into(),
        svn_url: "file:///nonexistent/svn".into(),
        svn_branch: svn_branch.into(),
        svn_username: "fixture".into(),
        git_provider: "github".into(),
        git_api_url: "http://127.0.0.1:1".into(),
        git_repo: format!("test/{id}"),
        git_branch: "main".into(),
        sync_mode: "team".into(),
        poll_interval_secs: 60,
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
    }
}

fn add_user(db: &Database, id: &str, role: &str) {
    let now = chrono::Utc::now();
    db.insert_user(&User {
        id: id.into(),
        username: id.into(),
        display_name: id.into(),
        email: format!("{id}@example.invalid"),
        password_hash: "fixture".into(),
        auth_source: Default::default(),
        role: role.into(),
        enabled: true,
        created_at: now.to_rfc3339(),
        updated_at: now.to_rfc3339(),
    })
    .unwrap();
    db.insert_session(&Session {
        token: id.into(),
        user_id: id.into(),
        created_at: now.to_rfc3339(),
        expires_at: (now + chrono::Duration::hours(1)).to_rfc3339(),
    })
    .unwrap();
}

struct Fixture {
    addr: SocketAddr,
    state: Arc<AppState>,
    server: tokio::task::JoinHandle<()>,
    _tmp: TempDir,
}

async fn fixture() -> Fixture {
    let tmp = TempDir::new().unwrap();
    let toml = format!(
        r#"
[daemon]
data_dir = "{}"

[svn]
url = "file:///nonexistent/svn"
username = "fixture"
password_env = ""

[github]
repo = "test/repo"
token_env = ""
"#,
        tmp.path().display().to_string().replace('\\', "/")
    );
    let mut config: AppConfig = toml::from_str(&toml).unwrap();
    config.web.admin_password = Some("test-admin-pass".into());
    let db_path = tmp.path().join("reposync.db");
    let db = Database::new(&db_path).unwrap();
    db.initialize().unwrap();
    for (id, svn_url, branch) in [
        ("trunk-pair", "file:///nonexistent/svn", "trunk"),
        ("branch-pair", "file:///nonexistent/svn", "branches/feature"),
        // Another pair of the same repository, registered at a subdirectory.
        ("sub-pair", "file:///nonexistent/svn/sub/", "lib"),
        ("plain-pair", "file:///nonexistent/plain", "main"),
        ("root-pair", "file:///nonexistent/root", ""),
        // A repository where another pair syncs the derived tags path.
        ("derived-pair", "file:///nonexistent/two", "trunk"),
        ("tags-branch-pair", "file:///nonexistent/two/", "tags"),
    ] {
        let mut repo = repo(id, branch);
        repo.svn_url = svn_url.into();
        db.insert_repository(&repo).unwrap();
    }
    add_user(&db, "boss", "admin");
    add_user(&db, "reader", "user");

    let engine_db = Database::new(&db_path).unwrap();
    let git_dir = tmp.path().join("git");
    std::process::Command::new("git")
        .args(["init", "--quiet", git_dir.to_str().unwrap()])
        .status()
        .unwrap();
    let engine = Arc::new(SyncEngine::new(
        config.clone(),
        engine_db,
        SvnClient::new("file:///nonexistent/svn", "fixture", ""),
        GitClient::new(&git_dir).unwrap(),
        Arc::new(IdentityMapper::new(&IdentityConfig::default()).unwrap()),
    ));
    let (sync_tx, _) = tokio::sync::mpsc::channel(1);
    let (ws_tx, _) = tokio::sync::broadcast::channel(8);
    let state = Arc::new(AppState {
        db,
        sync_engine: engine,
        config,
        sync_trigger: sync_tx,
        ws_broadcast: ws_tx,
        sessions: tokio::sync::RwLock::new(HashMap::new()),
        import_progress: Arc::new(tokio::sync::RwLock::new(ImportProgress::default())),
        config_path: tmp.path().join("config.toml"),
        prev_net_snapshot: std::sync::Mutex::new(None),
        repo_import_progress: tokio::sync::RwLock::new(HashMap::new()),
        login_attempts: std::sync::Mutex::new(HashMap::new()),
        import_handles: tokio::sync::Mutex::new(Vec::new()),
        scheduler_service: std::sync::Mutex::new(reposync_web::SchedulerServiceState::running()),
    });
    let app = Router::new()
        .merge(api::repos::routes())
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    Fixture {
        addr,
        state,
        server,
        _tmp: tmp,
    }
}

impl Fixture {
    async fn call(&self, token: &str, method: &str, id: &str, body: Option<Value>) -> (u16, Value) {
        let url = format!("http://{}/api/repos/{id}/tags", self.addr);
        let client = reqwest::Client::new();
        let request = match method {
            "GET" => client.get(url),
            _ => client.put(url).json(&body.unwrap_or(Value::Null)),
        };
        let response = request.bearer_auth(token).send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    fn settings_audits(&self) -> i64 {
        self.state
            .db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM audit_log WHERE action = 'tag_sync_settings_changed'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }
}

#[tokio::test]
async fn tag_sync_is_off_by_default_with_a_derived_path() {
    let fx = fixture().await;
    let (status, body) = fx.call("reader", "GET", "trunk-pair", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sync_tags"], false);
    assert_eq!(body["svn_tags_path"], Value::Null);
    assert_eq!(body["effective_svn_tags_path"], "tags");
    assert_eq!(body["held_count"], 0);
    assert_eq!(body["tags"], json!([]));
    let (_, body) = fx.call("reader", "GET", "branch-pair", None).await;
    assert_eq!(body["effective_svn_tags_path"], "tags");
    let (_, body) = fx.call("reader", "GET", "plain-pair", None).await;
    assert_eq!(body["effective_svn_tags_path"], Value::Null);
    assert!(body["svn_tags_path_problem"]
        .as_str()
        .unwrap()
        .contains("set the SVN tags path"));
    let (status, _) = fx.call("reader", "GET", "missing", None).await;
    assert_eq!(status, 404);
    fx.server.abort();
}

#[tokio::test]
async fn only_an_administrator_changes_the_settings() {
    let fx = fixture().await;
    let (status, _) = fx
        .call(
            "reader",
            "PUT",
            "trunk-pair",
            Some(json!({"sync_tags": true})),
        )
        .await;
    assert_eq!(status, 403);
    let (status, _) = fx
        .call(
            "nobody",
            "PUT",
            "trunk-pair",
            Some(json!({"sync_tags": true})),
        )
        .await;
    assert_eq!(status, 401);
    assert!(
        !fx.state
            .db
            .tag_sync_settings("trunk-pair")
            .unwrap()
            .unwrap()
            .sync_tags
    );

    let (status, body) = fx
        .call(
            "boss",
            "PUT",
            "trunk-pair",
            Some(json!({"sync_tags": true})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sync_tags"], true);
    assert_eq!(body["effective_svn_tags_path"], "tags");
    assert_eq!(fx.settings_audits(), 1);
    // The same settings again are not a change.
    fx.call(
        "boss",
        "PUT",
        "trunk-pair",
        Some(json!({"sync_tags": true})),
    )
    .await;
    assert_eq!(fx.settings_audits(), 1);
    let (status, body) = fx
        .call(
            "boss",
            "PUT",
            "trunk-pair",
            Some(json!({"sync_tags": false, "svn_tags_path": " /releases/tags "})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sync_tags"], false);
    assert_eq!(body["svn_tags_path"], "releases/tags");
    assert_eq!(body["effective_svn_tags_path"], "releases/tags");
    assert_eq!(fx.settings_audits(), 2);
    fx.server.abort();
}

#[tokio::test]
async fn the_tags_path_must_lie_inside_the_repository_beside_the_branch() {
    let fx = fixture().await;
    for (id, path) in [
        ("trunk-pair", "trunk"),
        ("trunk-pair", "trunk/tags"),
        ("trunk-pair", "../tags"),
        ("trunk-pair", "tags/../x"),
        ("trunk-pair", "tags//x"),
        ("trunk-pair", "https://elsewhere/tags"),
        ("branch-pair", "branches"),
        ("branch-pair", "branches/feature/tags"),
        ("root-pair", "tags"),
    ] {
        let (status, body) = fx
            .call(
                "boss",
                "PUT",
                id,
                Some(json!({"sync_tags": false, "svn_tags_path": path})),
            )
            .await;
        assert_eq!(status, 400, "{id} {path}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains("svn_tags_path"),
            "{body}"
        );
    }
    // A pair outside a standard layout needs a path before tag sync is on.
    let (status, body) = fx
        .call(
            "boss",
            "PUT",
            "plain-pair",
            Some(json!({"sync_tags": true})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("set the SVN tags path"),
        "{body}"
    );
    let (status, body) = fx
        .call(
            "boss",
            "PUT",
            "plain-pair",
            Some(json!({"sync_tags": true, "svn_tags_path": "tags"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["effective_svn_tags_path"], "tags");
    let (status, _) = fx
        .call("boss", "PUT", "root-pair", Some(json!({"sync_tags": true})))
        .await;
    assert_eq!(status, 400);
    // Nothing refused was stored.
    for id in ["trunk-pair", "branch-pair", "root-pair"] {
        let settings = fx.state.db.tag_sync_settings(id).unwrap().unwrap();
        assert!(
            !settings.sync_tags && settings.svn_tags_path.is_none(),
            "{id}"
        );
    }
    let (status, _) = fx
        .call(
            "boss",
            "PUT",
            "trunk-pair",
            Some(json!({"sync_tags": true, "extra": 1})),
        )
        .await;
    assert_eq!(status, 422);
    fx.server.abort();
}

#[tokio::test]
async fn held_tags_are_listed_with_their_reason_and_counted() {
    let fx = fixture().await;
    let db = &fx.state.db;
    db.set_pair_tag_status(
        "trunk-pair",
        "v1",
        Some("abc"),
        state::HELD,
        Some("tag_exists_in_svn"),
    )
    .unwrap();
    db.set_pair_tag_status(
        "trunk-pair",
        "v2",
        Some("def"),
        state::WAITING,
        Some("commit_not_synced_yet"),
    )
    .unwrap();
    let (status, body) = fx.call("reader", "GET", "trunk-pair", None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["held_count"], 1);
    assert_eq!(body["tags"][0]["name"], "v1");
    assert_eq!(body["tags"][0]["state"], "held");
    assert_eq!(body["tags"][0]["reason"], "tag_exists_in_svn");
    assert_eq!(body["tags"][1]["state"], "waiting");
    fx.server.abort();
}

#[tokio::test]
async fn a_tags_path_overlapping_another_pairs_branch_is_refused() {
    let fx = fixture().await;
    for path in [
        // Is, contains, or lies inside branch-pair's branches/feature.
        "branches/feature",
        "branches",
        "branches/feature/tags",
        // sub-pair's branch is sub/lib of the same repository.
        "sub",
        "sub/lib",
        "sub/lib/tags",
    ] {
        for on in [false, true] {
            let (status, body) = fx
                .call(
                    "boss",
                    "PUT",
                    "trunk-pair",
                    Some(json!({"sync_tags": on, "svn_tags_path": path})),
                )
                .await;
            assert_eq!(status, 400, "{path}: {body}");
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("SVN branch of pair"),
                "{body}"
            );
        }
    }
    // Beside them is fine.
    let (status, body) = fx
        .call(
            "boss",
            "PUT",
            "trunk-pair",
            Some(json!({"sync_tags": true, "svn_tags_path": "sub/tags"})),
        )
        .await;
    assert_eq!(status, 200, "{body}");

    // A derived path another pair syncs as its branch.
    let (_, body) = fx.call("reader", "GET", "derived-pair", None).await;
    assert_eq!(body["effective_svn_tags_path"], Value::Null);
    assert!(
        body["svn_tags_path_problem"]
            .as_str()
            .unwrap()
            .contains("is the SVN branch of pair tags-branch-pair"),
        "{body}"
    );
    let (status, body) = fx
        .call(
            "boss",
            "PUT",
            "derived-pair",
            Some(json!({"sync_tags": true})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("tag sync cannot be turned on"),
        "{body}"
    );
    // Off, with the derived path, is stored: nothing is written then.
    let (status, _) = fx
        .call(
            "boss",
            "PUT",
            "derived-pair",
            Some(json!({"sync_tags": false})),
        )
        .await;
    assert_eq!(status, 200);
    assert!(
        !fx.state
            .db
            .tag_sync_settings("derived-pair")
            .unwrap()
            .unwrap()
            .sync_tags
    );
    fx.server.abort();
}
