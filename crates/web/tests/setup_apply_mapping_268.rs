//! #268 follow-up: what `POST /api/setup/apply` may write for identity
//! mappings. It writes only the configured mapping file (or the default file
//! beside the configuration), in the format the identity mapper reads, and a
//! requested path never chooses where it writes; naming another file only
//! produces a warning.
use axum::Router;
use reposync_core::{
    config::{AppConfig, IdentityConfig},
    db::Database,
    git::GitClient,
    identity::{mapping_file::MappingFile, IdentityMapper},
    import::ImportProgress,
    svn::SvnClient,
    sync_engine::SyncEngine,
};
use reposync_web::{api, AppState};
use serde_json::{json, Value};
use std::{collections::HashMap, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

const TOKEN: &str = "legacy-admin";

struct Fixture {
    addr: SocketAddr,
    state: Arc<AppState>,
    server: tokio::task::JoinHandle<()>,
    tmp: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn fixture(mapping_file: Option<&str>) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let git_repo_path = tmp.path().join("git-repo");
    git2::Repository::init(&git_repo_path).unwrap();
    let toml_str = format!(
        "[daemon]\ndata_dir = \"{}\"\n[svn]\nurl = \"https://svn.test.invalid/repo\"\nusername = \"u\"\npassword_env = \"\"\n[github]\nrepo = \"test/repo\"\ntoken_env = \"\"\n",
        tmp.path().display().to_string().replace('\\', "/")
    );
    let mut config: AppConfig = toml::from_str(&toml_str).unwrap();
    config.web.admin_password = Some("test-admin-pass".into());
    config.identity.mapping_file = mapping_file.map(|name| tmp.path().join(name));

    let db = Database::in_memory().unwrap();
    db.initialize().unwrap();
    let engine_db = Database::in_memory().unwrap();
    engine_db.initialize().unwrap();
    let engine = Arc::new(SyncEngine::new(
        config.clone(),
        engine_db,
        SvnClient::new("https://svn.test.invalid/repo", "u", ""),
        GitClient::new(&git_repo_path).unwrap(),
        Arc::new(IdentityMapper::new(&IdentityConfig::default()).unwrap()),
    ));
    let (sync_tx, _rx) = tokio::sync::mpsc::channel(1);
    let (ws_tx, _) = tokio::sync::broadcast::channel(16);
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
        TOKEN.to_string(),
        chrono::Utc::now() + chrono::Duration::hours(1),
    );
    let app = Router::new()
        .merge(api::setup::routes())
        .merge(api::repos::routes())
        .merge(api::config::routes())
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .ok();
    });
    Fixture {
        addr,
        state,
        server,
        tmp,
    }
}

fn apply_body(mapping_file: Option<&str>, mappings: Value) -> Value {
    let mut body = json!({
        "svn_url": "file:///fixture", "svn_username": "", "git_api_url": "", "git_repo": "fixture/repo",
        "web_admin_password": "new-admin-pass",
        "identity_mappings": mappings,
    });
    if let Some(path) = mapping_file {
        body["identity_mapping_file"] = json!(path);
    }
    body
}

async fn apply(f: &Fixture, body: Value) -> (u16, Value) {
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .post(format!("http://{}/api/setup/apply", f.addr))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

fn hostile() -> Value {
    json!([
        {"svn_username": "jdoe", "name": "John \"JD\" Doe\n[web]\nlisten = \"0.0.0.0:1\"", "email": "jdoe@example.invalid"},
        {"svn_username": "evil\"]\n[x", "name": "E", "email": "e@example.invalid"},
        {"svn_username": "  ", "name": "blank", "email": "blank@example.invalid"},
    ])
}

#[tokio::test]
async fn default_target_is_written_in_the_mapper_format_without_injection() {
    let f = fixture(None).await;
    let (status, json) = apply(&f, apply_body(None, hostile())).await;
    assert_eq!(status, 200, "{json}");
    let warnings = json["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{json}");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("take effect only once"),
        "the default file is not read until configured: {json}"
    );

    let written = f.tmp.path().join("identity-mappings.toml");
    let authors = MappingFile::load(&written).unwrap();
    assert_eq!(authors.len(), 2, "blank usernames are skipped: {authors:?}");
    assert_eq!(
        authors["jdoe"].name,
        "John \"JD\" Doe\n[web]\nlisten = \"0.0.0.0:1\""
    );
    assert_eq!(authors["evil\"]\n[x"].email, "e@example.invalid");
    // Nothing escaped into a top-level table.
    let raw: toml::Value = toml::from_str(&std::fs::read_to_string(&written).unwrap()).unwrap();
    let keys: Vec<_> = raw.as_table().unwrap().keys().cloned().collect();
    assert_eq!(keys, vec!["authors".to_string()]);
}

#[tokio::test]
async fn configured_mapping_file_is_the_one_the_mapper_reads() {
    let f = fixture(Some("authors.toml")).await;
    let configured = f.tmp.path().join("authors.toml");
    // The same file spelled through a symlinked directory is the same file.
    let link = f.tmp.path().join("link");
    std::os::unix::fs::symlink(f.tmp.path(), &link).unwrap();
    let via_link = link.join("authors.toml");
    for requested in [
        None,
        Some(configured.to_str().unwrap()),
        Some("authors.toml"),
        Some("sub/../authors.toml"),
        Some(via_link.to_str().unwrap()),
    ] {
        std::fs::create_dir_all(f.tmp.path().join("sub")).unwrap();
        let (status, json) = apply(&f, apply_body(requested, hostile())).await;
        assert_eq!(status, 200, "{requested:?}: {json}");
        assert_eq!(json["warnings"], json!([]), "{requested:?}: {json}");
    }
    let mapper = IdentityMapper::new(&f.state.config.identity).unwrap();
    let identity = mapper.svn_to_git("jdoe").unwrap();
    assert_eq!(identity.email, "jdoe@example.invalid");
    assert!(!f.tmp.path().join("identity-mappings.toml").exists());
}

#[tokio::test]
async fn other_paths_are_never_written_and_are_reported() {
    let f = fixture(Some("authors.toml")).await;
    let configured = f.tmp.path().join("authors.toml");
    let outside = f.tmp.path().join("elsewhere.toml");
    std::fs::create_dir(f.tmp.path().join("sub")).unwrap();
    let candidates: Vec<PathBuf> = vec![
        outside.clone(),
        PathBuf::from("../authors.toml"),
        PathBuf::from("sub/../../authors.toml"),
        PathBuf::from("config.toml"),
        PathBuf::from("/etc/reposync/authors.toml"),
    ];
    for requested in &candidates {
        std::fs::remove_file(&configured).ok();
        let (status, json) =
            apply(&f, apply_body(Some(requested.to_str().unwrap()), hostile())).await;
        assert_eq!(status, 200, "{}: {json}", requested.display());
        let warnings = json["warnings"].as_array().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.as_str().unwrap().contains("was not used")),
            "{}: {json}",
            requested.display()
        );
        // Only the configured file was written.
        assert!(MappingFile::load(&configured).unwrap().contains_key("jdoe"));
    }
    assert!(!outside.exists());
    assert!(!f.tmp.path().join("config.toml").exists());
    assert!(!f.tmp.path().parent().unwrap().join("authors.toml").exists());
    assert!(!f.tmp.path().join("identity-mappings.toml").exists());

    // Naming a path without sending mappings warns nothing and writes nothing.
    std::fs::remove_file(&configured).unwrap();
    let (status, json) = apply(&f, apply_body(Some("elsewhere.toml"), json!([]))).await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(json["warnings"], json!([]), "{json}");
    assert!(!configured.exists());
}

#[tokio::test]
async fn existing_entries_in_the_configured_file_are_kept() {
    let f = fixture(Some("authors.toml")).await;
    let configured = f.tmp.path().join("authors.toml");
    std::fs::write(
        &configured,
        "[authors]\nkeep = { name = \"Kept\", email = \"keep@example.invalid\" }\njdoe = { name = \"Old\", email = \"old@example.invalid\" }\n",
    )
    .unwrap();

    let (status, json) = apply(&f, apply_body(None, hostile())).await;
    assert_eq!(status, 200, "{json}");
    let authors = MappingFile::load(&configured).unwrap();
    assert_eq!(authors.len(), 3, "{authors:?}");
    assert_eq!(authors["keep"].email, "keep@example.invalid");
    assert_eq!(
        authors["jdoe"].email, "jdoe@example.invalid",
        "the wizard's entry wins"
    );

    // Rows with only blank usernames leave the file exactly as it was.
    let before = std::fs::read(&configured).unwrap();
    let blank = json!([{"svn_username": " ", "name": "x", "email": "x@example.invalid"}]);
    let (status, json) = apply(&f, apply_body(None, blank)).await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(std::fs::read(&configured).unwrap(), before);
}

#[tokio::test]
async fn an_unreadable_existing_file_is_left_unchanged() {
    let f = fixture(Some("authors.toml")).await;
    let configured = f.tmp.path().join("authors.toml");
    std::fs::write(&configured, "this is not toml = = =").unwrap();

    let (status, json) = apply(&f, apply_body(None, hostile())).await;
    assert_eq!(status, 200, "{json}");
    let warnings = json["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("could not be read")),
        "{json}"
    );
    assert_eq!(
        std::fs::read_to_string(&configured).unwrap(),
        "this is not toml = = ="
    );
}

/// #268: settings the wizard collects but apply does not store are named
/// when they differ from the running configuration, never silently dropped.
#[tokio::test]
async fn settings_apply_cannot_store_are_reported_only_when_changed() {
    let f = fixture(None).await;
    let cfg = &f.state.config;

    // The values the wizard pre-fills from the running configuration.
    let mut same = apply_body(None, json!([]));
    same["web_listen"] = json!(cfg.web.listen);
    same["daemon_data_dir"] = json!(cfg.daemon.data_dir.display().to_string());
    same["daemon_log_level"] = json!(cfg.daemon.log_level);
    same["sync_tags"] = json!(cfg.sync.sync_tags);
    same["identity_email_domain"] = json!("");
    let (status, json) = apply(&f, same).await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(json["warnings"], json!([]), "{json}");

    let mut changed = apply_body(None, json!([]));
    changed["web_listen"] = json!("127.0.0.1:9999");
    changed["daemon_data_dir"] = json!("/srv/elsewhere");
    changed["sync_tags"] = json!(!cfg.sync.sync_tags);
    changed["ignore_patterns"] = json!(["*.tmp"]);
    changed["daemon_log_level"] = json!(cfg.daemon.log_level);
    let (status, json) = apply(&f, changed).await;
    assert_eq!(status, 200, "{json}");
    let warnings = json["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{json}");
    let w = warnings[0].as_str().unwrap();
    assert!(w.contains("not applied"), "{w}");
    for name in [
        "web_listen",
        "daemon_data_dir",
        "sync_tags",
        "ignore_patterns",
    ] {
        assert!(w.contains(name), "{name} missing: {w}");
    }
    assert!(!w.contains("daemon_log_level"), "{w}");
}

/// What the wizard reads back from `GET /api/setup/config` and sends
/// unchanged produces no "not applied" warning.
#[tokio::test]
async fn an_unchanged_wizard_round_trip_reports_nothing() {
    let f = fixture(None).await;
    let cfg: Value = reqwest::Client::new()
        .get(format!("http://{}/api/setup/config", f.addr))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut body = apply_body(None, json!([]));
    for (to, from) in [
        ("svn_branches_path", "svn_branches_path"),
        ("svn_tags_path", "svn_tags_path"),
        ("svn_password_env", "svn_password_env"),
        ("git_token_env", "git_token_env"),
        ("web_admin_password_env", "admin_password_env"),
        ("web_listen", "listen"),
        ("daemon_log_level", "log_level"),
        ("daemon_data_dir", "data_dir"),
        ("sync_tags", "sync_tags"),
        ("lfs_patterns", "lfs_patterns"),
        ("ignore_patterns", "ignore_patterns"),
        ("identity_email_domain", "email_domain"),
    ] {
        assert!(!cfg[from].is_null(), "{from} missing from {cfg}");
        body[to] = cfg[from].clone();
    }
    body["max_file_size"] = cfg["max_file_size"].clone();
    let (status, json) = apply(&f, body).await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(json["warnings"], json!([]), "{json}");
}

/// Clearing a setting is a change too, and the wizard's own encodings
/// (trimmed values, comma-split lists, an absent env name as "") are not.
#[tokio::test]
async fn cleared_values_are_reported_and_encodings_are_not() {
    let f = fixture(None).await;
    let mut body = apply_body(None, json!([]));
    body["svn_tags_path"] = json!("");
    body["web_admin_password_env"] = json!("");
    body["svn_branches_path"] = json!(format!(" {} ", f.state.config.svn.branches_path));
    body["max_file_size"] = json!(f.state.config.sync.max_file_size);
    body["lfs_patterns"] = json!([]);
    let (status, json) = apply(&f, body).await;
    assert_eq!(status, 200, "{json}");
    let w = json["warnings"][0].as_str().unwrap_or_default().to_string();
    assert!(w.contains("svn_tags_path"), "{json}");
    for name in [
        "web_admin_password_env",
        "svn_branches_path",
        "max_file_size",
        "lfs_patterns",
    ] {
        assert!(!w.contains(name), "{name}: {json}");
    }
    assert_eq!(json["warnings"].as_array().unwrap().len(), 1, "{json}");
}

/// The wizard sends the LFS threshold in bytes; the pair stores whole MB,
/// which the scheduler multiplies by 1 MiB. Storing bytes there made a
/// 5 MB threshold 5 TB, so LFS never applied.
#[tokio::test]
async fn lfs_threshold_is_stored_on_the_pair_in_megabytes() {
    let f = fixture(None).await;
    for (bytes, mb) in [
        (5 * 1024 * 1024, 5),
        (5 * 1024 * 1024 + 1, 6),
        (1, 1),
        (0, 0),
    ] {
        let mut body = apply_body(None, json!([]));
        body["lfs_threshold"] = json!(bytes);
        let (status, json) = apply(&f, body).await;
        assert_eq!(status, 200, "{json}");
        let repos = f.state.db.list_repositories().unwrap();
        assert_eq!(repos.len(), 1, "{repos:?}");
        assert_eq!(repos[0].lfs_threshold_mb, mb, "{bytes} bytes");
    }
}

/// The wizard's Git branch becomes the pair's branch. A name Git refuses is
/// refused before anything is written, including mappings and secrets.
#[tokio::test]
async fn an_invalid_git_branch_is_refused_before_anything_is_written() {
    let f = fixture(None).await;
    for branch in ["", "main ", "refs/heads/main", "-x", "a..b"] {
        let mut body = apply_body(None, hostile());
        body["git_default_branch"] = json!(branch);
        let (status, json) = apply(&f, body).await;
        assert_eq!(status, 400, "{branch:?}: {json}");
        assert!(
            json.to_string().contains("Git branch"),
            "{branch:?}: {json}"
        );
    }
    assert!(f.state.db.list_repositories().unwrap().is_empty());
    assert!(!f.tmp.path().join("identity-mappings.toml").exists());
    assert!(f
        .state
        .db
        .get_state("secret_admin_password_hash")
        .unwrap()
        .is_none());

    let mut body = apply_body(None, json!([]));
    body["git_default_branch"] = json!("release/2.x");
    let (status, json) = apply(&f, body).await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(
        f.state.db.list_repositories().unwrap()[0].git_branch,
        "release/2.x"
    );
}

/// The wizard's SVN and Git API addresses become the pair's. One that cannot
/// be used is refused before anything is written, and is not echoed back.
#[tokio::test]
async fn an_unusable_svn_or_git_api_address_is_refused_before_anything_is_written() {
    let f = fixture(None).await;
    let good_svn = "https://svn.example.test/repo";
    let good_api = "https://git.example.test/api/v3";
    let cases: &[(&str, Option<&str>, &str, &str)] = &[
        ("svn.example.test/repo", None, good_api, "SVN URL"),
        ("ftp://svn.example.test/repo", None, good_api, "SVN URL"),
        (
            "https://u:hunter2@svn.example.test/repo",
            None,
            good_api,
            "SVN URL",
        ),
        (
            "https://svn.example.test/repo?x=1",
            None,
            good_api,
            "SVN URL",
        ),
        ("https://svn.example.test/a/../b", None, good_api, "SVN URL"),
        (" https://svn.example.test/repo", None, good_api, "SVN URL"),
        (good_svn, Some("trunk/../other"), good_api, "SVN URL"),
        (good_svn, Some("a//b"), good_api, "SVN URL"),
        (good_svn, None, "git.example.test/api", "Git API URL"),
        (good_svn, None, "ssh://git.example.test/api", "Git API URL"),
        (
            good_svn,
            None,
            "https://u:hunter2@git.example.test/api",
            "Git API URL",
        ),
        (
            good_svn,
            None,
            "https://git.example.test/api?token=hunter2",
            "Git API URL",
        ),
        (
            good_svn,
            None,
            "https://git.example.test/api ",
            "Git API URL",
        ),
    ];
    for (svn, trunk, api, names) in cases {
        let mut body = apply_body(None, hostile());
        body["svn_url"] = json!(svn);
        body["git_api_url"] = json!(api);
        if let Some(trunk) = trunk {
            body["svn_trunk_path"] = json!(trunk);
        }
        let (status, json) = apply(&f, body).await;
        let text = json.to_string();
        assert_eq!(status, 400, "{svn:?} {trunk:?} {api:?}: {text}");
        assert!(text.contains(names), "{svn:?} {trunk:?} {api:?}: {text}");
        assert!(!text.contains("hunter2"), "{text}");
    }
    for name in ["org/repo ", " org/repo", "org/my repo", "org/repo\t"] {
        let mut body = apply_body(None, hostile());
        body["git_repo"] = json!(name);
        let (status, json) = apply(&f, body).await;
        let text = json.to_string();
        assert_eq!(status, 400, "{name:?}: {text}");
        assert!(text.contains("Git repository name"), "{name:?}: {text}");
    }
    assert!(f.state.db.list_repositories().unwrap().is_empty());
    assert!(!f.tmp.path().join("identity-mappings.toml").exists());
    assert!(f
        .state
        .db
        .get_state("secret_admin_password_hash")
        .unwrap()
        .is_none());

    let mut body = apply_body(None, json!([]));
    body["svn_url"] = json!(good_svn);
    body["svn_trunk_path"] = json!("/branches/release 2");
    body["git_api_url"] = json!(good_api);
    let (status, json) = apply(&f, body).await;
    assert_eq!(status, 200, "{json}");
    let repos = f.state.db.list_repositories().unwrap();
    assert_eq!(repos[0].svn_url, good_svn);
    assert_eq!(repos[0].svn_branch, "/branches/release 2");
    assert_eq!(repos[0].git_api_url, good_api);
    assert_eq!(repos[0].sync_configuration_problem(), None);

    // Other address forms the engine accepts are still accepted.
    for (svn, api) in [
        (
            "svn+ssh://deploy@svn.example.test/repo/",
            "http://10.0.0.5:3000/api/v1/",
        ),
        ("file:///srv/svn/repo", "https://api.github.com"),
        ("svn://svn.example.test/repo", ""),
    ] {
        let mut body = apply_body(None, json!([]));
        body["svn_url"] = json!(svn);
        body["git_api_url"] = json!(api);
        let (status, json) = apply(&f, body).await;
        assert_eq!(status, 200, "{svn:?} {api:?}: {json}");
        let repos = f.state.db.list_repositories().unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].svn_url, svn);
        assert_eq!(repos[0].git_api_url, api);
    }
}

async fn setup_config(f: &Fixture) -> Value {
    reqwest::Client::new()
        .get(format!("http://{}/api/setup/config", f.addr))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Apply stores sync mode, auto-merge, poll interval and the LFS threshold on
/// the repository row, not in the file. Reopening the wizard must show those
/// saved values, so applying the form again unchanged keeps them instead of
/// reverting them to the file's. The SVN and Git target still come from the
/// file, which setup import requires the pair to match.
#[tokio::test]
async fn the_wizard_reopens_with_the_pair_settings_it_saved() {
    let f = fixture(None).await;
    let before = setup_config(&f).await;
    assert_eq!(before["sync_mode"], "direct", "{before}");
    assert_eq!(before["lfs_threshold"], 0, "{before}");

    let mut body = apply_body(None, json!([]));
    for (key, value) in [
        ("git_repo", json!("saved/repo")),
        ("sync_mode", json!("pr")),
        ("sync_auto_merge", json!(false)),
        ("daemon_poll_interval", json!(120)),
        ("lfs_threshold", json!(5 * 1024 * 1024)),
    ] {
        body[key] = value;
    }
    let (status, json) = apply(&f, body).await;
    assert_eq!(status, 200, "{json}");

    let cfg = setup_config(&f).await;
    for (key, expected) in [
        ("sync_mode", json!("pr")),
        ("auto_merge", json!(false)),
        ("poll_interval", json!(120)),
        ("lfs_threshold", json!(5 * 1024 * 1024)),
        // The target is still the file's.
        ("git_repo", json!("test/repo")),
        ("git_branch", json!("main")),
    ] {
        assert_eq!(cfg[key], expected, "{key}: {cfg}");
    }

    // Sending the reopened form back unchanged keeps the saved settings.
    let mut again = apply_body(None, json!([]));
    for (to, from) in [
        ("sync_mode", "sync_mode"),
        ("sync_auto_merge", "auto_merge"),
        ("daemon_poll_interval", "poll_interval"),
        ("lfs_threshold", "lfs_threshold"),
    ] {
        again[to] = cfg[from].clone();
    }
    let (status, json) = apply(&f, again).await;
    assert_eq!(status, 200, "{json}");
    let after = f.state.db.list_repositories().unwrap();
    assert_eq!(after.len(), 1, "{after:?}");
    let pair = &after[0];
    assert_eq!(
        (
            pair.sync_mode.as_str(),
            pair.auto_merge,
            pair.poll_interval_secs,
            pair.lfs_threshold_mb
        ),
        ("pr", false, 120, 5)
    );

    // A threshold too large to convert does not overflow the response.
    let mut huge = pair.clone();
    huge.lfs_threshold_mb = i64::MAX;
    f.state.db.update_repository(&huge).unwrap();
    assert_eq!(setup_config(&f).await["lfs_threshold"], json!(u64::MAX));
}

// The wizard edits the earliest root pair, not whichever pair sorts first by
// name: a later root pair or a child branch pair must not take its place.
#[tokio::test]
async fn the_wizard_keeps_editing_the_pair_it_created() {
    let f = fixture(None).await;
    let mut body = apply_body(None, json!([]));
    body["sync_mode"] = json!("pr");
    let (status, json) = apply(&f, body).await;
    assert_eq!(status, 200, "{json}");
    let created = f.state.db.list_repositories().unwrap().remove(0);

    let mut later = created.clone();
    later.id = "later-root".into();
    later.name = "aaa-later-root".into();
    later.svn_branch = "branches/later".into();
    later.sync_mode = "direct".into();
    f.state.db.insert_repository(&later).unwrap();
    let mut child = created.clone();
    child.id = "child".into();
    child.name = "aaa-child".into();
    child.svn_branch = "branches/child".into();
    child.sync_mode = "direct".into();
    child.parent_id = Some(created.id.clone());
    f.state.db.insert_repository(&child).unwrap();
    assert_ne!(
        f.state.db.list_repositories().unwrap()[0].id,
        created.id,
        "another pair sorts first by name"
    );

    assert_eq!(setup_config(&f).await["sync_mode"], "pr");
    let mut again = apply_body(None, json!([]));
    again["sync_mode"] = json!("direct");
    again["daemon_poll_interval"] = json!(90);
    let (status, json) = apply(&f, again).await;
    assert_eq!(status, 200, "{json}");

    let get = |id: &str| f.state.db.get_repository(id).unwrap().unwrap();
    assert_eq!(get(&created.id).poll_interval_secs, 90);
    for untouched in [&later, &child] {
        let row = get(&untouched.id);
        assert_eq!(
            (row.sync_mode.as_str(), row.poll_interval_secs),
            (untouched.sync_mode.as_str(), untouched.poll_interval_secs),
            "{}",
            untouched.name
        );
    }
    assert_eq!(f.state.db.list_repositories().unwrap().len(), 3);
}

// Apply copies an edited target onto the pair but not into the configuration
// file, so the pair stops matching it. The wizard must keep editing that pair
// rather than move to an older one.
#[tokio::test]
async fn an_edited_target_keeps_the_wizard_on_the_same_pair() {
    let f = fixture(None).await;
    let (status, json) = apply(&f, apply_body(None, json!([]))).await;
    assert_eq!(status, 200, "{json}");
    // Rebuild the rows: an older root pair the configuration does not name,
    // then a pair registered later that the configuration does name.
    let template = f.state.db.list_repositories().unwrap().remove(0);
    f.state
        .db
        .set_state("setup_wizard_repository_id", "")
        .unwrap();
    let mut older = template.clone();
    older.id = "older-root".into();
    older.name = "zzz-older-root".into();
    older.git_repo = "elsewhere/repo".into();
    older.svn_url = "https://svn.test.invalid/elsewhere".into();
    let cfg = &f.state.config;
    let mut named = template.clone();
    named.id = "named-root".into();
    named.name = "named-root".into();
    named.svn_url = cfg.svn.url.clone();
    named.svn_branch = cfg.svn.trunk_path.clone();
    named.git_repo = cfg.github.repo.clone();
    named.git_branch = cfg.github.default_branch.clone();
    named.git_api_url = cfg.github.api_url.clone();
    f.state.db.delete_repository(&template.id).unwrap();
    f.state.db.insert_repository(&older).unwrap();
    f.state.db.insert_repository(&named).unwrap();

    // The configuration names `named`, so the wizard edits it, and the edit
    // moves it to a target the configuration does not name.
    let mut edit = apply_body(None, json!([]));
    edit["git_repo"] = json!("edited/repo");
    edit["sync_mode"] = json!("pr");
    let (status, json) = apply(&f, edit).await;
    assert_eq!(status, 200, "{json}");
    let get = |id: &str| f.state.db.get_repository(id).unwrap().unwrap();
    assert_eq!(get(&named.id).git_repo, "edited/repo");
    assert_eq!(get(&older.id).git_repo, "elsewhere/repo");

    // Reopening and saving again still edits the same pair.
    assert_eq!(setup_config(&f).await["sync_mode"], "pr");
    let mut again = apply_body(None, json!([]));
    again["git_repo"] = json!("edited/repo");
    again["daemon_poll_interval"] = json!(75);
    let (status, json) = apply(&f, again).await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(get(&named.id).poll_interval_secs, 75);
    let untouched = get(&older.id);
    assert_eq!(untouched.git_repo, "elsewhere/repo");
    assert_eq!(untouched.poll_interval_secs, older.poll_interval_secs);
    assert_eq!(f.state.db.list_repositories().unwrap().len(), 2);
}

#[tokio::test]
async fn an_out_of_range_lfs_threshold_is_refused_before_anything_is_written() {
    let f = fixture(None).await;
    let max_bytes = (reposync_core::models::MAX_LFS_THRESHOLD_MB as u64) * 1024 * 1024;
    let mut body = apply_body(None, json!([]));
    body["lfs_threshold"] = json!(max_bytes + 1);
    let (status, json) = apply(&f, body).await;
    assert_eq!(status, 400, "{json}");
    assert!(f.state.db.list_repositories().unwrap().is_empty());

    let mut body = apply_body(None, json!([]));
    body["lfs_threshold"] = json!(max_bytes);
    let (status, json) = apply(&f, body).await;
    assert_eq!(status, 200, "{json}");
    let pair = f.state.db.list_repositories().unwrap().remove(0);
    assert_eq!(
        pair.lfs_threshold_mb,
        reposync_core::models::MAX_LFS_THRESHOLD_MB
    );
}

async fn settings_call(f: &Fixture, method: reqwest::Method, body: Option<Value>) -> (u16, Value) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut req = client
        .request(method, format!("http://{}/api/config/identity", f.addr))
        .bearer_auth(TOKEN);
    if let Some(body) = body {
        req = req.json(&body);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

// Settings > Identity mappings edits the file the identity mapper reads, and
// a running mapper picks the change up without a restart.
#[tokio::test]
async fn settings_identity_mappings_edit_the_file_the_mapper_reads() {
    let f = fixture(Some("authors.toml")).await;
    let path = f.tmp.path().join("authors.toml");
    let mapper = IdentityMapper::new(&f.state.config.identity).unwrap();
    assert!(mapper.svn_to_git("jdoe").is_err(), "no mapping yet");

    // Entries already in the file are listed.
    let mut existing = HashMap::new();
    existing.insert(
        "ops".to_string(),
        reposync_core::identity::mapping_file::AuthorEntry {
            name: "Ops".into(),
            email: "ops@example.invalid".into(),
        },
    );
    MappingFile::save(&path, &existing).unwrap();
    let (status, listed) = settings_call(&f, reqwest::Method::GET, None).await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(
        listed,
        json!([{"svn_username":"ops","name":"Ops","email":"ops@example.invalid"}])
    );

    // Saving the list writes the file; the GitHub login is kept beside it.
    let list = json!([
        {"svn_username":"jdoe","name":"John Doe","email":"jdoe@example.invalid","github":"jdoe-gh"},
        {"svn_username":"ops","name":"Ops","email":"ops@example.invalid"},
    ]);
    let (status, json) =
        settings_call(&f, reqwest::Method::PUT, Some(json!({"mappings": list}))).await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(json["warnings"], json!([]));
    let file = MappingFile::load(&path).unwrap();
    assert_eq!(file["jdoe"].email, "jdoe@example.invalid");
    assert_eq!(file.len(), 2);
    assert_eq!(mapper.svn_to_git("jdoe").unwrap().name, "John Doe");
    let (_, listed) = settings_call(&f, reqwest::Method::GET, None).await;
    assert_eq!(listed, list);

    // Removing an entry removes it from the file.
    let (status, _) = settings_call(
        &f,
        reqwest::Method::PUT,
        Some(json!({"mappings": [list[1].clone()]})),
    )
    .await;
    assert_eq!(status, 200);
    assert!(!MappingFile::load(&path).unwrap().contains_key("jdoe"));
    assert!(mapper.svn_to_git("jdoe").is_err());

    // Incomplete or duplicate entries are refused and change nothing.
    for bad in [
        json!([{"svn_username":" ","name":"N","email":"n@example.invalid"}]),
        json!([{"svn_username":"a","name":"","email":"a@example.invalid"}]),
        json!([
            {"svn_username":"a","name":"A","email":"a@example.invalid"},
            {"svn_username":"a","name":"B","email":"b@example.invalid"},
        ]),
    ] {
        let (status, json) =
            settings_call(&f, reqwest::Method::PUT, Some(json!({"mappings": bad}))).await;
        assert_eq!(status, 400, "{json}");
    }
    assert_eq!(MappingFile::load(&path).unwrap().len(), 1);
}

// Without identity.mapping_file, saved mappings go to the default file and
// the response says they are not in effect yet. A list saved by an earlier
// version, before any file existed, is still shown.
#[tokio::test]
async fn settings_identity_mappings_without_a_configured_file() {
    let f = fixture(None).await;
    let legacy = json!([{"svn_username":"old","name":"Old","email":"old@example.invalid"}]);
    f.state
        .db
        .set_state("identity_mappings", &legacy.to_string())
        .unwrap();
    let (status, listed) = settings_call(&f, reqwest::Method::GET, None).await;
    assert_eq!(status, 200);
    assert_eq!(listed, legacy);

    let (status, json) =
        settings_call(&f, reqwest::Method::PUT, Some(json!({"mappings": legacy}))).await;
    assert_eq!(status, 200, "{json}");
    assert!(json["warnings"][0]
        .as_str()
        .unwrap()
        .contains("identity.mapping_file"));
    let default = f.tmp.path().join("identity-mappings.toml");
    assert_eq!(MappingFile::load(&default).unwrap()["old"].name, "Old");

    // An empty list with no file writes nothing.
    let f = fixture(None).await;
    let (status, _) = settings_call(&f, reqwest::Method::PUT, Some(json!({"mappings": []}))).await;
    assert_eq!(status, 200);
    assert!(!f.tmp.path().join("identity-mappings.toml").exists());
}

// A save carries the list the page loaded. If the mappings changed since
// (another tab, the setup wizard or the file itself), the save is refused so
// the change is not overwritten. Values are stored without padding.
#[tokio::test]
async fn settings_identity_mappings_refuse_a_save_over_a_newer_list() {
    let f = fixture(Some("authors.toml")).await;
    let path = f.tmp.path().join("authors.toml");
    let (_, loaded) = settings_call(&f, reqwest::Method::GET, None).await;
    assert_eq!(loaded, json!([]));

    // Someone else adds a mapping after the page loaded.
    let (status, _) = settings_call(
        &f,
        reqwest::Method::PUT,
        Some(
            json!({"mappings":[{"svn_username":"ops","name":"Ops","email":"ops@example.invalid"}]}),
        ),
    )
    .await;
    assert_eq!(status, 200);

    let mine =
        json!([{"svn_username":" jdoe ","name":" John Doe ","email":" jdoe@example.invalid "}]);
    let (status, json) = settings_call(
        &f,
        reqwest::Method::PUT,
        Some(json!({"mappings": mine, "base": loaded})),
    )
    .await;
    assert_eq!(status, 409, "{json}");
    assert!(MappingFile::load(&path).unwrap().contains_key("ops"));

    // Against the current list, the save goes through, trimmed.
    let (_, current) = settings_call(&f, reqwest::Method::GET, None).await;
    let mut both = current.as_array().unwrap().clone();
    both.push(mine[0].clone());
    let (status, json) = settings_call(
        &f,
        reqwest::Method::PUT,
        Some(json!({"mappings": both, "base": current})),
    )
    .await;
    assert_eq!(status, 200, "{json}");
    let file = MappingFile::load(&path).unwrap();
    assert_eq!(file["jdoe"].name, "John Doe");
    assert_eq!(file["jdoe"].email, "jdoe@example.invalid");
    assert_eq!(file.len(), 2);
}

// Setup apply keeps the GitHub logins Settings saved, and the entries it did
// not send.
#[tokio::test]
async fn setup_apply_keeps_github_logins_saved_in_settings() {
    let f = fixture(Some("authors.toml")).await;
    let list = json!([
        {"svn_username":"jdoe","name":"John Doe","email":"jdoe@example.invalid","github":"jdoe-gh"},
        {"svn_username":"ops","name":"Ops","email":"ops@example.invalid","github":"ops-gh"},
    ]);
    let (status, _) =
        settings_call(&f, reqwest::Method::PUT, Some(json!({"mappings": list}))).await;
    assert_eq!(status, 200);
    let (status, json) = apply(
        &f,
        apply_body(
            None,
            json!([{"svn_username":"jdoe","name":"John D.","email":"jd@example.invalid"}]),
        ),
    )
    .await;
    assert_eq!(status, 200, "{json}");
    let (_, listed) = settings_call(&f, reqwest::Method::GET, None).await;
    assert_eq!(
        listed,
        json!([
            {"svn_username":"jdoe","name":"John D.","email":"jd@example.invalid","github":"jdoe-gh"},
            {"svn_username":"ops","name":"Ops","email":"ops@example.invalid","github":"ops-gh"},
        ])
    );
}

type KvRows = Vec<(String, String, String)>;

fn pair_and_state(f: &Fixture) -> (Value, KvRows) {
    let pairs = serde_json::to_value(f.state.db.list_repositories().unwrap()).unwrap();
    let db = f.state.db.conn();
    let mut stmt = db
        .prepare("SELECT key,value,updated_at FROM kv_state ORDER BY key")
        .unwrap();
    let kv = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    (pairs, kv)
}

#[tokio::test]
async fn empty_svn_apply_changes_nothing() {
    let f = fixture(None).await;
    std::fs::write(&f.state.config_path, "untouched").unwrap();
    let before = pair_and_state(&f);
    let mut body = apply_body(None, hostile());
    body["svn_url"] = json!("");
    let (status, response) = apply(&f, body).await;
    assert_eq!(status, 400);
    assert!(response.to_string().contains("SVN URL"));
    assert!(pair_and_state(&f) == before);
    assert_eq!(
        std::fs::read_to_string(&f.state.config_path).unwrap(),
        "untouched"
    );
    assert!(!f.tmp.path().join("identity-mappings.toml").exists());
}

async fn save_rules(f: &Fixture, route: &str, changes: Value) -> (u16, Value) {
    let mut payload = if route == "apply" {
        apply_body(None, json!([]))
    } else {
        json!({"name":"new name","svn_url":"file:///fixture","git_repo":"fixture/repo"})
    };
    payload
        .as_object_mut()
        .unwrap()
        .remove("web_admin_password");
    payload
        .as_object_mut()
        .unwrap()
        .extend(changes.as_object().unwrap().clone());
    if route == "apply" {
        return apply(f, payload).await;
    }
    let client = reqwest::Client::new();
    let url = format!("http://{}/api/repos", f.addr);
    let req = if route == "create" {
        client.post(url)
    } else {
        let id = &f.state.db.list_repositories().unwrap()[0].id;
        client.put(format!("{url}/{id}"))
    };
    let resp = req.bearer_auth(TOKEN).json(&payload).send().await.unwrap();
    (
        resp.status().as_u16(),
        resp.json().await.unwrap_or(Value::Null),
    )
}

async fn invalid_rules(route: &str) {
    let f = fixture(None).await;
    if route == "edit" {
        assert_eq!(save_rules(&f, "create", json!({})).await.0, 200);
    }
    let before = pair_and_state(&f);
    for key in ["allowed_paths", "blocked_patterns"] {
        for bad in [
            json!("\"private\""),
            json!("{}"),
            json!("[1]"),
            json!("{"),
            json!("null"),
            json!({"private":1}),
            json!(["private", 1]),
        ] {
            let (status, body) =
                save_rules(&f, route, json!({(key):bad,"identity_mappings":hostile()})).await;
            assert_eq!(status, 400, "{route} {key} {bad}");
            assert!(body.to_string().contains(key));
            assert!(!body.to_string().contains("private"));
            assert!(pair_and_state(&f) == before);
            assert!(!f.tmp.path().join("identity-mappings.toml").exists());
        }
    }
}

#[tokio::test]
async fn create_rejects_malformed_rules() {
    invalid_rules("create").await;
}

#[tokio::test]
async fn edit_rejects_malformed_rules() {
    invalid_rules("edit").await;
}

#[tokio::test]
async fn setup_rejects_malformed_rules() {
    invalid_rules("apply").await;
}

#[tokio::test]
async fn path_rules_round_trip_clear_and_preserve_legacy_values() {
    for route in ["create", "apply"] {
        let f = fixture(None).await;
        let rules = json!({"allowed_paths":["docs/"],"blocked_patterns":"[\"*.bin\"]"});
        let (status, _) = save_rules(&f, route, rules).await;
        assert_eq!(status, 200);
        let pair = || f.state.db.list_repositories().unwrap().remove(0);
        assert_eq!(pair().allowed_paths.as_deref(), Some("[\"docs/\"]"));
        assert_eq!(pair().blocked_patterns.as_deref(), Some("[\"*.bin\"]"));
        for endpoint in ["edit", "apply"] {
            let mut old = pair();
            old.allowed_paths = Some("{}".into());
            f.state.db.update_repository(&old).unwrap();
            let (status, _) = save_rules(
                &f,
                endpoint,
                json!({"allowed_paths":"{}","blocked_patterns":["*.exe"]}),
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(pair().allowed_paths.as_deref(), Some("{}"));
            assert_eq!(pair().blocked_patterns.as_deref(), Some("[\"*.exe\"]"));
            assert_eq!(
                save_rules(&f, endpoint, json!({"blocked_patterns":"{"}))
                    .await
                    .0,
                400
            );
            assert_eq!(save_rules(&f, endpoint, json!({})).await.0, 200);
            assert_eq!(pair().allowed_paths.as_deref(), Some("{}"));
            assert_eq!(
                save_rules(
                    &f,
                    endpoint,
                    json!({"allowed_paths":null,"blocked_patterns":null})
                )
                .await
                .0,
                200
            );
            assert_eq!(pair().allowed_paths, None);
            assert_eq!(pair().blocked_patterns, None);
        }
    }
}
