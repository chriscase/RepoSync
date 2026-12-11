//! #73: a conflict decision is recorded truthfully over real HTTP and SQLite: who decided,
//! the exact text of a manual edit, and never against a conflict that changed or was
//! already decided. Nothing here writes to SVN or Git, and the replies say so.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use reposync_core::config::{AppConfig, IdentityConfig};
use reposync_core::db::Database;
use reposync_core::git::GitClient;
use reposync_core::identity::IdentityMapper;
use reposync_core::import::ImportProgress;
use reposync_core::models::{Conflict, Session, User};
use reposync_core::svn::SvnClient;
use reposync_core::sync_engine::SyncEngine;
use reposync_web::api;
use reposync_web::AppState;
use serde_json::{json, Value};
use tempfile::TempDir;

const TOKEN: &str = "conflict-decision-session";

async fn fixture() -> (
    SocketAddr,
    Arc<AppState>,
    tokio::task::JoinHandle<()>,
    TempDir,
) {
    fixture_with(false).await
}

/// `apply_decisions` is the service setting `sync.apply_conflict_decisions`.
async fn fixture_with(
    apply_decisions: bool,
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
    config.sync.apply_conflict_decisions = apply_decisions;

    let db_path = tmp.path().join("reposync.db");
    let db = Database::new(&db_path).unwrap();
    db.initialize().unwrap();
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
    let now = chrono::Utc::now();
    state
        .db
        .insert_user(&User {
            id: "user-id-1".into(),
            username: "dana".into(),
            display_name: "Dana".into(),
            email: "dana@example.invalid".into(),
            password_hash: "fixture".into(),
            auth_source: Default::default(),
            role: "user".into(),
            enabled: true,
            created_at: now.to_rfc3339(),
            updated_at: now.to_rfc3339(),
        })
        .unwrap();
    state
        .db
        .insert_session(&Session {
            token: TOKEN.into(),
            user_id: "user-id-1".into(),
            created_at: now.to_rfc3339(),
            expires_at: (now + chrono::Duration::hours(1)).to_rfc3339(),
        })
        .unwrap();

    let app = Router::new()
        .merge(api::conflicts::routes())
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, state, server, tmp)
}

fn client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap()
}

/// Detect (or refresh) the conflict on `shared.txt` for pair `repo-a`.
fn detect(state: &AppState, svn_rev: i64, git_content: &str) -> String {
    let mut conflict = Conflict::new("shared.txt".into());
    conflict.svn_content = Some("svn side\n".into());
    conflict.git_content = Some(git_content.into());
    conflict.base_content = Some("base\n".into());
    conflict.svn_revision = Some(svn_rev);
    conflict.git_hash = Some("a".repeat(40));
    conflict.repo_id = Some("repo-a".into());
    state.db.record_detected_conflict(&conflict).unwrap()
}

async fn read(client: &reqwest::Client, addr: SocketAddr, id: &str) -> Value {
    let response = client
        .get(format!("http://{addr}/api/conflicts/{id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn resolve(
    client: &reqwest::Client,
    addr: SocketAddr,
    id: &str,
    body: Value,
) -> (u16, Value) {
    let response = client
        .post(format!("http://{addr}/api/conflicts/{id}/resolve"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap())
}

fn stored(state: &AppState, id: &str) -> (String, Option<String>, Option<String>, Option<String>) {
    state
        .db
        .conn()
        .query_row(
            "SELECT status, resolution, resolved_by, resolved_content FROM conflicts WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
}

#[tokio::test]
async fn a_manual_edit_is_stored_byte_for_byte_with_the_user_who_decided() {
    let (addr, state, server, _tmp) = fixture().await;
    let client = client();
    let id = detect(&state, 7, "git side\n");
    let before = read(&client, addr, &id).await;
    assert_eq!(before["resolved_content"], Value::Null);
    let version = before["version"].as_str().unwrap().to_string();

    // Line endings, a trailing space, no final newline and non-ASCII text all survive.
    let text = "first\r\nsecond \n\tthird — ünïcode";
    let (status, reply) = resolve(
        &client,
        addr,
        &id,
        json!({"resolution":"custom","merged_content":text,"expected_version":version}),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["applied"], false, "{reply}");
    assert_eq!(reply["content_stored"], true, "{reply}");
    assert_eq!(reply["resolved_by"], "dana", "{reply}");
    assert!(
        reply["message"]
            .as_str()
            .unwrap()
            .contains("did not write the resolution to SVN or Git"),
        "{reply}"
    );

    assert_eq!(
        stored(&state, &id),
        (
            "resolved".into(),
            Some("custom".into()),
            Some("dana".into()),
            Some(text.into())
        )
    );
    let after = read(&client, addr, &id).await;
    assert_eq!(after["resolved_content"], text);
    assert_eq!(after["resolved_by"], "dana");
    server.abort();
}

#[tokio::test]
async fn an_empty_manual_edit_is_stored_as_empty_and_a_missing_one_is_refused() {
    let (addr, state, server, _tmp) = fixture().await;
    let client = client();
    let id = detect(&state, 7, "git side\n");

    let (status, reply) = resolve(&client, addr, &id, json!({"resolution":"custom"})).await;
    assert_eq!(status, 400, "{reply}");
    let (status, reply) = resolve(
        &client,
        addr,
        &id,
        json!({"resolution":"custom","merged_content":null}),
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    // A side's text is the row's own; sending text with it would make the record ambiguous.
    let (status, reply) = resolve(
        &client,
        addr,
        &id,
        json!({"resolution":"accept_svn","merged_content":"other"}),
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert_eq!(stored(&state, &id), ("detected".into(), None, None, None));

    let (status, reply) = resolve(
        &client,
        addr,
        &id,
        json!({"resolution":"custom","merged_content":""}),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["content_stored"], true, "{reply}");
    assert_eq!(stored(&state, &id).3, Some(String::new()));
    assert_eq!(read(&client, addr, &id).await["resolved_content"], "");
    server.abort();
}

#[tokio::test]
async fn a_decision_made_on_an_earlier_read_is_refused_after_the_conflict_changes() {
    let (addr, state, server, _tmp) = fixture().await;
    let client = client();
    let id = detect(&state, 7, "git side\n");
    let version = read(&client, addr, &id).await["version"]
        .as_str()
        .unwrap()
        .to_string();

    // The next cycle sees new text on the Git side at the same revisions' row.
    assert_eq!(detect(&state, 7, "git side, edited again\n"), id);
    let (status, reply) = resolve(
        &client,
        addr,
        &id,
        json!({"resolution":"accept_git","expected_version":version}),
    )
    .await;
    assert_eq!(status, 409, "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("changed after it was read"),
        "{reply}"
    );
    assert_eq!(stored(&state, &id), ("detected".into(), None, None, None));

    // A new SVN revision alone also changes the version.
    let version = read(&client, addr, &id).await["version"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(detect(&state, 8, "git side, edited again\n"), id);
    let (status, _) = resolve(
        &client,
        addr,
        &id,
        json!({"resolution":"accept_git","expected_version":version}),
    )
    .await;
    assert_eq!(status, 409);

    // Decided on the current read, it is recorded, with no text for a side.
    let version = read(&client, addr, &id).await["version"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, reply) = resolve(
        &client,
        addr,
        &id,
        json!({"resolution":"accept_git","expected_version":version}),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["content_stored"], false, "{reply}");
    assert_eq!(
        stored(&state, &id),
        (
            "resolved".into(),
            Some("accept_git".into()),
            Some("dana".into()),
            None
        )
    );
    server.abort();
}

#[tokio::test]
async fn a_recorded_decision_is_not_overwritten_or_reopened() {
    let (addr, state, server, _tmp) = fixture().await;
    let client = client();
    let id = detect(&state, 7, "git side\n");
    let (status, _) = resolve(
        &client,
        addr,
        &id,
        json!({"resolution":"custom","merged_content":"kept\n"}),
    )
    .await;
    assert_eq!(status, 200);
    let recorded = stored(&state, &id);

    let (status, reply) = resolve(&client, addr, &id, json!({"resolution":"accept_svn"})).await;
    assert_eq!(status, 409, "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("already resolved as custom by dana"),
        "{reply}"
    );
    let defer = client
        .post(format!("http://{addr}/api/conflicts/{id}/defer"))
        .send()
        .await
        .unwrap();
    assert_eq!(defer.status(), 409);
    assert_eq!(stored(&state, &id), recorded);

    let (status, _) = resolve(&client, addr, "missing", json!({"resolution":"accept_svn"})).await;
    assert_eq!(status, 404);

    // A dismissed conflict has its decision too. `content` is another name for the text.
    let other = detect(&state, 9, "git side\n");
    assert_ne!(other, id);
    state
        .db
        .conn()
        .execute(
            "UPDATE conflicts SET status='dismissed' WHERE id=?1",
            [&other],
        )
        .unwrap();
    let (status, reply) = resolve(
        &client,
        addr,
        &other,
        json!({"resolution":"custom","content":"late\n"}),
    )
    .await;
    assert_eq!(status, 409, "{reply}");
    assert_eq!(
        stored(&state, &other),
        ("dismissed".into(), None, None, None)
    );
    let third = detect(&state, 10, "git side\n");
    let (status, reply) = resolve(
        &client,
        addr,
        &third,
        json!({"resolution":"custom","content":"by the other name\n"}),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(stored(&state, &third).3, Some("by the other name\n".into()));
    server.abort();
}

#[tokio::test]
async fn deferring_records_who_deferred_and_leaves_the_conflict_open_for_a_decision() {
    let (addr, state, server, _tmp) = fixture().await;
    let client = client();
    let id = detect(&state, 7, "git side\n");
    let defer = client
        .post(format!("http://{addr}/api/conflicts/{id}/defer"))
        .send()
        .await
        .unwrap();
    assert_eq!(defer.status(), 200);
    assert_eq!(
        stored(&state, &id),
        (
            "deferred".into(),
            Some("deferred".into()),
            Some("dana".into()),
            None
        )
    );
    assert_eq!(
        state
            .db
            .count_conflicts_blocking_apply_for_repo("repo-a")
            .unwrap(),
        1
    );
    let (status, reply) = resolve(&client, addr, &id, json!({"resolution":"accept_svn"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        state
            .db
            .count_conflicts_blocking_apply_for_repo("repo-a")
            .unwrap(),
        0
    );
    server.abort();
}

#[tokio::test]
async fn with_applying_off_a_decision_is_a_record_only_and_the_reply_says_so() {
    let (addr, state, server, _tmp) = fixture().await;
    let client = client();
    let id = detect(&state, 7, "git side\n");
    assert_eq!(read(&client, addr, &id).await["apply_available"], false);
    let (status, reply) = resolve(&client, addr, &id, json!({"resolution":"accept_svn"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["apply_requested"], false, "{reply}");
    assert!(state.db.conflict_apply("repo-a", &id).unwrap().is_none());
    let after = read(&client, addr, &id).await;
    assert!(after.get("apply_state").is_none(), "{after}");
    server.abort();
}

#[tokio::test]
async fn with_applying_on_a_decision_is_handed_to_the_engine_with_the_exact_conflict() {
    use reposync_core::db::conflict_apply::ConflictApplyState;
    let (addr, state, server, _tmp) = fixture_with(true).await;
    let client = client();
    let id = detect(&state, 7, "git side\n");
    let before = read(&client, addr, &id).await;
    assert_eq!(before["apply_available"], true, "{before}");
    assert!(before.get("apply_state").is_none(), "{before}");

    let (status, reply) = resolve(
        &client,
        addr,
        &id,
        json!({"resolution":"custom","merged_content":"merged\n","expected_version":before["version"]}),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["applied"], false, "{reply}");
    assert_eq!(reply["apply_requested"], true, "{reply}");
    assert!(
        reply["message"]
            .as_str()
            .unwrap()
            .contains("will write the resolution to SVN and Git when the next sync cycle sees the same conflict"),
        "{reply}"
    );

    let apply = state.db.conflict_apply("repo-a", &id).unwrap().unwrap();
    assert_eq!(apply.state, ConflictApplyState::Requested);
    assert_eq!(
        (
            apply.path.as_str(),
            apply.resolution.as_str(),
            apply.content.as_str()
        ),
        ("shared.txt", "custom", "merged\n")
    );
    assert_eq!(
        (apply.svn_rev, apply.git_sha.as_deref()),
        (Some(7), Some("a".repeat(40).as_str()))
    );
    assert_eq!(
        (
            apply.svn_content.as_str(),
            apply.git_content.as_str(),
            apply.requested_by.as_str()
        ),
        ("svn side\n", "git side\n", "dana")
    );
    assert_eq!(read(&client, addr, &id).await["apply_state"], "requested");

    // A side decision carries that side's text as the content to write.
    let other = detect(&state, 8, "git side two\n");
    let (status, _) = resolve(&client, addr, &other, json!({"resolution":"accept_git"})).await;
    assert_eq!(status, 200);
    assert_eq!(
        state
            .db
            .conflict_apply("repo-a", &other)
            .unwrap()
            .unwrap()
            .content,
        "git side two\n"
    );

    // A deferral asks for nothing.
    let third = detect(&state, 9, "git side three\n");
    let defer = client
        .post(format!("http://{addr}/api/conflicts/{third}/defer"))
        .send()
        .await
        .unwrap();
    assert_eq!(defer.status(), 200);
    assert!(state.db.conflict_apply("repo-a", &third).unwrap().is_none());
    server.abort();
}

#[tokio::test]
async fn a_conflict_the_engine_cannot_apply_stays_a_record_even_with_applying_on() {
    let (addr, state, server, _tmp) = fixture_with(true).await;
    let client = client();
    // No text on the Git side (for example a binary or oversized file).
    let mut conflict = Conflict::new("blob.bin".into());
    conflict.svn_content = Some("svn\n".into());
    conflict.svn_revision = Some(3);
    conflict.git_hash = Some("b".repeat(40));
    conflict.repo_id = Some("repo-a".into());
    let id = state.db.record_detected_conflict(&conflict).unwrap();
    assert_eq!(read(&client, addr, &id).await["apply_available"], false);
    let (status, reply) = resolve(&client, addr, &id, json!({"resolution":"accept_svn"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["apply_requested"], false, "{reply}");
    assert!(
        reply["message"].as_str().unwrap().contains("did not write"),
        "{reply}"
    );
    assert!(state.db.conflict_apply("repo-a", &id).unwrap().is_none());
    server.abort();
}

/// An edit against a delete can be handed to the engine when exactly one side has text.
/// Accepting the side without text is a decision to delete the file.
#[tokio::test]
async fn an_edit_against_a_delete_is_requested_as_a_deletion_or_as_content() {
    let (addr, state, server, _tmp) = fixture_with(true).await;
    let client = client();
    let detect = |path: &str, svn: Option<&str>, git: Option<&str>| {
        let mut conflict = Conflict::new(path.into());
        conflict.conflict_type = "edit_delete".into();
        conflict.svn_content = svn.map(str::to_string);
        conflict.git_content = git.map(str::to_string);
        conflict.svn_revision = Some(3);
        conflict.git_hash = Some("c".repeat(40));
        conflict.repo_id = Some("repo-a".into());
        state.db.record_detected_conflict(&conflict).unwrap()
    };

    // Git deleted the file; accepting Git deletes it.
    let id = detect("gone.txt", Some("svn kept editing\n"), None);
    assert_eq!(read(&client, addr, &id).await["apply_available"], true);
    let (status, reply) = resolve(&client, addr, &id, json!({"resolution":"accept_git"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["apply_requested"], true, "{reply}");
    let apply = state.db.conflict_apply("repo-a", &id).unwrap().unwrap();
    assert!(apply.delete && apply.git_absent && !apply.svn_absent);
    assert_eq!(apply.content, "");
    assert_eq!(apply.decided_content(), None);

    // SVN deleted the file; accepting Git keeps Git's text.
    let id = detect("kept.txt", None, Some("git kept editing\n"));
    let (_, reply) = resolve(&client, addr, &id, json!({"resolution":"accept_git"})).await;
    assert_eq!(reply["apply_requested"], true, "{reply}");
    let apply = state.db.conflict_apply("repo-a", &id).unwrap().unwrap();
    assert!(!apply.delete && apply.svn_absent && !apply.git_absent);
    assert_eq!(apply.decided_content(), Some("git kept editing\n"));

    // No text on either side, or on both: not something the engine can prove, so it
    // stays a record.
    for (path, svn, git) in [
        ("neither.txt", None, None),
        ("both.txt", Some("svn\n"), Some("git\n")),
    ] {
        let id = detect(path, svn, git);
        assert_eq!(
            read(&client, addr, &id).await["apply_available"],
            false,
            "{path}"
        );
        let (_, reply) = resolve(&client, addr, &id, json!({"resolution":"accept_svn"})).await;
        assert_eq!(reply["apply_requested"], false, "{path}: {reply}");
        assert!(state.db.conflict_apply("repo-a", &id).unwrap().is_none());
    }
    server.abort();
}
