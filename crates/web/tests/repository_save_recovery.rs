//! #115 real HTTP/SQLite repository-save and credential recovery regressions.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use reposync_core::config::{AppConfig, IdentityConfig};
use reposync_core::db::Database;
use reposync_core::git::GitClient;
use reposync_core::identity::IdentityMapper;
use reposync_core::import::ImportProgress;
use reposync_core::models::Repository;
use reposync_core::svn::SvnClient;
use reposync_core::sync_engine::SyncEngine;
use reposync_web::api;
use reposync_web::AppState;
use tempfile::TempDir;

const TEST_TOKEN: &str = "test-session-token-unscoped-status";

fn authed_client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {TEST_TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap()
}

fn fixture_repo(id: &str, sync_status: &str) -> Repository {
    let now = chrono::Utc::now().to_rfc3339();
    Repository {
        id: id.into(),
        name: id.into(),
        svn_url: "file:///nonexistent/svn".into(),
        svn_branch: "trunk".into(),
        svn_username: "fixture".into(),
        git_provider: "github".into(),
        git_api_url: "http://127.0.0.1:1".into(),
        git_repo: "test/repo".into(),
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
        sync_status: sync_status.into(),
        total_syncs: 0,
        total_errors: 0,
        allowed_paths: None,
        blocked_patterns: None,
        consecutive_errors: 0,
        teams_webhook_url: None,
    }
}

async fn save_fixture(
    repos: &[(&str, &str)],
) -> (
    SocketAddr,
    Arc<AppState>,
    tokio::task::JoinHandle<()>,
    TempDir,
) {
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
    db.set_state("sync_state", "idle").unwrap();

    for (id, status) in repos {
        db.insert_repository(&fixture_repo(id, status)).unwrap();
    }

    let engine_db = Database::new(&db_path).unwrap();
    engine_db.initialize().unwrap();
    let git_dir = tmp.path().join("git");
    std::process::Command::new("git")
        .args(["init", git_dir.to_str().unwrap()])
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
    state.sessions.write().await.insert(
        TEST_TOKEN.into(),
        chrono::Utc::now() + chrono::Duration::hours(1),
    );

    let app = Router::new()
        .merge(api::repos::routes())
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, state, server, tmp)
}

fn create_body(request: &str) -> serde_json::Value {
    serde_json::json!({"name":"Synthetic recovery","svn_url":"svn://127.0.0.1/nonexistent", "svn_branch":"trunk",
        "git_repo":"test/repo","git_branch":"main","save_request_id":request})
}
/// Give the pair the checkpoint a finished import leaves, so the scheduler would sync it.
fn mark_imported(state: &AppState, id: &str) {
    let sha = "a".repeat(40);
    state
        .db
        .conn()
        .execute(
            "UPDATE repositories SET last_svn_rev=2,last_git_sha=?1,last_sync_at=datetime('now') WHERE id=?2",
            rusqlite::params![sha, id],
        )
        .unwrap();
    state
        .db
        .set_state(&format!("last_svn_rev_{id}"), "2")
        .unwrap();
    state
        .db
        .set_state(&format!("last_git_sha_{id}"), &sha)
        .unwrap();
}

async fn create(
    client: &reqwest::Client,
    addr: SocketAddr,
    body: &serde_json::Value,
) -> serde_json::Value {
    let response = client
        .post(format!("http://{addr}/api/repos"))
        .json(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

#[tokio::test]
async fn rs115_http_partial_credential_failure_keeps_created_id_and_retries_atomically() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let request = uuid::Uuid::new_v4().to_string();
    let body = create_body(&request);
    let created = create(&client, addr, &body).await;
    let id = created["id"].as_str().unwrap();
    let credential_id = uuid::Uuid::new_v4().to_string();
    let credentials = serde_json::json!({"save_request_id":credential_id,
        "expected_updated_at":created["save_receipt"]["configuration_updated_at"],"svn_password":"synthetic-private-svn","git_token":"synthetic-private-git"});
    state.db.conn().execute_batch("CREATE TRIGGER reject_git BEFORE INSERT ON kv_state WHEN NEW.key LIKE 'secret_git_token_%' BEGIN SELECT RAISE(ABORT,'private storage failure'); END;").unwrap();
    let response = client
        .post(format!("http://{addr}/api/repos/{id}/credentials"))
        .json(&credentials)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    let message = response.text().await.unwrap();
    assert!(!message.contains("synthetic-private"));
    assert!(!message.contains("private storage failure"));
    assert!(state.db.get_repository(id).unwrap().is_some());
    assert_eq!(state.db.list_repositories().unwrap().len(), 1);
    assert!(state
        .db
        .get_state(&format!("secret_svn_password_{id}"))
        .unwrap()
        .is_none());
    assert!(state
        .db
        .get_state(&format!("secret_git_token_{id}"))
        .unwrap()
        .is_none());
    let missing = client
        .get(format!(
            "http://{addr}/api/repos/{id}/save-requests/{credential_id}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    state
        .db
        .conn()
        .execute_batch("DROP TRIGGER reject_git")
        .unwrap();
    let repeated = create(&client, addr, &body).await;
    assert_eq!(repeated["id"], created["id"]);
    let response = client
        .post(format!("http://{addr}/api/repos/{id}/credentials"))
        .json(&credentials)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let result: serde_json::Value = response.json().await.unwrap();
    assert_eq!(result["save_receipt"]["request_id"], credential_id);
    assert_eq!(
        state
            .db
            .get_state(&format!("secret_svn_password_{id}"))
            .unwrap()
            .as_deref(),
        Some("synthetic-private-svn")
    );
    assert_eq!(
        state
            .db
            .get_state(&format!("secret_git_token_{id}"))
            .unwrap()
            .as_deref(),
        Some("synthetic-private-git")
    );
    assert_eq!(state.db.list_repositories().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn rs115_http_lost_create_and_credential_responses_do_not_duplicate_or_replay_newer_values() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let request = uuid::Uuid::new_v4().to_string();
    let body = create_body(&request);
    let first = create(&client, addr, &body).await;
    let id = first["id"].as_str().unwrap();
    let (a, b) = tokio::join!(create(&client, addr, &body), create(&client, addr, &body));
    assert_eq!(a["id"], first["id"]);
    assert_eq!(b["id"], first["id"]);
    assert_eq!(state.db.list_repositories().unwrap().len(), 1);
    let mut changed = body.clone();
    changed["name"] = "Different content".into();
    assert_eq!(
        client
            .post(format!("http://{addr}/api/repos"))
            .json(&changed)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let config_lookup = client
        .get(format!(
            "http://{addr}/api/repository-save-requests/{request}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(config_lookup.status(), 200);
    assert_eq!(
        config_lookup.json::<serde_json::Value>().await.unwrap()["repo_id"],
        id
    );
    let old_id = uuid::Uuid::new_v4().to_string();
    let old = serde_json::json!({"save_request_id":old_id,"svn_password":"old-secret-秘密"});
    let endpoint = format!("http://{addr}/api/repos/{id}/credentials");
    assert_eq!(
        client
            .post(&endpoint)
            .json(&old)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let new = serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),"svn_password":"newer-secret"});
    assert_eq!(
        client
            .post(&endpoint)
            .json(&new)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .post(&endpoint)
            .json(&old)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        state
            .db
            .get_state(&format!("secret_svn_password_{id}"))
            .unwrap()
            .as_deref(),
        Some("newer-secret")
    );
    let mut mismatch = old.clone();
    mismatch["svn_password"] = "changed-secret".into();
    assert_eq!(
        client
            .post(&endpoint)
            .json(&mismatch)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let receipt = client
        .get(format!(
            "http://{addr}/api/repos/{id}/save-requests/{old_id}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(receipt.status(), 200);
    let text = receipt.text().await.unwrap();
    assert!(!text.contains("old-secret"));
    assert!(!text.contains("payload_mac"));
    assert!(!text.contains("scope_uuid"));
    server.abort();
}

#[tokio::test]
async fn rs115_http_update_receipt_cas_and_explicit_policy_clear_preserve_runtime_progress() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let created = create(
        &client,
        addr,
        &create_body(&uuid::Uuid::new_v4().to_string()),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let mut model = state.db.get_repository(id).unwrap().unwrap();
    model.allowed_paths = Some("[\"old\"]".into());
    model.blocked_patterns = Some("[\"old\"]".into());
    state.db.update_repository(&model).unwrap();
    state.db.conn().execute("UPDATE repositories SET last_svn_rev=99,last_git_sha='live',total_syncs=8,total_errors=4 WHERE id=?1",[id]).unwrap();
    let request = uuid::Uuid::new_v4().to_string();
    let body = serde_json::json!({"save_request_id":request,"expected_updated_at":created["updated_at"],"name":"Edited", "allowed_paths":null,"blocked_patterns":null});
    let endpoint = format!("http://{addr}/api/repos/{id}");
    let response = client.put(&endpoint).json(&body).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let edited: serde_json::Value = response.json().await.unwrap();
    let actual = state.db.get_repository(id).unwrap().unwrap();
    assert_eq!(actual.name, "Edited");
    assert_eq!(actual.last_svn_rev, 99);
    assert_eq!(actual.total_errors, 4);
    assert!(actual.allowed_paths.is_none());
    assert!(actual.blocked_patterns.is_none());
    let mut newer = actual;
    newer.name = "Newer administrator settings".into();
    newer.updated_at = (chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
    state.db.update_repository(&newer).unwrap();
    // A known receipt remains recoverable without re-applying its old configuration.
    assert_eq!(
        client
            .put(&endpoint)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        state.db.get_repository(id).unwrap().unwrap().name,
        "Newer administrator settings"
    );
    let stale = serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),"expected_updated_at":created["updated_at"],"name":"Stale"});
    assert_eq!(
        client
            .put(&endpoint)
            .json(&stale)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let credentials = serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),"expected_updated_at":edited["save_receipt"]["configuration_updated_at"],"git_token":"must-not-write"});
    assert_eq!(
        client
            .post(format!("{endpoint}/credentials"))
            .json(&credentials)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert!(state
        .db
        .get_state(&format!("secret_git_token_{id}"))
        .unwrap()
        .is_none());
    server.abort();
}

fn actor_session(state: &AppState, token: &str, role: &str) {
    let now = chrono::Utc::now().to_rfc3339();
    let id = format!("actor-{token}");
    state
        .db
        .insert_user(&reposync_core::models::User {
            id: id.clone(),
            username: id.clone(),
            display_name: id.clone(),
            email: "fixture@example.invalid".into(),
            password_hash: "unused".into(),
            auth_source: Default::default(),
            role: role.into(),
            enabled: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        })
        .unwrap();
    state
        .db
        .insert_session(&reposync_core::models::Session {
            token: token.into(),
            user_id: id,
            created_at: now,
            expires_at: (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
        })
        .unwrap();
}

#[tokio::test]
async fn rs115_http_receipts_and_writes_are_actor_bound_and_unknown_credentials_refuse() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    actor_session(&state, "admin-a", "admin");
    actor_session(&state, "admin-b", "admin");
    actor_session(&state, "viewer", "user");
    let client = reqwest::Client::new();
    let request = uuid::Uuid::new_v4().to_string();
    let body = create_body(&request);
    let base = format!("http://{addr}/api/repos");
    assert_eq!(
        client
            .post(&base)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .post(&base)
            .bearer_auth("viewer")
            .json(&body)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let response = client
        .post(&base)
        .bearer_auth("admin-a")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let created: serde_json::Value = response.json().await.unwrap();
    let id = created["id"].as_str().unwrap();
    let lookup = format!("http://{addr}/api/repository-save-requests/{request}");
    assert_eq!(
        client
            .get(&lookup)
            .bearer_auth("admin-b")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        client
            .get(&lookup)
            .bearer_auth("viewer")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        client
            .get(&lookup)
            .bearer_auth("admin-a")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let credential_url = format!("{base}/{id}/credentials");
    assert_eq!(client.post(&credential_url).bearer_auth("admin-a").json(&serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),"unknown_password":"not-stored"})).send().await.unwrap().status(),422);
    assert_eq!(
        client
            .post(&credential_url)
            .bearer_auth("admin-a")
            .json(&serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string()}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(state
        .db
        .get_state(&format!("secret_svn_password_{id}"))
        .unwrap()
        .is_none());
    server.abort();
}

/// A pair's Git branch is fetched and pushed as `refs/heads/<name>`, so a name
/// Git refuses is refused when the pair is created or edited, and nothing is
/// stored.
#[tokio::test]
async fn pair_git_branch_must_be_a_branch_git_accepts() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    for branch in [
        "",
        " ",
        "main ",
        "refs/heads/main",
        "-main",
        "a..b",
        "HEAD",
        "x.lock",
    ] {
        let mut body = create_body(&uuid::Uuid::new_v4().to_string());
        body["git_branch"] = serde_json::json!(branch);
        let response = client
            .post(format!("http://{addr}/api/repos"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{branch:?}");
        let text = response.text().await.unwrap();
        assert!(text.contains("git_branch"), "{branch:?}: {text}");
    }
    assert!(state.db.list_repositories().unwrap().is_empty());

    let mut body = create_body(&uuid::Uuid::new_v4().to_string());
    body["git_branch"] = serde_json::json!("release/2.x");
    let created = create(&client, addr, &body).await;
    let id = created["id"].as_str().unwrap();
    let endpoint = format!("http://{addr}/api/repos/{id}");
    for branch in ["", "feature branch", "refs/heads/release/2.x"] {
        let edit = serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),
            "expected_updated_at":created["updated_at"],"git_branch":branch});
        let response = client.put(&endpoint).json(&edit).send().await.unwrap();
        assert_eq!(response.status(), 400, "{branch:?}");
    }
    assert_eq!(
        state.db.get_repository(id).unwrap().unwrap().git_branch,
        "release/2.x"
    );
    // An edit that sets a valid branch saves.
    let edit = serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),
        "expected_updated_at":created["updated_at"],"git_branch":"develop"});
    let response = client.put(&endpoint).json(&edit).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let edited: serde_json::Value = response.json().await.unwrap();
    assert_eq!(
        state.db.get_repository(id).unwrap().unwrap().git_branch,
        "develop"
    );

    // A pair stored before this check with a branch Git refuses can still have
    // its other settings saved, with or without its stored branch in the
    // request (the edit form always sends it). Changing it to another invalid
    // name is still refused.
    let mut legacy = state.db.get_repository(id).unwrap().unwrap();
    legacy.git_branch = "main ".into();
    legacy.updated_at = edited["updated_at"].as_str().unwrap().into();
    state.db.update_repository(&legacy).unwrap();
    let mut expected = edited["updated_at"].clone();
    for edit in [
        serde_json::json!({"name":"Renamed"}),
        serde_json::json!({"name":"Renamed again","git_branch":"main "}),
    ] {
        let mut edit = edit;
        edit["save_request_id"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
        edit["expected_updated_at"] = expected.clone();
        let response = client.put(&endpoint).json(&edit).send().await.unwrap();
        assert_eq!(response.status(), 200, "{edit}");
        let saved: serde_json::Value = response.json().await.unwrap();
        assert_eq!(saved["name"], edit["name"]);
        assert_eq!(saved["git_branch"], "main ");
        expected = saved["updated_at"].clone();
    }
    let edit = serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),
        "expected_updated_at":expected,"git_branch":"main  "});
    let response = client.put(&endpoint).json(&edit).send().await.unwrap();
    assert_eq!(response.status(), 400);
    server.abort();
}

/// Sync builds its SVN branch URL from the pair's address and branch, and its
/// Git base from the API address. Values it could not use are refused when the
/// pair is created or edited, nothing is stored, and the address is not echoed.
#[tokio::test]
async fn pair_addresses_must_be_usable() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let bad: &[(&str, &str, &str)] = &[
        ("svn_url", "svn.example.test/repo", "svn_url"),
        ("svn_url", "ftp://svn.example.test/repo", "svn_url"),
        (
            "svn_url",
            "https://u:hunter2@svn.example.test/repo",
            "svn_url",
        ),
        ("svn_url", "https://svn.example.test/a/../b", "svn_url"),
        ("svn_branch", "trunk/../other", "svn_branch"),
        ("svn_branch", "a//b", "svn_branch"),
        ("git_api_url", "git.example.test/api", "git_api_url"),
        ("git_api_url", "ssh://git.example.test/api", "git_api_url"),
        (
            "git_api_url",
            "https://u:hunter2@git.example.test/api",
            "git_api_url",
        ),
        (
            "git_api_url",
            "https://git.example.test/api?token=hunter2",
            "git_api_url",
        ),
        (
            "git_api_url",
            " https://git.example.test/api",
            "git_api_url",
        ),
        ("git_repo", "org/repo ", "git_repo"),
        ("git_repo", "org/my repo", "git_repo"),
        ("git_repo", "org/repo\n", "git_repo"),
    ];
    for (field, value, names) in bad {
        let mut body = create_body(&uuid::Uuid::new_v4().to_string());
        body[*field] = serde_json::json!(value);
        let response = client
            .post(format!("http://{addr}/api/repos"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{field} {value:?}");
        let text = response.text().await.unwrap();
        assert!(text.contains(names), "{field} {value:?}: {text}");
        assert!(!text.contains("hunter2"), "{text}");
    }
    assert!(state.db.list_repositories().unwrap().is_empty());

    // Forms the engine accepts are accepted, a local Git base included.
    let mut body = create_body(&uuid::Uuid::new_v4().to_string());
    body["svn_url"] = serde_json::json!("svn+ssh://deploy@svn.example.test/repo/");
    body["svn_branch"] = serde_json::json!("/branches/release 2");
    body["git_api_url"] = serde_json::json!("file:///srv/git");
    let created = create(&client, addr, &body).await;
    let id = created["id"].as_str().unwrap();
    let endpoint = format!("http://{addr}/api/repos/{id}");
    assert_eq!(
        state
            .db
            .get_repository(id)
            .unwrap()
            .unwrap()
            .sync_configuration_problem(),
        None
    );

    for (field, value, _) in bad {
        let mut edit = serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),
            "expected_updated_at":created["updated_at"]});
        edit[*field] = serde_json::json!(value);
        let response = client.put(&endpoint).json(&edit).send().await.unwrap();
        assert_eq!(response.status(), 400, "{field} {value:?}");
        let text = response.text().await.unwrap();
        assert!(!text.contains("hunter2"), "{text}");
    }
    let stored = state.db.get_repository(id).unwrap().unwrap();
    assert_eq!(stored.svn_url, "svn+ssh://deploy@svn.example.test/repo/");
    assert_eq!(stored.svn_branch, "/branches/release 2");
    assert_eq!(stored.git_api_url, "file:///srv/git");

    let edit = serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),
        "expected_updated_at":created["updated_at"],
        "svn_url":"https://svn.example.test/repo","svn_branch":"trunk",
        "git_api_url":"http://10.0.0.5:3000/api/v1/"});
    let response = client.put(&endpoint).json(&edit).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let edited: serde_json::Value = response.json().await.unwrap();

    // A pair stored before this check with addresses sync refuses can still
    // have its other settings saved, with or without the stored values in the
    // request (the edit form always sends them). Changing one to another
    // unusable value is still refused.
    let mut legacy = state.db.get_repository(id).unwrap().unwrap();
    legacy.svn_url = "svn.example.test/repo".into();
    legacy.svn_branch = "a//b".into();
    legacy.git_api_url = "git.example.test/api".into();
    legacy.git_repo = "org/my repo".into();
    legacy.updated_at = edited["updated_at"].as_str().unwrap().into();
    state.db.update_repository(&legacy).unwrap();
    let mut expected = edited["updated_at"].clone();
    for edit in [
        serde_json::json!({"name":"Renamed"}),
        serde_json::json!({"name":"Renamed again","svn_url":"svn.example.test/repo",
            "svn_branch":"a//b","git_api_url":"git.example.test/api","git_repo":"org/my repo"}),
    ] {
        let mut edit = edit;
        edit["save_request_id"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
        edit["expected_updated_at"] = expected.clone();
        let response = client.put(&endpoint).json(&edit).send().await.unwrap();
        assert_eq!(response.status(), 200, "{edit}");
        let saved: serde_json::Value = response.json().await.unwrap();
        assert_eq!(saved["name"], edit["name"]);
        assert_eq!(saved["svn_url"], "svn.example.test/repo");
        expected = saved["updated_at"].clone();
    }
    // Fixing only the branch leaves the address unusable, so it is refused;
    // fixing both saves.
    for (edit, status) in [
        (serde_json::json!({"svn_branch":"trunk"}), 400),
        (
            serde_json::json!({"git_api_url":"git.example.test/other"}),
            400,
        ),
        (serde_json::json!({"git_repo":"org/other repo"}), 400),
        (
            serde_json::json!({"svn_branch":"trunk","svn_url":"https://svn.example.test/repo"}),
            200,
        ),
    ] {
        let mut edit = edit;
        edit["save_request_id"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
        edit["expected_updated_at"] = expected.clone();
        let response = client.put(&endpoint).json(&edit).send().await.unwrap();
        assert_eq!(response.status(), status, "{edit}");
    }
    server.abort();
}

/// The LFS threshold must be 0 (disabled) up to the bound, so its byte value
/// cannot overflow. A pair stored before the bound can still have its other
/// settings saved.
#[tokio::test]
async fn pair_lfs_threshold_must_be_within_bounds() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let max = reposync_core::models::MAX_LFS_THRESHOLD_MB;
    for mb in [-1, max + 1, i64::MAX] {
        let mut body = create_body(&uuid::Uuid::new_v4().to_string());
        body["lfs_threshold_mb"] = serde_json::json!(mb);
        let response = client
            .post(format!("http://{addr}/api/repos"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{mb}");
        let text = response.text().await.unwrap();
        assert!(text.contains("lfs_threshold_mb"), "{mb}: {text}");
    }
    assert!(state.db.list_repositories().unwrap().is_empty());

    let mut body = create_body(&uuid::Uuid::new_v4().to_string());
    body["lfs_threshold_mb"] = serde_json::json!(max);
    let created = create(&client, addr, &body).await;
    assert_eq!(created["lfs_threshold_mb"], max);
    let id = created["id"].as_str().unwrap();
    let endpoint = format!("http://{addr}/api/repos/{id}");
    for mb in [-5, max + 1] {
        let edit = serde_json::json!({"save_request_id":uuid::Uuid::new_v4().to_string(),
            "expected_updated_at":created["updated_at"],"lfs_threshold_mb":mb});
        let response = client.put(&endpoint).json(&edit).send().await.unwrap();
        assert_eq!(response.status(), 400, "{mb}");
    }
    assert_eq!(
        state
            .db
            .get_repository(id)
            .unwrap()
            .unwrap()
            .lfs_threshold_mb,
        max
    );

    // A legacy out-of-range value converts without overflow and does not
    // block other edits, with or without the stored value in the request.
    let mut legacy = state.db.get_repository(id).unwrap().unwrap();
    legacy.lfs_threshold_mb = i64::MAX;
    state.db.update_repository(&legacy).unwrap();
    assert_eq!(legacy.lfs_threshold_bytes(), u64::MAX);
    let mut expected = serde_json::json!(legacy.updated_at);
    for edit in [
        serde_json::json!({"name":"Renamed"}),
        serde_json::json!({"name":"Renamed again","lfs_threshold_mb":i64::MAX}),
        serde_json::json!({"name":"Back in range","lfs_threshold_mb":10}),
    ] {
        let mut edit = edit;
        edit["save_request_id"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
        edit["expected_updated_at"] = expected.clone();
        let response = client.put(&endpoint).json(&edit).send().await.unwrap();
        assert_eq!(response.status(), 200, "{edit}");
        let saved: serde_json::Value = response.json().await.unwrap();
        assert_eq!(saved["name"], edit["name"]);
        expected = saved["updated_at"].clone();
    }
    assert_eq!(
        state
            .db
            .get_repository(id)
            .unwrap()
            .unwrap()
            .lfs_threshold_mb,
        10
    );
    server.abort();
}

/// A pair stored before branch names were checked cannot start or resume an
/// import: the stored name would reach `git push` as an argument.
#[tokio::test]
async fn import_refuses_a_stored_branch_git_would_misread() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let created = create(
        &client,
        addr,
        &create_body(&uuid::Uuid::new_v4().to_string()),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let mut legacy = state.db.get_repository(id).unwrap().unwrap();
    legacy.git_branch = "--force".into();
    state.db.update_repository(&legacy).unwrap();

    for path in [
        format!("http://{addr}/api/repos/{id}/import"),
        format!("http://{addr}/api/repos/{id}/import/no-such-operation/resume"),
    ] {
        let response = client.post(&path).send().await.unwrap();
        assert_eq!(response.status(), 400, "{path}");
        let text = response.text().await.unwrap();
        assert!(text.contains("git_branch"), "{path}: {text}");
    }
    let after = state.db.get_repository(id).unwrap().unwrap();
    assert_eq!(after.sync_status, legacy.sync_status);
    assert!(state.db.active_import_operation(id).unwrap().is_none());
    server.abort();
}

/// A manual sync request does not report "triggered" for a pair whose stored
/// settings scheduled sync refuses; it names the setting instead.
#[tokio::test]
async fn manual_sync_names_the_stored_setting_that_blocks_sync() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let created = create(
        &client,
        addr,
        &create_body(&uuid::Uuid::new_v4().to_string()),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let url = format!("http://{addr}/api/repos/{id}/sync");
    mark_imported(&state, id);
    let detail_url = format!("http://{addr}/api/repos/{id}");
    let good = state.db.get_repository(id).unwrap().unwrap();

    let response = client.post(&url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["ok"], true);

    type Break = fn(&mut reposync_core::models::Repository);
    let cases: [(&str, Break); 6] = [
        ("git_branch must not start with '-'", |r| {
            r.git_branch = "--force".into()
        }),
        ("git_branch must not be empty", |r| {
            r.git_branch = String::new()
        }),
        (
            "svn_url or svn_branch is not usable: expected a confined",
            |r| r.svn_branch = "a/../b".into(),
        ),
        (
            "svn_url or svn_branch is not usable: unsupported SVN URL",
            |r| r.svn_url = "svn://host/repo?x=1".into(),
        ),
        ("allowed_paths must be a JSON array of strings", |r| {
            r.allowed_paths = Some("\"src/\"".into())
        }),
        ("blocked_patterns must be a JSON array of strings", |r| {
            r.blocked_patterns = Some("{}".into())
        }),
    ];
    for (expected, break_it) in cases {
        let mut broken = good.clone();
        break_it(&mut broken);
        state.db.update_repository(&broken).unwrap();
        let response = client.post(&url).send().await.unwrap();
        assert_eq!(response.status(), 400, "{expected}");
        let text = response.text().await.unwrap();
        assert!(text.contains(expected), "{expected}: {text}");
        assert!(text.contains("sync cannot run"), "{expected}: {text}");
        // The pair's detail names the same problem, so the page can show it.
        let detail: serde_json::Value = client
            .get(&detail_url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let shown = detail["sync_configuration_problem"].as_str().unwrap_or("");
        assert!(shown.contains(expected), "{expected}: {detail}");
    }

    // Valid optional settings do not block.
    let mut fine = good.clone();
    fine.allowed_paths = Some("[\"src/\"]".into());
    fine.blocked_patterns = Some("[]".into());
    state.db.update_repository(&fine).unwrap();
    assert_eq!(client.post(&url).send().await.unwrap().status(), 200);
    let detail: serde_json::Value = client
        .get(&detail_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        detail.get("sync_configuration_problem").is_none(),
        "{detail}"
    );
    // The stored path rules come back, so an edit that resends the form
    // does not clear them.
    assert_eq!(detail["allowed_paths"], "[\"src/\"]");
    assert_eq!(detail["blocked_patterns"], "[]");
    server.abort();
}

/// The pair page reads the detail and sends its settings back on save. The
/// stored path rules must survive that round trip when they were not edited.
#[tokio::test]
async fn resending_the_detail_on_save_keeps_the_stored_path_rules() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let created = create(
        &client,
        addr,
        &create_body(&uuid::Uuid::new_v4().to_string()),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let mut model = state.db.get_repository(id).unwrap().unwrap();
    model.allowed_paths = Some("[\"src/\",\"docs/my file.md\"]".into());
    model.blocked_patterns = Some("[\"*.key\"]".into());
    state.db.update_repository(&model).unwrap();

    let endpoint = format!("http://{addr}/api/repos/{id}");
    let detail: serde_json::Value = client
        .get(&endpoint)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let body = serde_json::json!({
        "save_request_id": uuid::Uuid::new_v4().to_string(),
        "expected_updated_at": detail["updated_at"],
        "name": "Renamed",
        "poll_interval_secs": 300,
        "allowed_paths": detail["allowed_paths"],
        "blocked_patterns": detail["blocked_patterns"],
    });
    let response = client.put(&endpoint).json(&body).send().await.unwrap();
    assert_eq!(response.status(), 200);

    let stored = state.db.get_repository(id).unwrap().unwrap();
    assert_eq!(stored.name, "Renamed");
    assert_eq!(stored.allowed_paths, model.allowed_paths);
    assert_eq!(stored.blocked_patterns, model.blocked_patterns);
    server.abort();
}

/// The audit entry for Sync Now names the signed-in user and the pair, whether or not the
/// request was queued.
#[tokio::test]
async fn manual_sync_audit_entry_names_the_user_and_the_pair() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let created = create(
        &authed_client(),
        addr,
        &create_body(&uuid::Uuid::new_v4().to_string()),
    )
    .await;
    let id = created["id"].as_str().unwrap();

    // From here on sessions belong to users.
    let now = chrono::Utc::now();
    state
        .db
        .insert_user(&reposync_core::models::User {
            id: "user-id-1".into(),
            username: "dana".into(),
            display_name: "Dana".into(),
            email: "dana@example.invalid".into(),
            password_hash: "unused".into(),
            auth_source: Default::default(),
            role: "admin".into(),
            enabled: true,
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
        })
        .unwrap();
    state
        .db
        .insert_session(&reposync_core::models::Session {
            token: "dana-token".into(),
            user_id: "user-id-1".into(),
            created_at: now.to_rfc3339(),
            expires_at: (now + chrono::Duration::hours(1)).to_rfc3339(),
        })
        .unwrap();
    let dana = reqwest::Client::new();
    let ask = || {
        dana.post(format!("http://{addr}/api/repos/{id}/sync"))
            .bearer_auth("dana-token")
            .send()
    };

    // Not queued while the pair has not been imported, queued once it has.
    let refused: serde_json::Value = ask().await.unwrap().json().await.unwrap();
    assert_eq!(refused["queued"], false, "{refused}");
    mark_imported(&state, id);
    let queued: serde_json::Value = ask().await.unwrap().json().await.unwrap();
    assert_eq!(queued["queued"], true, "{queued}");

    let entries = state
        .db
        .list_audit_log_by_action("sync_trigger", 20)
        .unwrap();
    assert_eq!(entries.len(), 2, "{entries:?}");
    for starts in ["Manual sync asked", "Manual sync triggered"] {
        let entry = entries
            .iter()
            .find(|entry| {
                entry
                    .details
                    .as_deref()
                    .unwrap_or_default()
                    .starts_with(starts)
            })
            .unwrap_or_else(|| panic!("no entry '{starts}': {entries:?}"));
        assert_eq!(entry.author.as_deref(), Some("dana"), "{entry:?}");
        assert_eq!(entry.repo_id.as_deref(), Some(id), "{entry:?}");
    }
    // The repository filter of the audit listing finds them.
    let (rows, total) = state
        .db
        .list_audit_log_filtered(Some(id), None, Some("sync_trigger"), 20, 0)
        .unwrap();
    assert_eq!((rows.len(), total), (2, 2));
    server.abort();
}

/// A pair held until a write is reconciled is skipped by the scheduler, so
/// a manual sync request for it is not queued and the reply says why.
#[tokio::test]
async fn manual_sync_is_not_queued_for_a_pair_held_for_reconciliation() {
    use reposync_core::db::git_push_operations::GitPushIntent;
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let created = create(
        &client,
        addr,
        &create_body(&uuid::Uuid::new_v4().to_string()),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let url = format!("http://{addr}/api/repos/{id}/sync");
    mark_imported(&state, id);
    let sha = "a".repeat(40);
    let tree = "b".repeat(40);
    let push = state
        .db
        .begin_svn_to_git_push(GitPushIntent {
            repo_id: id,
            initiator_id: "fixture",
            request_id: "held-push",
            target_fingerprint: "target",
            source_svn_rev: 2,
            source_svn_author: "fixture",
            source_svn_message: "fixture",
            pre_push_git_remote: "file:///fixture/git",
            pre_push_git_branch: "main",
            pre_push_git_sha: &sha,
            pre_push_git_tree: Some(&tree),
            intended_local_git_sha: &"c".repeat(40),
            intended_local_git_parent: Some(&sha),
            intended_local_git_tree: &tree,
        })
        .unwrap();

    // Still in flight: not a hold, the request is queued.
    let body: serde_json::Value = client
        .post(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["queued"], true, "{body}");
    state.db.clear_manual_sync_request(id).unwrap();

    state
        .db
        .hold_svn_to_git_reconciliation(id, &push.id, "fixture hold")
        .unwrap();
    let body: serde_json::Value = client
        .post(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["queued"], false, "{body}");
    assert_eq!(body["not_queued_reason"], "held");
    assert!(!state.db.manual_sync_requested(id));
    server.abort();
}

/// While a branch pair is being published, the scheduler skips the parent and
/// the new pair. Sync Now says so for both and queues nothing; once the publish
/// has ended, the request is queued again.
#[tokio::test]
async fn manual_sync_is_not_queued_while_a_branch_pair_is_being_published() {
    use reposync_core::db::late_pair_publish_operations::LatePairPublishState;
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let mut ids = Vec::new();
    for name in ["Parent", "Child", "Bystander"] {
        let mut body = create_body(&uuid::Uuid::new_v4().to_string());
        body["name"] = serde_json::json!(name);
        body["git_repo"] = serde_json::json!(format!("test/{}", name.to_lowercase()));
        let created = create(&client, addr, &body).await;
        let id = created["id"].as_str().unwrap().to_string();
        mark_imported(&state, &id);
        ids.push(id);
    }
    let (parent, child, bystander) = (&ids[0], &ids[1], &ids[2]);
    for id in [child, bystander] {
        state
            .db
            .conn()
            .execute(
                "UPDATE repositories SET parent_id=?1 WHERE id=?2",
                rusqlite::params![parent, id],
            )
            .unwrap();
    }
    let ask = |id: &str| {
        client
            .post(format!("http://{addr}/api/repos/{id}/sync"))
            .send()
    };

    let mut operation = state
        .db
        .create_late_pair_publish_operation(
            parent,
            "fixture",
            "publish-request",
            "fingerprint",
            "feature",
            "branches/feature",
            &"a".repeat(40),
            &"b".repeat(40),
            1,
            1,
            "v1",
        )
        .unwrap();
    operation.state = LatePairPublishState::ChildRegistered;
    operation.child_repo_id = Some(child.clone());
    let mut operation = state
        .db
        .update_late_pair_publish_operation(operation)
        .unwrap();

    for id in [parent, child] {
        let body: serde_json::Value = ask(id).await.unwrap().json().await.unwrap();
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["queued"], false, "{body}");
        assert_eq!(body["not_queued_reason"], "publishing", "{body}");
        assert!(!state.db.manual_sync_requested(id));
    }
    // Another child of the same parent is not the pair being published.
    let body: serde_json::Value = ask(bystander).await.unwrap().json().await.unwrap();
    assert_eq!(body["queued"], true, "{body}");

    operation.state = LatePairPublishState::Failed;
    state
        .db
        .update_late_pair_publish_operation(operation)
        .unwrap();
    for id in [parent, child] {
        let body: serde_json::Value = ask(id).await.unwrap().json().await.unwrap();
        assert_eq!(body["queued"], true, "{body}");
    }
    server.abort();
}

/// A pair refresh holds the branch pair and its parent, and the scheduler's
/// writer window refuses both. Sync Now says so for both and queues nothing;
/// a pair outside the refresh is queued, and so are the two once the hold is gone.
#[tokio::test]
async fn manual_sync_is_not_queued_while_a_pair_refresh_holds_the_pair() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let mut ids = Vec::new();
    for name in ["Parent", "Child", "Bystander"] {
        let mut body = create_body(&uuid::Uuid::new_v4().to_string());
        body["name"] = serde_json::json!(name);
        body["git_repo"] = serde_json::json!(format!("test/{}", name.to_lowercase()));
        let created = create(&client, addr, &body).await;
        let id = created["id"].as_str().unwrap().to_string();
        mark_imported(&state, &id);
        ids.push(id);
    }
    let (parent, child, bystander) = (&ids[0], &ids[1], &ids[2]);
    let ask = |id: &str| {
        client
            .post(format!("http://{addr}/api/repos/{id}/sync"))
            .send()
    };

    let hold_key = "pair_refresh_local_hold:fixture";
    state
        .db
        .set_state(
            hold_key,
            &serde_json::json!({"child": child, "parent": parent, "request_id": "fixture",
                "operation_id": "fixture"})
            .to_string(),
        )
        .unwrap();
    for id in [parent, child] {
        let body: serde_json::Value = ask(id).await.unwrap().json().await.unwrap();
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["queued"], false, "{body}");
        assert_eq!(body["not_queued_reason"], "refreshing", "{body}");
        assert!(!state.db.manual_sync_requested(id));
    }
    let body: serde_json::Value = ask(bystander).await.unwrap().json().await.unwrap();
    assert_eq!(body["queued"], true, "{body}");

    state
        .db
        .conn()
        .execute("DELETE FROM kv_state WHERE key=?1", [hold_key])
        .unwrap();
    for id in [parent, child] {
        let body: serde_json::Value = ask(id).await.unwrap().json().await.unwrap();
        assert_eq!(body["queued"], true, "{body}");
        state.db.clear_manual_sync_request(id).unwrap();
    }

    // A hold record that cannot be read is not taken for "no hold".
    state.db.set_state(hold_key, "not a hold record").unwrap();
    let body: serde_json::Value = ask(parent).await.unwrap().json().await.unwrap();
    assert_eq!(body["queued"], false, "{body}");
    assert_eq!(body["not_queued_reason"], "refreshing", "{body}");
    assert!(!state.db.manual_sync_requested(parent));
    server.abort();
}

/// A manual sync request is queued for the scheduler only when the pair can
/// act on it: sync is on and its stored settings are usable.
#[tokio::test]
async fn manual_sync_queues_a_request_only_for_a_pair_that_can_sync() {
    let (addr, state, server, _tmp) = save_fixture(&[]).await;
    let client = authed_client();
    let created = create(
        &client,
        addr,
        &create_body(&uuid::Uuid::new_v4().to_string()),
    )
    .await;
    let id = created["id"].as_str().unwrap();
    let url = format!("http://{addr}/api/repos/{id}/sync");

    // Never imported: the scheduler would skip the pair, so nothing is queued.
    let body: serde_json::Value = client
        .post(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["queued"], false, "{body}");
    assert_eq!(body["not_queued_reason"], "not_imported");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("not been imported"),
        "{body}"
    );
    assert!(!state.db.manual_sync_requested(id));
    mark_imported(&state, id);
    assert!(!state.db.manual_sync_requested(id));

    let body: serde_json::Value = client
        .post(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["queued"], true);
    assert!(state.db.manual_sync_requested(id));

    // A second call while the first waits is covered by it.
    let body: serde_json::Value = client
        .post(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["queued"], true);
    assert_eq!(body["retry_after_secs"], serde_json::Value::Null);
    assert_eq!(body["not_queued_reason"], serde_json::Value::Null);
    assert_eq!(body["message"], "Sync triggered");

    // Straight after the requested cycle starts, a new call is not queued
    // and says how long to wait.
    state.db.start_requested_manual_sync(id).unwrap();
    let body: serde_json::Value = client
        .post(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["queued"], false);
    assert!(body["retry_after_secs"].as_i64().unwrap() >= 1, "{body}");
    assert_eq!(body["not_queued_reason"], "too_soon");
    assert_ne!(body["message"], "Sync triggered");
    assert!(!state.db.manual_sync_requested(id));
    state
        .db
        .delete_kv_state(&format!("manual_sync_started_{id}"))
        .unwrap();

    // Paused after an error: the scheduler skips the pair, so the request
    // is not queued and the reply says why.
    state
        .db
        .conn()
        .execute(
            "UPDATE repositories SET sync_status = 'error_paused' WHERE id = ?1",
            [id],
        )
        .unwrap();
    let body: serde_json::Value = client
        .post(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["queued"], false);
    assert_eq!(body["not_queued_reason"], "paused");
    assert!(
        body["message"].as_str().unwrap().contains("paused"),
        "{body}"
    );
    assert!(!state.db.manual_sync_requested(id));
    state
        .db
        .conn()
        .execute(
            "UPDATE repositories SET sync_status = 'idle' WHERE id = ?1",
            [id],
        )
        .unwrap();

    // Sync turned off: the request is acknowledged but not queued.
    let mut off = state.db.get_repository(id).unwrap().unwrap();
    off.enabled = false;
    state.db.update_repository(&off).unwrap();
    let body: serde_json::Value = client
        .post(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["enabled"], false);
    assert_eq!(body["queued"], false);
    assert_eq!(body["not_queued_reason"], "disabled");
    assert_ne!(body["message"], "Sync triggered");
    assert!(!state.db.manual_sync_requested(id));

    // The audit log says which requests were queued and why the others were not.
    let audit: Vec<String> = state
        .db
        .list_audit_log_by_action("sync_trigger", 20)
        .unwrap()
        .into_iter()
        .filter_map(|entry| entry.details)
        .collect();
    let triggered = audit
        .iter()
        .filter(|d| d.starts_with("Manual sync triggered"))
        .count();
    assert_eq!(triggered, 2, "{audit:?}");
    for why in [
        "not been imported",
        "started moments ago",
        "paused after an error",
        "turned off",
    ] {
        assert_eq!(
            audit
                .iter()
                .filter(|d| d.contains("but not queued") && d.contains(why))
                .count(),
            1,
            "{why}: {audit:?}"
        );
    }
    assert_eq!(audit.len(), 6, "{audit:?}");
    // Each entry is tagged with the pair. The single-password session names no user.
    for entry in state
        .db
        .list_audit_log_by_action("sync_trigger", 20)
        .unwrap()
    {
        assert_eq!(entry.repo_id.as_deref(), Some(id), "{entry:?}");
        assert_eq!(entry.author, None, "{entry:?}");
    }

    // Unusable stored settings: refused, and nothing is queued.
    let mut broken = off.clone();
    broken.enabled = true;
    broken.git_branch = "--force".into();
    state.db.update_repository(&broken).unwrap();
    assert_eq!(client.post(&url).send().await.unwrap().status(), 400);
    assert!(!state.db.manual_sync_requested(id));
    server.abort();
}
