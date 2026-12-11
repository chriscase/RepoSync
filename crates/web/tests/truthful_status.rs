//! #116 truthful readonly status projection regressions using the existing local HTTP/SQLite fixture.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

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

async fn status_fixture(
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
        .merge(api::status::routes())
        .merge(api::repos::routes())
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    (addr, state, server, tmp)
}

fn kv_snapshot(state: &AppState) -> Vec<(String, String, String)> {
    state
        .db
        .conn()
        .prepare("SELECT key,value,updated_at FROM kv_state ORDER BY key")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}
async fn status(addr: SocketAddr, id: Option<&str>) -> serde_json::Value {
    let suffix = id.map(|id| format!("?repo_id={id}")).unwrap_or_default();
    let response = authed_client()
        .get(format!("http://{addr}/api/status{suffix}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}
#[tokio::test]
async fn rs116_http_explicit_configuration_health_and_unknown_have_no_write_or_freshness_fallback()
{
    let (addr, state, server, _tmp) =
        status_fixture(&[("a", "error_paused"), ("b", "unexpected-new-state")]).await;
    for (id, health) in [("a", "paused"), ("b", "unknown")] {
        let before = kv_snapshot(&state);
        let value = status(addr, Some(id)).await;
        assert_eq!(value["observation"]["configured"], "enabled");
        assert_eq!(value["observation"]["health"], health);
        assert_eq!(value["observation"]["data_freshness"], "never_recorded");
        assert!(value["observation"]["last_successful_sync_at"].is_null());
        assert_eq!(
            value["observation"]["remote_freshness"],
            "not_verified_by_status"
        );
        assert_eq!(value["observation"]["uptime_available"], false);
        assert_eq!(kv_snapshot(&state), before);
    }
    state.db.update_repo_sync_status("a", "idle").unwrap();
    assert_eq!(
        status(addr, Some("a")).await["observation"]["health"],
        "initializing"
    );
    let mut repo = state.db.get_repository("a").unwrap().unwrap();
    repo.enabled = false;
    state.db.update_repository(&repo).unwrap();
    let value = status(addr, Some("a")).await;
    assert_eq!(value["observation"]["configured"], "disabled");
    assert_eq!(value["observation"]["health"], "disabled");
    server.abort();
}
#[tokio::test]
async fn rs116_http_real_import_lifecycle_cancelled_does_not_release_busy_or_durable_hold() {
    use reposync_core::db::import_operations::ImportOperationState;
    let (addr, state, server, _tmp) = status_fixture(&[("lifecycle", "idle")]).await;
    let op = state
        .db
        .create_import_operation("lifecycle", "legacy-admin", "request-a", "fixture-target")
        .unwrap();
    assert_eq!(
        status(addr, Some("lifecycle")).await["observation"]["health"],
        "running"
    );
    state
        .db
        .start_import_operation("lifecycle", &op.id)
        .unwrap();
    let guard = reposync_core::busy::try_acquire("lifecycle").unwrap();
    assert_eq!(
        status(addr, Some("lifecycle")).await["observation"]["health"],
        "busy"
    );
    state.db.request_import_cancel("lifecycle", &op.id).unwrap();
    let value = status(addr, Some("lifecycle")).await;
    assert_eq!(
        value["observation"]["operations"][0]["state"],
        "cancel_requested"
    );
    state
        .db
        .finish_import_operation(
            "lifecycle",
            &op.id,
            ImportOperationState::Cancelled,
            "User cancelled; collected result not established",
        )
        .unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("lifecycle")).await;
    assert_eq!(value["observation"]["registry_busy"], true);
    assert_eq!(value["observation"]["health"], "held");
    assert_eq!(value["observation"]["operations"][0]["state"], "cancelled");
    assert_eq!(value["observation"]["operations"][0]["held"], true);
    assert_eq!(kv_snapshot(&state), before);
    drop(guard);
    assert_eq!(
        status(addr, Some("lifecycle")).await["observation"]["health"],
        "held"
    );
    server.abort();
}
#[tokio::test]
async fn rs116_http_publication_uncertainty_preserves_operation_ref_and_safe_action() {
    use reposync_core::db::import_operations::ImportOperationState;
    let (addr, state, server, _tmp) = status_fixture(&[("hold", "idle")]).await;
    let op = state
        .db
        .create_import_operation("hold", "legacy-admin", "request-hold", "fixture-target")
        .unwrap();
    state.db.start_import_operation("hold", &op.id).unwrap();
    let sha = "a".repeat(40);
    state
        .db
        .note_import_local("hold", &op.id, 8, &sha, 1, 1)
        .unwrap();
    state
        .db
        .begin_import_publication("hold", &op.id, "refs/heads/main", &sha)
        .unwrap();
    state
        .db
        .finish_import_operation(
            "hold",
            &op.id,
            ImportOperationState::ReconciliationRequired,
            "Publication response lost; outcome uncertain",
        )
        .unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("hold")).await;
    let observation = &value["observation"];
    assert_eq!(observation["health"], "held");
    assert_eq!(observation["operations"][0]["operation_id"], op.id);
    assert_eq!(
        observation["operations"][0]["target_ref"],
        "refs/heads/main"
    );
    assert_eq!(observation["operations"][0]["intended_git_sha"], sha);
    assert!(observation["safe_next_action"]
        .as_str()
        .unwrap()
        .contains("do not prove reconciliation"));
    assert_eq!(kv_snapshot(&state), before);
    server.abort();
}
#[tokio::test]
async fn rs116_http_durable_rewritten_history_evidence_is_read_not_repaired_or_reproven() {
    use reposync_core::history_inspect::{
        history_block_key_for_repo, persist_history_block, HistoryInspectReject,
        REASON_OBSERVED_REMOTE_REWRITE,
    };
    let (addr, state, server, _tmp) = status_fixture(&[("history", "idle")]).await;
    let old = "a".repeat(40);
    let remote = "b".repeat(40);
    let key = history_block_key_for_repo(&state.db, "history").unwrap();
    persist_history_block(
        &state.db,
        &key,
        Some("history"),
        &HistoryInspectReject {
            reason: REASON_OBSERVED_REMOTE_REWRITE.into(),
            detail: "Stored observation: remote rewritten; no automatic repair".into(),
            o: Some(old.clone()),
            r: Some(remote.clone()),
            l: None,
        },
        Some(&old),
    )
    .unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("history")).await;
    assert_eq!(value["observation"]["health"], "held");
    let evidence = value["observation"]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["kind"] == "history")
        .unwrap();
    assert!(evidence["reason"]
        .as_str()
        .unwrap()
        .contains(REASON_OBSERVED_REMOTE_REWRITE));
    assert_eq!(evidence["history_evidence"]["handled_checkpoint"], old);
    assert_eq!(
        evidence["history_evidence"]["fresh_observed_remote_tip"],
        remote
    );
    assert_eq!(kv_snapshot(&state), before);
    server.abort();
}
#[tokio::test]
async fn rs116_http_missing_and_corrupt_evidence_and_failed_metrics_never_return_zero_health() {
    let (addr, state, server, _tmp) = status_fixture(&[("a", "idle")]).await;
    state
        .db
        .set_state("import_operation_v1:active:a", "orphan-operation")
        .unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("a")).await;
    assert_eq!(value["observation"]["health"], "unknown");
    assert_eq!(value["observation"]["evidence_complete"], false);
    assert_eq!(kv_snapshot(&state), before);
    state
        .db
        .set_state(
            "import_operation_v1:document:orphan-operation",
            "{malformed",
        )
        .unwrap();
    assert_eq!(
        status(addr, Some("a")).await["observation"]["health"],
        "unknown"
    );
    let missing = authed_client()
        .get(format!("http://{addr}/api/status?repo_id=missing"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    let body: serde_json::Value = missing.json().await.unwrap();
    assert!(body.get("total_syncs").is_none());
    let no_auth = reqwest::get(format!("http://{addr}/api/status?repo_id=a"))
        .await
        .unwrap();
    assert_eq!(no_auth.status(), 401);
    state
        .db
        .conn()
        .execute_batch("DROP TABLE conflicts")
        .unwrap();
    let failure = authed_client()
        .get(format!("http://{addr}/api/status?repo_id=a"))
        .send()
        .await
        .unwrap();
    assert_eq!(failure.status(), 500);
    assert!(failure
        .json::<serde_json::Value>()
        .await
        .unwrap()
        .get("active_conflicts")
        .is_none());
    server.abort();
}
#[tokio::test]
async fn rs116_http_scoped_checkpoint_missing_copy_does_not_backfill_and_aggregate_keeps_unknown() {
    let (addr, state, server, _tmp) = status_fixture(&[("a", "idle"), ("b", "error_paused")]).await;
    let mut repo = state.db.get_repository("a").unwrap().unwrap();
    repo.last_svn_rev = 9;
    repo.last_git_sha = "a".repeat(40);
    state.db.update_repository(&repo).unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("a")).await;
    assert_eq!(value["observation"]["health"], "unknown");
    assert!(state.db.get_state("last_svn_rev_a").unwrap().is_none());
    assert_eq!(kv_snapshot(&state), before);
    let global = status(addr, None).await;
    assert_eq!(global["observation"]["health"], "unknown");
    assert_eq!(
        global["observation"]["data_freshness"],
        "multiple_scoped_records"
    );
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
async fn rs116_http_restricted_details_do_not_mask_a_dangling_active_pointer_or_leak_intent() {
    let (addr, state, server, _tmp) = status_fixture(&[("private", "idle")]).await;
    let op = state
        .db
        .create_import_operation("private", "actor-owner", "private-request", "fixture")
        .unwrap();
    state.db.start_import_operation("private", &op.id).unwrap();
    let sha = "d".repeat(40);
    state
        .db
        .note_import_local("private", &op.id, 4, &sha, 1, 1)
        .unwrap();
    state
        .db
        .begin_import_publication("private", &op.id, "refs/heads/private-intent", &sha)
        .unwrap();
    actor_session(&state, "readonly-viewer", "user");
    let read = || {
        reqwest::Client::new()
            .get(format!("http://{addr}/api/status?repo_id=private"))
            .bearer_auth("readonly-viewer")
    };
    let before = kv_snapshot(&state);
    let response = read().send().await.unwrap();
    assert_eq!(response.status(), 200);
    let value: serde_json::Value = response.json().await.unwrap();
    assert_eq!(value["observation"]["health"], "running");
    assert_eq!(
        value["observation"]["operations"].as_array().unwrap().len(),
        1
    );
    let projected = &value["observation"]["operations"][0];
    assert_eq!(projected["details_visible"], false);
    assert!(projected["operation_id"].is_null());
    assert!(projected["target_ref"].is_null());
    assert!(projected["intended_git_sha"].is_null());
    assert!(projected["confirmed_svn_revision"].is_null());
    assert_eq!(kv_snapshot(&state), before);
    state
        .db
        .set_state(
            "import_operation_v1:active:private",
            "missing-different-operation",
        )
        .unwrap();
    let before = kv_snapshot(&state);
    let value: serde_json::Value = read().send().await.unwrap().json().await.unwrap();
    assert_eq!(value["observation"]["health"], "unknown");
    assert_eq!(value["observation"]["evidence_complete"], false);
    assert_eq!(kv_snapshot(&state), before);
    server.abort();
}
#[tokio::test]
async fn rs116_http_late_pair_active_and_reconciliation_are_not_hidden_by_idle_registration() {
    use reposync_core::db::late_pair_publish_operations::LatePairPublishState;
    let (addr, state, server, _tmp) = status_fixture(&[("late-parent", "idle")]).await;
    let mut op = state
        .db
        .create_late_pair_publish_operation(
            "late-parent",
            "legacy-admin",
            "late-request",
            "fixture",
            "feature",
            "branches/feature",
            &"a".repeat(40),
            &"b".repeat(40),
            5,
            5,
            "late_pair_publish_v1",
        )
        .unwrap();
    let before = kv_snapshot(&state);
    let running = status(addr, Some("late-parent")).await;
    assert_eq!(running["observation"]["health"], "running");
    assert_eq!(kv_snapshot(&state), before);
    op.state = LatePairPublishState::ReconciliationRequired;
    op.outcome_detail = Some("SVN copy result is uncertain".into());
    let op = state.db.update_late_pair_publish_operation(op).unwrap();
    let before = kv_snapshot(&state);
    let held = status(addr, Some("late-parent")).await;
    assert_eq!(held["observation"]["health"], "held");
    let evidence = held["observation"]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["kind"] == "late_pair")
        .unwrap();
    assert_eq!(evidence["operation_id"], op.id);
    assert_eq!(evidence["state"], "reconciliation_required");
    assert_eq!(kv_snapshot(&state), before);
    server.abort();
}

fn consistent_idle(state: &AppState, id: &str) {
    let mut repo = state.db.get_repository(id).unwrap().unwrap();
    repo.last_svn_rev = 7;
    repo.last_git_sha = "a".repeat(40);
    repo.last_sync_at = Some(chrono::Utc::now().to_rfc3339());
    state.db.update_repository(&repo).unwrap();
    state
        .db
        .set_state(&format!("last_svn_rev_{id}"), "7")
        .unwrap();
}
#[tokio::test]
async fn rs116_review_removal_dangling_valid_and_foreign_evidence_is_readonly_nonhealthy() {
    use reposync_core::db::managed_remove::RemovalAdvance;
    let (addr, state, server, _tmp) = status_fixture(&[("removal-check", "idle")]).await;
    consistent_idle(&state, "removal-check");
    assert_eq!(
        status(addr, Some("removal-check")).await["observation"]["health"],
        "idle"
    );
    for pointer in ["active", "latest"] {
        let key = format!("managed_remove_v1:{pointer}:removal-check");
        state.db.set_state(&key, "missing-doc").unwrap();
        let before = kv_snapshot(&state);
        let value = status(addr, Some("removal-check")).await;
        assert!(matches!(
            value["observation"]["health"].as_str(),
            Some("unknown" | "held")
        ));
        assert_eq!(value["observation"]["evidence_complete"], false);
        assert_eq!(kv_snapshot(&state), before);
        state
            .db
            .conn()
            .execute("DELETE FROM kv_state WHERE key=?1", [&key])
            .unwrap();
    }
    let op = match state
        .db
        .prepare_managed_remove("removal-check", "owner", "remove-request")
        .unwrap()
    {
        RemovalAdvance::Cleanup { operation } | RemovalAdvance::Waiting { operation, .. } => {
            operation
        }
        other => panic!("unexpected {other:?}"),
    };
    let before = kv_snapshot(&state);
    let value = status(addr, Some("removal-check")).await;
    assert_eq!(value["observation"]["health"], "held");
    assert_eq!(value["observation"]["operations"][0]["operation_id"], op.id);
    assert_eq!(kv_snapshot(&state), before);
    let key = format!("managed_remove_v1:document:{}", op.id);
    let mut foreign = serde_json::to_value(op).unwrap();
    foreign["repo_id"] = "foreign".into();
    foreign["outcome_detail"] = "foreign-private-marker".into();
    state.db.set_state(&key, &foreign.to_string()).unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("removal-check")).await;
    assert_eq!(value["observation"]["evidence_complete"], false);
    assert_ne!(value["observation"]["health"], "idle");
    assert!(!value.to_string().contains("foreign-private-marker"));
    assert_eq!(kv_snapshot(&state), before);
    state.db.set_state(&key, "{bad").unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("removal-check")).await;
    assert_eq!(value["observation"]["evidence_complete"], false);
    assert_eq!(kv_snapshot(&state), before);
    server.abort();
}
#[tokio::test]
async fn rs116_review_history_shape_oid_scope_and_transient_records_do_not_become_healthy_or_permanent(
) {
    use reposync_core::history_inspect::{
        history_block_key_for_repo, persist_history_block, HistoryInspectReject,
        REASON_OBSERVED_REMOTE_REWRITE,
    };
    let (addr, state, server, _tmp) =
        status_fixture(&[("history-shape", "idle"), ("history-transient", "idle")]).await;
    consistent_idle(&state, "history-shape");
    consistent_idle(&state, "history-transient");
    assert_eq!(
        status(addr, Some("history-shape")).await["observation"]["health"],
        "idle"
    );
    let key = history_block_key_for_repo(&state.db, "history-shape").unwrap();
    let oid = "a".repeat(40);
    persist_history_block(
        &state.db,
        &key,
        Some("history-shape"),
        &HistoryInspectReject {
            reason: REASON_OBSERVED_REMOTE_REWRITE.into(),
            detail: "genuine stored rewrite refusal".into(),
            o: Some(oid.clone()),
            r: Some("b".repeat(40)),
            l: None,
        },
        Some(&oid),
    )
    .unwrap();
    let good: serde_json::Value =
        serde_json::from_str(&state.db.get_state(&key).unwrap().unwrap()).unwrap();
    let mut wrong_type = good.clone();
    wrong_type["durable"] = "false".into();
    let mut bad_oid = good.clone();
    bad_oid["p_handled"] = "not-an-oid".into();
    let mut foreign = good.clone();
    foreign["repo_id"] = "foreign".into();
    let mut bad_state = good.clone();
    bad_state["state"] = false.into();
    let mut bad_reason = good.clone();
    bad_reason["reason"] = serde_json::json!([]);
    for malformed in [
        serde_json::json!({}),
        serde_json::json!(7),
        serde_json::json!([]),
        wrong_type,
        bad_oid,
        foreign,
        bad_state,
        bad_reason,
    ] {
        state.db.set_state(&key, &malformed.to_string()).unwrap();
        let before = kv_snapshot(&state);
        let value = status(addr, Some("history-shape")).await;
        assert_ne!(value["observation"]["health"], "idle", "{malformed}");
        assert_eq!(
            value["observation"]["evidence_complete"], false,
            "{malformed}"
        );
        let op = value["observation"]["operations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|op| op["kind"] == "history")
            .unwrap();
        assert!(op["operation_id"].is_null());
        assert!(op["history_evidence"].is_null());
        assert_eq!(kv_snapshot(&state), before);
    }
    state.db.set_state(&key, "{bad-json").unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("history-shape")).await;
    assert_eq!(value["observation"]["health"], "held");
    assert_eq!(value["observation"]["evidence_complete"], false);
    assert_eq!(kv_snapshot(&state), before);
    state.db.set_state(&key, &good.to_string()).unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("history-shape")).await;
    assert_eq!(value["observation"]["health"], "held");
    assert_eq!(value["observation"]["evidence_complete"], true);
    assert_eq!(kv_snapshot(&state), before);
    let transient_key = history_block_key_for_repo(&state.db, "history-transient").unwrap();
    persist_history_block(
        &state.db,
        &transient_key,
        Some("history-transient"),
        &HistoryInspectReject {
            reason: "temporary_remote_unavailable".into(),
            detail: "Fresh observation could not complete".into(),
            o: None,
            r: None,
            l: None,
        },
        Some(&oid),
    )
    .unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("history-transient")).await;
    assert_eq!(value["observation"]["health"], "conflict");
    let op = &value["observation"]["operations"][0];
    assert_eq!(op["state"], "transient_refusal");
    assert_eq!(op["held"], false);
    assert_eq!(kv_snapshot(&state), before);
    server.abort();
}
#[tokio::test]
async fn rs116_review_late_pair_and_svn_actual_target_schemas_survive_registration_drift_without_leakage(
) {
    use reposync_core::db::late_pair_publish_operations::LatePairPublishState;
    use reposync_core::db::svn_commit_operations::SvnCommitIntent;
    let (addr, state, server, _tmp) =
        status_fixture(&[("late-target", "idle"), ("svn-target", "idle")]).await;
    let pinned = "a".repeat(40);
    let base = "b".repeat(40);
    let mut late = state
        .db
        .create_late_pair_publish_operation(
            "late-target",
            "actor-target-owner",
            "late-request",
            "fp",
            "recorded-feature",
            "branches/recorded",
            &pinned,
            &base,
            7,
            6,
            "late_pair_publish_v1",
        )
        .unwrap();
    late.state = LatePairPublishState::ReconciliationRequired;
    late.outcome_detail = Some("copy uncertain".into());
    state.db.update_late_pair_publish_operation(late).unwrap();
    state.db.conn().execute("UPDATE repositories SET git_branch='different-current',svn_branch='different-current' WHERE id='late-target'",[]).unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("late-target")).await;
    let op = &value["observation"]["operations"][0];
    assert_eq!(op["target_ref"], "recorded-feature");
    assert_eq!(op["target_evidence"]["pinned_git_tip"], pinned);
    assert_eq!(op["target_evidence"]["baseline_git_sha"], base);
    assert_eq!(op["target_evidence"]["copy_source_svn_revision"], 6);
    assert!(op["confirmed_svn_revision"].is_null());
    assert_eq!(value["observation"]["health"], "held");
    assert_eq!(kv_snapshot(&state), before);
    let source = "c".repeat(40);
    let tree = "d".repeat(40);
    let snapshot = tempfile::tempdir().unwrap();
    std::fs::write(snapshot.path().join("fixture"), b"before").unwrap();
    let pre_write_tree =
        reposync_core::svn_commit::hash_regular_file_tree(snapshot.path()).unwrap();
    std::fs::write(snapshot.path().join("fixture"), b"after").unwrap();
    let intended_tree = reposync_core::svn_commit::hash_regular_file_tree(snapshot.path()).unwrap();
    let svn = state
        .db
        .begin_git_to_svn_commit(SvnCommitIntent {
            repo_id: "svn-target",
            initiator_id: "actor-target-owner",
            request_id: "svn-request",
            target_fingerprint: "fp",
            source_git_sha: &source,
            source_git_parent: None,
            source_git_tree: &tree,
            target_svn_uuid: "fixture-uuid",
            target_svn_path: "https://user:credential-marker@fixture.invalid/private",
            target_svn_root_url: "https://user:credential-marker@fixture.invalid",
            target_svn_branch_path: "branches/recorded@literal",
            pre_write_svn_rev: 9,
            pre_write_svn_tree: &pre_write_tree,
            projection: "{}",
            intended_changed_paths: vec![],
            intended_svn_tree: &intended_tree,
            author: "fixture",
            source_message: "private-message-marker",
        })
        .unwrap();
    state
        .db
        .hold_git_to_svn_reconciliation("svn-target", &svn.id, "write uncertain")
        .unwrap();
    state
        .db
        .conn()
        .execute(
            "UPDATE repositories SET svn_branch='different-current' WHERE id='svn-target'",
            [],
        )
        .unwrap();
    let before = kv_snapshot(&state);
    let value = status(addr, Some("svn-target")).await;
    let op = &value["observation"]["operations"][0];
    assert_eq!(op["target_ref"], "branches/recorded@literal");
    assert_eq!(op["target_evidence"]["source_git_sha"], source);
    assert_eq!(op["target_evidence"]["pre_write_svn_revision"], 9);
    assert!(op["intended_git_sha"].is_null());
    assert!(op["confirmed_svn_revision"].is_null());
    assert!(!value.to_string().contains("credential-marker"));
    assert!(!value.to_string().contains("private-message-marker"));
    assert_eq!(kv_snapshot(&state), before);
    actor_session(&state, "target-owner", "user");
    for id in ["late-target", "svn-target"] {
        let before = kv_snapshot(&state);
        let response = reqwest::Client::new()
            .get(format!("http://{addr}/api/status?repo_id={id}"))
            .bearer_auth("target-owner")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let value: serde_json::Value = response.json().await.unwrap();
        let op = &value["observation"]["operations"][0];
        assert_eq!(op["details_visible"], true);
        assert!(op["target_evidence"].is_object());
        assert!(!value.to_string().contains("credential-marker"));
        assert!(!value.to_string().contains("private-message-marker"));
        assert_eq!(kv_snapshot(&state), before);
    }
    actor_session(&state, "target-viewer", "user");
    for id in ["late-target", "svn-target"] {
        let before = kv_snapshot(&state);
        let response = reqwest::Client::new()
            .get(format!("http://{addr}/api/status?repo_id={id}"))
            .bearer_auth("target-viewer")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let value: serde_json::Value = response.json().await.unwrap();
        let op = &value["observation"]["operations"][0];
        assert!(op["target_evidence"].is_null());
        assert!(op["target_ref"].is_null());
        assert!(op["intended_git_sha"].is_null());
        assert_eq!(kv_snapshot(&state), before);
    }
    server.abort();
}

#[tokio::test]
async fn rs199_sqlite_writer_timestamp_is_complete_and_status_reads_preserve_storage() {
    let (addr, state, server, _tmp) = status_fixture(&[("sqlite-time", "idle")]).await;
    // Exercise the real successful-sync database writer, not a repaired fixture.
    state
        .db
        .update_repo_watermark("sqlite-time", 7, &"a".repeat(40))
        .unwrap();
    let stored = state.db.get_repository("sqlite-time").unwrap().unwrap();
    assert_eq!(stored.last_sync_at.as_ref().unwrap().len(), 19);
    assert_eq!(&stored.last_sync_at.as_ref().unwrap()[10..11], " ");
    let before = kv_snapshot(&state);
    let before_repo = serde_json::to_value(&stored).unwrap();
    for id in [Some("sqlite-time"), None] {
        let result = status(addr, id).await;
        let observation = &result["observation"];
        assert_eq!(observation["evidence_complete"], true);
        assert_eq!(observation["health"], "idle");
        if id.is_some() {
            assert_eq!(observation["data_freshness"], "recorded_success");
            assert!(chrono::DateTime::parse_from_rfc3339(
                observation["last_successful_sync_at"].as_str().unwrap()
            )
            .is_ok());
        }
    }
    assert_eq!(kv_snapshot(&state), before);
    assert_eq!(
        serde_json::to_value(state.db.get_repository("sqlite-time").unwrap().unwrap()).unwrap(),
        before_repo
    );
    server.abort();
}

#[tokio::test]
async fn rs199_timestamp_compatibility_preserves_unknown_and_missing_semantics() {
    let (addr, state, server, _tmp) = status_fixture(&[("time-shapes", "idle")]).await;
    state
        .db
        .update_repo_watermark("time-shapes", 7, &"a".repeat(40))
        .unwrap();
    for (input, valid) in [
        (Some("2024-02-29 12:34:56"), true),
        (Some("2024-02-29T12:34:56Z"), true),
        (Some("2024-02-29T14:34:56+02:00"), true),
        (Some("2024-02-29T07:34:56-05:00"), true),
        (Some("2023-02-29 12:34:56"), false),
        (Some("2024-02-29 24:34:56"), false),
        (Some("2024-02-29 12:34:60"), false),
        (Some("2024-2-29 12:34:56"), false),
        // Preserve the existing RFC3339 parser's accepted space separator.
        (Some("2024-02-29 12:34:56Z"), true),
        (Some("2024-02-29 12:34:56.0"), false),
        (Some(" 2024-02-29 12:34:56"), false),
        (Some("2099-01-01 00:00:00"), false),
        (Some("2099-01-01T00:00:00Z"), false),
        (Some("garbage"), false),
        (None, true),
    ] {
        state
            .db
            .conn()
            .execute(
                "UPDATE repositories SET last_sync_at=?1 WHERE id='time-shapes'",
                [input],
            )
            .unwrap();
        let before = kv_snapshot(&state);
        let before_repo =
            serde_json::to_value(state.db.get_repository("time-shapes").unwrap().unwrap()).unwrap();
        let scoped = status(addr, Some("time-shapes")).await;
        let o = &scoped["observation"];
        assert_eq!(o["evidence_complete"], valid, "{input:?}");
        assert_eq!(
            o["health"],
            if valid { "idle" } else { "unknown" },
            "{input:?}"
        );
        assert_eq!(
            o["data_freshness"],
            if input.is_none() {
                "never_recorded"
            } else if valid {
                "recorded_success"
            } else {
                "unknown"
            }
        );
        if input.is_some() && valid {
            assert_eq!(o["last_successful_sync_at"], "2024-02-29T12:34:56+00:00");
        } else {
            assert!(o["last_successful_sync_at"].is_null());
        }
        let aggregate = status(addr, None).await;
        assert_eq!(
            aggregate["observation"]["evidence_complete"], valid,
            "{input:?}"
        );
        assert_eq!(
            aggregate["observation"]["health"],
            if valid { "idle" } else { "unknown" }
        );
        assert_eq!(kv_snapshot(&state), before);
        assert_eq!(
            serde_json::to_value(state.db.get_repository("time-shapes").unwrap().unwrap()).unwrap(),
            before_repo
        );
    }
    server.abort();
}

#[tokio::test]
async fn rs71_operator_status_reads_named_journals() {
    use reposync_core::db::{
        git_push_operations::GitPushIntent, svn_commit_operations::SvnCommitIntent,
    };

    let (addr, state, server, tmp) = status_fixture(&[
        ("import", "idle"),
        ("git-push", "idle"),
        ("svn-commit", "idle"),
    ])
    .await;
    let token = "rs71-fixture-admin";
    actor_session(&state, token, "admin");
    let actor = format!("actor-{token}");
    let db = &state.db;
    let sha = "a".repeat(40);
    let tree = "b".repeat(40);
    let old = db
        .create_import_operation("import", &actor, "first", "target")
        .unwrap();
    db.start_import_operation("import", &old.id).unwrap();
    db.note_import_local("import", &old.id, 1, &sha, 1, 1)
        .unwrap();
    db.begin_import_publication("import", &old.id, "refs/heads/main", &sha)
        .unwrap();
    db.confirm_import_publication("import", &old.id, &sha)
        .unwrap();
    db.complete_import_operation("import", &old.id, 1, &sha)
        .unwrap();
    let current = db
        .create_import_operation("import", &actor, "second", "target")
        .unwrap();
    let push = db
        .begin_svn_to_git_push(GitPushIntent {
            repo_id: "git-push",
            initiator_id: &actor,
            request_id: "git-push",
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
    db.hold_svn_to_git_reconciliation("git-push", &push.id, "fixture hold")
        .unwrap();
    let commit = db
        .begin_git_to_svn_commit(SvnCommitIntent {
            repo_id: "svn-commit",
            initiator_id: &actor,
            request_id: "svn-commit",
            target_fingerprint: "target",
            source_git_sha: &sha,
            source_git_parent: None,
            source_git_tree: &tree,
            target_svn_uuid: "fixture-uuid",
            target_svn_path: "file:///fixture/svn/trunk",
            target_svn_root_url: "file:///fixture/svn",
            target_svn_branch_path: "trunk",
            pre_write_svn_rev: 1,
            pre_write_svn_tree: &"d".repeat(64),
            projection: "{}",
            intended_changed_paths: vec![],
            intended_svn_tree: &"e".repeat(64),
            author: "fixture",
            source_message: "fixture",
        })
        .unwrap();

    let before = kv_snapshot(&state);
    // Import exposes the latest operation at a repository-wide URL. A stale pin must
    // fail even though its HTTP request succeeds and its original journal still exists.
    for (kind, pin, outcome) in [
        ("import", Some(&old.id), "wrong_operation"),
        ("import", None, "queued"),
        ("import", Some(&current.id), "queued"),
        ("git-push", Some(&push.id), "reconciliation_required"),
        ("svn-commit", Some(&commit.id), "running"),
    ] {
        let expected_id = pin.unwrap_or(&current.id);
        let expected_code = if outcome == "wrong_operation" { 3 } else { 0 };
        let mut cmd = tokio::process::Command::new("python3");
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("REPOSYNC_API_TOKEN", token)
            .current_dir(tmp.path())
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/git_operation_request.py"
            ))
            .args(["status", "--allow-insecure-http", "--timeout", "5"])
            .args(["--base-url", &format!("http://{addr}")])
            .args(["--operation-kind", kind, "--repo-id", kind]);
        if let Some(id) = pin {
            cmd.args(["--operation-id", id]);
        }
        let output = cmd.output().await.unwrap();
        let result: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
                panic!(
                    "invalid {kind} status JSON: {e}, stderr: {}",
                    String::from_utf8_lossy(&output.stderr)
                )
            });
        assert_eq!(output.status.code(), Some(expected_code), "{result}");
        assert_eq!(result["outcome"], outcome);
        assert_eq!(result["operation_id"], expected_id.as_str());
        assert_eq!(result["http_status"], 200);
        assert_eq!(result["ok"], expected_code == 0);
        if expected_code == 0 {
            assert_eq!(result["status"]["operation_id"], expected_id.as_str());
            assert_eq!(result["status"]["lifecycle"], outcome);
        } else {
            assert!(result.get("status").is_none());
        }
    }
    assert_eq!(kv_snapshot(&state), before);
    assert!(!tmp.path().join(".reposync/operation-journal.json").exists());
    server.abort();
}
