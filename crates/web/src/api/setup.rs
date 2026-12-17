//! Setup wizard API endpoints.
//!
//! - Test SVN / Git connections
//! - Apply configuration from wizard data (generates TOML server-side)
//! - Trigger full SVN→Git history import with progress tracking
//! - Poll import status

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use reposync_core::busy::PairBusyGuard;
use reposync_core::config::AppConfig;
use reposync_core::db::import_operations::{
    import_target_fingerprint, repo_import_baseline_is_pending_read_only, ImportOperation,
    ImportOperationState, SetupImportOwnership,
};
use reposync_core::db::Database;
use reposync_core::errors::{redact_vcs_error_detail, DatabaseError};
use reposync_core::file_policy::FilePolicy;
use reposync_core::git::GitClient;
use reposync_core::identity::IdentityMapper;
use reposync_core::import::{self, ImportConfig, ImportPhase, ImportProgress};
use reposync_core::models::Repository;
use reposync_core::svn::SvnClient;

use crate::api::auth::validate_session_with_role;
use crate::api::status::AppError;
use crate::AppState;

// ---------------------------------------------------------------------------
// Request / response types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct TestSvnRequest {
    pub url: String,
    pub username: String,
    pub password: Option<String>,
}

#[derive(Deserialize)]
pub struct TestGitRequest {
    pub api_url: String,
    pub repo: String,
    pub provider: String,
    pub token: Option<String>,
}

#[derive(Serialize)]
pub struct TestConnectionResponse {
    pub ok: bool,
    pub message: String,
}

#[derive(Deserialize)]
pub struct ApplyConfigRequest {
    // SVN
    pub svn_url: String,
    pub svn_username: String,
    pub svn_password_env: Option<String>,
    /// Actual SVN password (stored securely in DB, not in TOML).
    pub svn_password: Option<String>,
    pub svn_layout: Option<String>,
    pub svn_trunk_path: Option<String>,
    pub svn_branches_path: Option<String>,
    pub svn_tags_path: Option<String>,

    // Git
    pub git_provider: Option<String>,
    pub git_api_url: String,
    pub git_repo: String,
    pub git_token_env: Option<String>,
    /// Actual Git token (stored securely in DB, not in TOML).
    pub git_token: Option<String>,
    pub git_default_branch: Option<String>,

    // Sync
    pub sync_mode: Option<String>,
    pub sync_auto_merge: Option<bool>,
    pub sync_tags: Option<bool>,

    // File policy
    pub max_file_size: Option<u64>,
    pub lfs_threshold: Option<u64>,
    pub lfs_patterns: Option<Vec<String>>,
    pub ignore_patterns: Option<Vec<String>>,

    #[serde(
        default,
        deserialize_with = "reposync_core::models::deserialize_path_rule"
    )]
    pub allowed_paths: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "reposync_core::models::deserialize_path_rule"
    )]
    pub blocked_patterns: Option<Option<String>>,

    // Identity
    pub identity_email_domain: Option<String>,
    pub identity_mapping_file: Option<String>,
    pub identity_mappings: Option<Vec<IdentityMappingEntry>>,

    // Daemon
    pub daemon_poll_interval: Option<u64>,
    pub daemon_log_level: Option<String>,
    pub daemon_data_dir: Option<String>,

    // Web
    pub web_listen: Option<String>,
    pub web_admin_password_env: Option<String>,
    /// Actual admin password (stored securely in DB, not in TOML).
    pub web_admin_password: Option<String>,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct IdentityMappingEntry {
    pub svn_username: String,
    pub name: String,
    pub email: String,
}

#[derive(Serialize)]
pub struct ApplyConfigResponse {
    pub ok: bool,
    pub message: String,
    pub warnings: Vec<String>,
}

#[derive(Serialize)]
pub struct ImportActionResponse {
    pub ok: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<ImportOperationState>,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// Response for `GET /api/setup/config` — returns saved config for wizard pre-population.
#[derive(Serialize)]
pub struct SetupConfigResponse {
    // SVN
    pub svn_url: String,
    pub svn_username: String,
    pub svn_layout: String,
    pub svn_trunk_path: String,
    pub svn_branches_path: String,
    pub svn_tags_path: String,
    pub svn_password_env: String,
    pub svn_password_set: bool,

    // Git
    pub git_provider: String,
    pub git_api_url: String,
    pub git_repo: String,
    pub git_branch: String,
    pub git_token_env: String,
    pub git_token_set: bool,

    // Sync
    pub sync_mode: String,
    pub auto_merge: bool,
    pub sync_tags: bool,
    pub lfs_threshold: u64,
    pub max_file_size: u64,
    pub lfs_patterns: Vec<String>,
    pub ignore_patterns: Vec<String>,

    // Identity
    pub email_domain: String,

    // Server
    pub listen: String,
    pub auth_mode: String,
    pub poll_interval: u64,
    pub log_level: String,
    pub data_dir: String,
    pub admin_password_env: String,
    pub admin_password_set: bool,

    /// Whether a config file exists on disk.
    pub config_exists: bool,
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/setup/config", get(get_setup_config))
        .route("/api/setup/test-svn", post(test_svn_connection))
        .route("/api/setup/test-git", post(test_git_connection))
        .route("/api/setup/apply", post(apply_config))
        .route("/api/setup/import", post(start_import))
        .route("/api/setup/import/status", get(import_status))
        .route("/api/setup/import/cancel", post(cancel_import))
        .route("/api/setup/reset-reimport", post(reset_and_reimport))
}

// ---------------------------------------------------------------------------
// Get saved config for wizard pre-population
// ---------------------------------------------------------------------------

/// Whether `repo` is the root pair whose SVN and Git target the service
/// configuration names.
fn config_names_pair(config: &AppConfig, repo: &Repository) -> bool {
    let svn_target = |url: &str, branch: &str| {
        reposync_core::svn::operand::configured_branch_url(
            url,
            if branch.is_empty() { "trunk" } else { branch },
        )
        .ok()
    };
    let service_svn = svn_target(&config.svn.url, &config.svn.trunk_path);
    repo.parent_id.is_none()
        && service_svn.is_some()
        && svn_target(&repo.svn_url, &repo.svn_branch) == service_svn
        && repo.git_repo == config.github.repo
        && repo.git_branch == config.github.default_branch
        && repo.git_api_url.trim_end_matches('/') == config.github.api_url.trim_end_matches('/')
}

/// The kv key holding the id of the pair that setup apply last saved.
const WIZARD_PAIR_KEY: &str = "setup_wizard_repository_id";

/// The pair that the setup wizard edits and setup import starts on, in order:
/// 1. the root pair that the configuration file uniquely names (the loaded
///    configuration if the file cannot be read);
/// 2. the root pair that setup apply last saved, unless the configuration
///    names other pairs. Apply copies the form's target onto the pair but
///    not into the file, so an edited target stops matching the file;
/// 3. the earliest registered root pair.
///
/// Name order is not used, because a rename or a child branch pair would
/// change the choice.
fn setup_pair(state: &AppState) -> Result<Option<Repository>, DatabaseError> {
    let file = AppConfig::load_from_file(&state.config_path);
    if let Err(error) = &file {
        debug!(%error, "setup pair selection is using the loaded configuration");
    }
    let config = file.as_ref().unwrap_or(&state.config);
    let named: Vec<Repository> = state
        .db
        .list_repositories()?
        .into_iter()
        .filter(|r| config_names_pair(config, r))
        .collect();
    if let [only] = named.as_slice() {
        return Ok(Some(only.clone()));
    }
    if let Some(id) = state.db.get_state(WIZARD_PAIR_KEY)? {
        if let Some(saved) = state.db.get_repository(&id)? {
            if saved.parent_id.is_none() && (named.is_empty() || named.iter().any(|r| r.id == id)) {
                return Ok(Some(saved));
            }
        }
    }
    state.db.earliest_root_repository()
}

fn remember_wizard_pair(db: &Database, id: &str, warnings: &mut Vec<String>) {
    if let Err(e) = db.set_state(WIZARD_PAIR_KEY, id) {
        warnings.push(format!(
            "Failed to record which repository the wizard edits: {}",
            e
        ));
    }
}

fn wizard_repository(state: &AppState) -> Result<Option<Repository>, AppError> {
    setup_pair(state).map_err(|e| AppError::Internal(format!("database error: {}", e)))
}

async fn get_setup_config(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<Json<SetupConfigResponse>, AppError> {
    require_admin(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;

    let cfg = &state.config;

    let db = &state.db;

    let svn_password_set = db
        .get_state("secret_svn_password")
        .ok()
        .flatten()
        .map(|v| !v.is_empty())
        .unwrap_or(false)
        || cfg.svn.password.is_some();

    let git_token_set = db
        .get_state("secret_git_token")
        .ok()
        .flatten()
        .map(|v| !v.is_empty())
        .unwrap_or(false)
        || cfg.github.token.is_some();

    let admin_password_set = crate::api::auth::admin_password(&state)?.is_some();
    let pair = wizard_repository(&state)?;

    let mut response = SetupConfigResponse {
        svn_url: cfg.svn.url.clone(),
        svn_username: cfg.svn.username.clone(),
        svn_layout: if cfg.svn.trunk_path.is_empty() {
            "single".into()
        } else {
            "standard".into()
        },
        svn_trunk_path: cfg.svn.trunk_path.clone(),
        svn_branches_path: cfg.svn.branches_path.clone(),
        svn_tags_path: cfg.svn.tags_path.clone(),
        svn_password_env: cfg.svn.password_env.clone(),
        svn_password_set,

        git_provider: "github".into(),
        git_api_url: cfg.github.api_url.clone(),
        git_repo: cfg.github.repo.clone(),
        git_branch: cfg.github.default_branch.clone(),
        git_token_env: cfg.github.token_env.clone(),
        git_token_set,

        sync_mode: format!("{:?}", cfg.sync.mode).to_lowercase(),
        auto_merge: cfg.sync.auto_merge,
        sync_tags: cfg.sync.sync_tags,
        lfs_threshold: cfg.sync.lfs_threshold,
        max_file_size: cfg.sync.max_file_size,
        lfs_patterns: cfg.sync.lfs_patterns.clone(),
        ignore_patterns: cfg.sync.ignore_patterns.clone(),

        email_domain: cfg.identity.email_domain.clone().unwrap_or_default(),

        listen: cfg.web.listen.clone(),
        auth_mode: "simple".into(),
        poll_interval: cfg.daemon.poll_interval_secs,
        log_level: cfg.daemon.log_level.clone(),
        data_dir: cfg.daemon.data_dir.display().to_string(),
        admin_password_env: cfg.web.admin_password_env.clone().unwrap_or_default(),
        admin_password_set,

        config_exists: true,
    };
    // Apply stores these on the pair, never in the file, and no target
    // check compares them with the file. Show the saved values so applying
    // the reopened form unchanged does not revert the pair. The SVN and Git
    // target stay the file's: setup import requires the pair to match them,
    // and saving the form is how a pair is brought back in line.
    if let Some(repo) = pair {
        response.lfs_threshold = repo.lfs_threshold_bytes();
        response.sync_mode = repo.sync_mode;
        response.auto_merge = repo.auto_merge;
        if repo.poll_interval_secs > 0 {
            response.poll_interval = repo.poll_interval_secs as u64;
        }
    }
    Ok(Json(response))
}

// ---------------------------------------------------------------------------
// Test connections
// ---------------------------------------------------------------------------

async fn test_svn_connection(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<TestSvnRequest>,
) -> Result<Json<TestConnectionResponse>, AppError> {
    // Require auth unless this is a fresh instance with no users/password configured
    if crate::api::auth::sign_in_required(&state)? {
        require_admin(
            &state,
            headers.get("authorization").and_then(|v| v.to_str().ok()),
        )
        .await?;
    }
    let url = body.url.trim().to_string();
    let username = body.username.trim().to_string();

    if url.is_empty() {
        return Ok(Json(TestConnectionResponse {
            ok: false,
            message: "URL is empty".into(),
        }));
    }

    let password = body.password.as_deref().unwrap_or("");
    let result = reposync_core::svn::SvnClient::new(&url, &username, password)
        .info()
        .await;

    match result {
        Ok(info) => Ok(Json(TestConnectionResponse {
            ok: true,
            message: format!("Repository Root: {}", info.root_url),
        })),
        Err(e) => Ok(Json(TestConnectionResponse {
            ok: false,
            message: format!(
                "Failed to run svn command: {}",
                redact_vcs_error_detail(&e.to_string())
            ),
        })),
    }
}

async fn test_git_connection(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<TestGitRequest>,
) -> Result<Json<TestConnectionResponse>, AppError> {
    if crate::api::auth::sign_in_required(&state)? {
        require_admin(
            &state,
            headers.get("authorization").and_then(|v| v.to_str().ok()),
        )
        .await?;
    }
    let api_url = body.api_url.trim().trim_end_matches('/').to_string();
    let repo = body.repo.trim().to_string();

    if api_url.is_empty() || repo.is_empty() {
        return Ok(Json(TestConnectionResponse {
            ok: false,
            message: "API URL and repository are required".into(),
        }));
    }

    let check_url = format!("{}/repos/{}", api_url, repo);

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| AppError::Internal(format!("http client error: {}", e)))?;

    let mut req = client.get(&check_url);
    if let Some(ref token) = body.token {
        if !token.is_empty() {
            req = req.header("Authorization", format!("token {}", token));
        }
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() {
                if let Ok(json) = resp.json::<serde_json::Value>().await {
                    let name = json
                        .get("full_name")
                        .or_else(|| json.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(&repo);
                    Ok(Json(TestConnectionResponse {
                        ok: true,
                        message: format!("Repository found: {}", name),
                    }))
                } else {
                    Ok(Json(TestConnectionResponse {
                        ok: true,
                        message: "Repository is accessible".into(),
                    }))
                }
            } else if status.as_u16() == 404 {
                Ok(Json(TestConnectionResponse {
                    ok: false,
                    message: "Repository not found (404). Check the repo name and API URL.".into(),
                }))
            } else if status.as_u16() == 401 || status.as_u16() == 403 {
                Ok(Json(TestConnectionResponse {
                    ok: false,
                    message: format!(
                        "Authentication required ({}). The API URL is reachable but the repo may be private.",
                        status
                    ),
                }))
            } else {
                Ok(Json(TestConnectionResponse {
                    ok: false,
                    message: format!("Server returned status {}", status),
                }))
            }
        }
        Err(e) => {
            let msg = if e.is_connect() {
                format!(
                    "Cannot connect to {}: connection refused or host not reachable",
                    api_url
                )
            } else if e.is_timeout() {
                "Connection timed out after 10 seconds".into()
            } else {
                format!("Request failed: {}", e)
            };
            Ok(Json(TestConnectionResponse {
                ok: false,
                message: msg,
            }))
        }
    }
}

// ---------------------------------------------------------------------------
// Apply configuration
// ---------------------------------------------------------------------------

/// The only file the setup wizard writes mappings to: the configured
/// `identity.mapping_file` (the file the identity mapper reads), or
/// `identity-mappings.toml` beside the configuration file when none is set.
/// Serializes every load-merge-save of the identity mapping file (setup apply
/// and the Settings page), so concurrent saves cannot drop each other's
/// entries.
pub(crate) static MAPPING_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The identity mapping file the server writes: `identity.mapping_file`, or
/// `identity-mappings.toml` beside the configuration file.
pub(crate) fn setup_mapping_target(state: &AppState) -> std::path::PathBuf {
    match &state.config.identity.mapping_file {
        Some(path) => path.clone(),
        None => config_dir(&state.config_path).join(DEFAULT_SETUP_MAPPING_FILE),
    }
}

const DEFAULT_SETUP_MAPPING_FILE: &str = "identity-mappings.toml";

fn config_dir(config_path: &std::path::Path) -> &std::path::Path {
    config_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
}

/// Whether a requested mapping path names `target`: the same text, the same
/// path resolved beside the configuration file, or the same file once both
/// parent directories are canonicalized. Used only to decide whether to warn.
fn mapping_path_matches(
    requested: &str,
    target: &std::path::Path,
    config_path: &std::path::Path,
) -> bool {
    let requested = std::path::Path::new(requested);
    let resolved = if requested.is_relative() {
        config_dir(config_path).join(requested)
    } else {
        requested.to_path_buf()
    };
    if requested == target || resolved == target {
        return true;
    }
    let canonical = |p: &std::path::Path| {
        let name = p.file_name()?.to_owned();
        let parent = match p.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => std::path::PathBuf::from("."),
        };
        Some(parent.canonicalize().ok()?.join(name))
    };
    matches!((canonical(&resolved), canonical(target)), (Some(a), Some(b)) if a == b)
}

/// Settings the wizard collects but `apply` does not store: they are read
/// only from the server configuration file. Names those the request sets to
/// something other than the running configuration (an empty value included,
/// so clearing one is reported too), so a change is never silently dropped.
/// Values are compared after trimming, and lists after the wizard's own
/// comma join, so an unchanged form reports nothing.
fn unapplied_settings_warning(
    body: &ApplyConfigRequest,
    config: &reposync_core::config::AppConfig,
) -> Option<String> {
    fn list(items: &[String]) -> String {
        items
            .iter()
            .map(|i| i.trim())
            .filter(|i| !i.is_empty())
            .collect::<Vec<_>>()
            .join(",")
    }
    fn text_differs(requested: &Option<String>, current: &str) -> bool {
        requested
            .as_deref()
            .is_some_and(|v| v.trim() != current.trim())
    }
    let mut differ: Vec<&str> = Vec::new();
    let mut check = |name: &'static str, changed: bool| {
        if changed {
            differ.push(name);
        }
    };
    check(
        "svn_password_env",
        text_differs(&body.svn_password_env, &config.svn.password_env),
    );
    check(
        "svn_branches_path",
        text_differs(&body.svn_branches_path, &config.svn.branches_path),
    );
    check(
        "svn_tags_path",
        text_differs(&body.svn_tags_path, &config.svn.tags_path),
    );
    check(
        "git_token_env",
        text_differs(&body.git_token_env, &config.github.token_env),
    );
    check(
        "sync_tags",
        body.sync_tags.is_some_and(|v| v != config.sync.sync_tags),
    );
    check(
        "max_file_size",
        body.max_file_size
            .is_some_and(|v| v != config.sync.max_file_size),
    );
    check(
        "lfs_patterns",
        body.lfs_patterns
            .as_ref()
            .is_some_and(|v| list(v) != list(&config.sync.lfs_patterns)),
    );
    check(
        "ignore_patterns",
        body.ignore_patterns
            .as_ref()
            .is_some_and(|v| list(v) != list(&config.sync.ignore_patterns)),
    );
    check(
        "identity_email_domain",
        text_differs(
            &body.identity_email_domain,
            config.identity.email_domain.as_deref().unwrap_or_default(),
        ),
    );
    check(
        "daemon_log_level",
        text_differs(&body.daemon_log_level, &config.daemon.log_level),
    );
    check(
        "daemon_data_dir",
        body.daemon_data_dir.as_deref().is_some_and(|v| {
            let current = config.daemon.data_dir.display().to_string();
            std::path::Path::new(v.trim()) != std::path::Path::new(current.trim())
        }),
    );
    check(
        "web_listen",
        text_differs(&body.web_listen, &config.web.listen),
    );
    check(
        "web_admin_password_env",
        text_differs(
            &body.web_admin_password_env,
            config.web.admin_password_env.as_deref().unwrap_or_default(),
        ),
    );
    if differ.is_empty() {
        return None;
    }
    Some(format!(
        "These settings were not applied, because the server reads them only from its configuration file: {}. Edit them there and restart the server to change them.",
        differ.join(", ")
    ))
}

/// Why a Git API address from the wizard cannot be used, or `None`. Empty is
/// allowed: the pair is then stored without one, as before. The address is
/// never echoed, since it could carry a credential.
fn git_api_url_problem(value: &str) -> Option<&'static str> {
    git_api_address_problem(value, false)
}

/// Why a Git repository name cannot be used, if it cannot. No Git host has a
/// repository name with a space in it, so one here is a typing or pasting slip
/// that would otherwise be stored and fail later as "repository not found".
/// Empty is allowed, as before.
pub(crate) fn git_repo_name_problem(value: &str) -> Option<&'static str> {
    value
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
        .then_some("must not contain spaces or control characters")
}

/// The same check for the pair endpoints, which also take a `file://`
/// address: the engine uses it as a local Git base.
pub(crate) fn git_api_address_problem(value: &str, allow_file: bool) -> Option<&'static str> {
    if value.is_empty() {
        return None;
    }
    if value.trim() != value || value.chars().any(char::is_control) {
        return Some("must not contain spaces or control characters");
    }
    let Ok(url) = reqwest::Url::parse(value) else {
        return Some("is not a valid URL");
    };
    let local = allow_file && url.scheme() == "file";
    if !local && (!matches!(url.scheme(), "http" | "https") || url.host_str().is_none()) {
        return Some(if allow_file {
            "must be an http, https or file address"
        } else {
            "must be an http or https address"
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Some("must not contain a user name or password");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Some("must not contain a query or fragment");
    }
    None
}

async fn apply_config(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(mut body): Json<ApplyConfigRequest>,
) -> Result<Json<ApplyConfigResponse>, AppError> {
    if crate::api::auth::sign_in_required(&state)? {
        require_admin(
            &state,
            headers.get("authorization").and_then(|v| v.to_str().ok()),
        )
        .await?;
    }
    // Refuse before anything is written.
    if let Some(branch) = body.git_default_branch.as_deref() {
        if let Some(problem) = reposync_core::git::git_branch_name_problem(branch) {
            return Err(AppError::BadRequest(format!("Git branch {}", problem)));
        }
    }
    if let Some(problem) = body
        .lfs_threshold
        .map(|bytes| bytes.div_ceil(1024 * 1024))
        .and_then(|mb| {
            reposync_core::models::lfs_threshold_mb_problem(i64::try_from(mb).unwrap_or(i64::MAX))
        })
    {
        return Err(AppError::BadRequest(format!("LFS threshold {problem}")));
    }
    if let Some(problem) = reposync_core::models::svn_branch_address_problem(
        &body.svn_url,
        body.svn_trunk_path.as_deref().unwrap_or_default(),
    ) {
        return Err(AppError::BadRequest(format!(
            "SVN URL or trunk path is not usable: {problem}"
        )));
    }
    if body.allowed_paths.is_some() || body.blocked_patterns.is_some() {
        let stored = wizard_repository(&state)?;
        reposync_core::models::validate_path_rule_edits(
            stored.as_ref(),
            &mut body.allowed_paths,
            &mut body.blocked_patterns,
        )
        .map_err(AppError::BadRequest)?;
    }
    if let Some(problem) = git_api_url_problem(&body.git_api_url) {
        return Err(AppError::BadRequest(format!("Git API URL {problem}")));
    }
    if let Some(problem) = git_repo_name_problem(&body.git_repo) {
        return Err(AppError::BadRequest(format!(
            "Git repository name {problem}"
        )));
    }
    let mut warnings = Vec::new();

    // The wizard writes mappings only to `mapping_target`. A requested path
    // never chooses the write location; one that names another file is
    // reported so the caller is not misled.
    let mapping_target = setup_mapping_target(&state);
    let writes_mappings = body
        .identity_mappings
        .as_ref()
        .is_some_and(|m| !m.is_empty());
    if let Some(requested) = body
        .identity_mapping_file
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        if writes_mappings && !mapping_path_matches(requested, &mapping_target, &state.config_path)
        {
            warnings.push(format!(
                "Identity mapping file '{}' was not used: the setup wizard writes only the \
                 configured mapping file ({}).",
                requested,
                mapping_target.display()
            ));
        }
    }
    if writes_mappings && state.config.identity.mapping_file.is_none() {
        warnings.push(format!(
            "Identity mappings were saved to {}, but they take effect only once \
             identity.mapping_file in the server configuration points to that file.",
            mapping_target.display()
        ));
    }

    // Write identity mapping file if mappings are provided
    if let Some(ref mappings) = body.identity_mappings {
        if !mappings.is_empty() {
            // Serialize in the format the identity mapper reads, so names and
            // emails cannot inject TOML.
            let authors: std::collections::HashMap<
                String,
                reposync_core::identity::mapping_file::AuthorEntry,
            > = mappings
                .iter()
                .filter(|m| !m.svn_username.trim().is_empty())
                .map(|m| {
                    (
                        m.svn_username.clone(),
                        reposync_core::identity::mapping_file::AuthorEntry {
                            name: m.name.clone(),
                            email: m.email.clone(),
                        },
                    )
                })
                .collect();
            // Merge into the existing file so entries the operator already
            // maintains there are kept; the wizard's entries win on conflict.
            use reposync_core::identity::mapping_file::MappingFile;
            // One load-merge-save at a time, so concurrent saves cannot
            // drop each other's entries.
            let _guard = MAPPING_WRITE.lock().unwrap_or_else(|p| p.into_inner());
            let mut written = false;
            let existing = if mapping_target.exists() {
                MappingFile::load(&mapping_target).map(Some)
            } else {
                Ok(None)
            };
            match existing {
                _ if authors.is_empty() => {}
                Err(e) => warnings.push(format!(
                    "Identity mappings were not written: the existing file {} could not be read ({}), so it was left unchanged.",
                    mapping_target.display(),
                    e
                )),
                Ok(existing) => {
                    let mut merged = existing.unwrap_or_default();
                    merged.extend(authors);
                    if let Err(e) = MappingFile::save(&mapping_target, &merged) {
                        warnings.push(format!("Failed to write identity mapping file: {}", e));
                    } else {
                        written = true;
                        info!(
                            path = %mapping_target.display(),
                            count = merged.len(),
                            "Wrote identity mappings file"
                        );
                    }
                }
            }
            // Also update the database copy (which keeps GitHub logins) only
            // when the file the mapper reads holds these entries. Entries the
            // wizard did not send are kept, as they are in the file. Written
            // under the same lock as the file.
            if written {
                let mut copy: Vec<serde_json::Value> = state
                    .db
                    .get_state("identity_mappings")
                    .ok()
                    .flatten()
                    .and_then(|v| serde_json::from_str(&v).ok())
                    .unwrap_or_default();
                let sent: Vec<&IdentityMappingEntry> = mappings
                    .iter()
                    .filter(|m| !m.svn_username.trim().is_empty())
                    .collect();
                // A sent entry replaces the stored one, keeping its GitHub login.
                for m in sent {
                    let previous = copy
                        .iter()
                        .position(|old| {
                            old["svn_username"].as_str() == Some(m.svn_username.as_str())
                        })
                        .map(|i| copy.remove(i));
                    let mut entry = serde_json::json!({
                        "svn_username": m.svn_username,
                        "name": m.name,
                        "email": m.email,
                    });
                    if let Some(github) = previous
                        .as_ref()
                        .and_then(|p| p.get("github"))
                        .filter(|g| g.is_string())
                    {
                        entry["github"] = github.clone();
                    }
                    copy.push(entry);
                }
                let json_val = serde_json::to_string(&copy).unwrap_or_default();
                if let Err(e) = state.db.set_state("identity_mappings", &json_val) {
                    warnings.push(format!("Failed to record the identity mappings: {}", e));
                }
            }
            drop(_guard);
        }
    }

    // Store secrets in DB encrypted (never written to TOML file)
    {
        let db = &state.db;

        if let Some(ref password) = body.svn_password {
            if !password.is_empty() {
                match reposync_core::crypto::get_or_create_encryption_key(db) {
                    Ok(key) => match reposync_core::crypto::encrypt_credential(password, &key) {
                        Ok((ct, nonce)) => {
                            let _ = db.store_encrypted_secret("svn_password", &ct, &nonce);
                            // Remove legacy plaintext if present
                            let _ = db.set_state("secret_svn_password", "");
                            info!("SVN password encrypted and stored in database");
                        }
                        Err(e) => warn!("Failed to encrypt SVN password: {}", e),
                    },
                    Err(e) => warn!("Failed to get encryption key: {}", e),
                }
            }
        }

        if let Some(ref token) = body.git_token {
            if !token.is_empty() {
                match reposync_core::crypto::get_or_create_encryption_key(db) {
                    Ok(key) => match reposync_core::crypto::encrypt_credential(token, &key) {
                        Ok((ct, nonce)) => {
                            let _ = db.store_encrypted_secret("git_token", &ct, &nonce);
                            let _ = db.set_state("secret_git_token", "");
                            info!("Git token encrypted and stored in database");
                        }
                        Err(e) => warn!("Failed to encrypt Git token: {}", e),
                    },
                    Err(e) => warn!("Failed to get encryption key: {}", e),
                }
            }
        }

        if let Some(ref password) = body.web_admin_password {
            if !password.is_empty() {
                match reposync_core::crypto::hash_password(password) {
                    Ok(hash) => {
                        let _ = db.set_state("secret_admin_password_hash", &hash);
                        // Remove legacy plaintext if present
                        let _ = db.set_state("secret_admin_password", "");
                        info!("Admin password hashed and stored in database");
                    }
                    Err(e) => warn!("Failed to hash admin password: {}", e),
                }
            }
        }
    }

    // Upsert repository row in the DB (TOML file is never written by the API).
    {
        let db = &state.db;
        let now = chrono::Utc::now().to_rfc3339();
        let provider = body.git_provider.as_deref().unwrap_or("github");
        let sync_mode = body.sync_mode.as_deref().unwrap_or("direct");
        let git_branch = body.git_default_branch.as_deref().unwrap_or("main");
        let poll_secs = body.daemon_poll_interval.unwrap_or(60) as i64;
        // The wizard sends the threshold in bytes; pairs store whole MB
        // (the scheduler multiplies by 1 MiB). Round up so a small non-zero
        // threshold stays enabled.
        let lfs_mb = body.lfs_threshold.unwrap_or(0).div_ceil(1024 * 1024) as i64;
        let auto_merge = body.sync_auto_merge.unwrap_or(true);

        // Check if a default repository already exists (update it), otherwise create one.
        // A read error must not look like "no pair yet" and add a second one.
        if let Some(existing) = wizard_repository(&state)? {
            let updated = reposync_core::models::Repository {
                svn_url: body.svn_url.clone(),
                svn_branch: body.svn_trunk_path.clone().unwrap_or_default(),
                svn_username: body.svn_username.clone(),
                git_provider: provider.to_string(),
                git_api_url: body.git_api_url.clone(),
                git_repo: body.git_repo.clone(),
                git_branch: git_branch.to_string(),
                sync_mode: sync_mode.to_string(),
                poll_interval_secs: poll_secs,
                lfs_threshold_mb: lfs_mb,
                auto_merge,
                updated_at: now,
                allowed_paths: body.allowed_paths.take().unwrap_or(existing.allowed_paths),
                blocked_patterns: body
                    .blocked_patterns
                    .take()
                    .unwrap_or(existing.blocked_patterns),
                ..existing
            };
            match db.update_repository(&updated) {
                Ok(()) => {
                    info!(id = %updated.id, "Updated repository from setup wizard");
                    remember_wizard_pair(db, &updated.id, &mut warnings);
                }
                Err(e) => warnings.push(format!("Failed to update repository: {}", e)),
            }
        } else {
            let new_repo = reposync_core::models::Repository {
                id: reposync_core::db::repo_scope_identity::new_human_repository_id(),
                name: body.git_repo.clone(),
                svn_url: body.svn_url.clone(),
                svn_branch: body.svn_trunk_path.clone().unwrap_or_default(),
                svn_username: body.svn_username.clone(),
                git_provider: provider.to_string(),
                git_api_url: body.git_api_url.clone(),
                git_repo: body.git_repo.clone(),
                git_branch: git_branch.to_string(),
                sync_mode: sync_mode.to_string(),
                poll_interval_secs: poll_secs,
                lfs_threshold_mb: lfs_mb,
                auto_merge,
                enabled: true,
                created_by: None,
                parent_id: None,
                created_at: now.clone(),
                updated_at: now,
                last_svn_rev: 0,
                last_git_sha: String::new(),
                last_sync_at: None,
                sync_status: "idle".to_string(),
                total_syncs: 0,
                total_errors: 0,
                allowed_paths: body.allowed_paths.take().flatten(),
                blocked_patterns: body.blocked_patterns.take().flatten(),
                consecutive_errors: 0,
                teams_webhook_url: None,
            };
            match db.insert_repository(&new_repo) {
                Ok(()) => {
                    info!(id = %new_repo.id, name = %new_repo.name, "Created repository from setup wizard");
                    remember_wizard_pair(db, &new_repo.id, &mut warnings);
                }
                Err(e) => warnings.push(format!("Failed to create repository: {}", e)),
            }
        }
    }

    if let Some(warning) = unapplied_settings_warning(&body, &state.config) {
        warnings.push(warning);
    }

    // LFS check
    if body.lfs_threshold.unwrap_or(0) > 0 {
        match reposync_core::lfs::preflight_check() {
            Ok(version) => {
                info!("LFS preflight passed: {}", version);
            }
            Err(e) => {
                warnings.push(format!(
                    "Git LFS is configured but not available: {}. Large files will be committed directly.",
                    e
                ));
            }
        }
    }

    info!("Configuration applied (credentials saved to DB)");

    Ok(Json(ApplyConfigResponse {
        ok: true,
        message: "Configuration saved successfully".into(),
        warnings,
    }))
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

fn setup_import_phase_busy(phase: &ImportPhase) -> bool {
    matches!(
        phase,
        ImportPhase::Connecting
            | ImportPhase::Importing
            | ImportPhase::Verifying
            | ImportPhase::FinalPush
    )
}

fn setup_repository(state: &AppState) -> Result<Repository, AppError> {
    setup_pair(state)
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::BadRequest("apply configuration before starting import".into()))
}

const AMBIGUOUS_SETUP: &str = "A previous import holds a repository and its setup ownership cannot be verified. Review the held import before starting or stopping setup.";
const INVALID_DEFAULT_BRANCH: &str = "The server configuration's github.default_branch is not a branch name Git accepts. Correct it in the configuration file before starting setup.";
const TARGET_MISMATCH: &str = "The selected registration does not uniquely match the service configuration and checkout. Review the SVN branch, Git target and existing origin before starting setup.";

fn setup_workdir_key(state: &AppState) -> String {
    format!(
        "setup-workdir:{}",
        state.config.daemon.data_dir.join("git-repo").display()
    )
}

/// Parse only the file configuration. Secret resolution stays in the worker.
fn setup_config(state: &AppState) -> Result<AppConfig, AppError> {
    let config = AppConfig::load_from_file(&state.config_path)
        .map_err(|_| AppError::Internal("could not read setup service configuration".into()))?;
    // Setup import and Reset & Reimport initialize and push this branch.
    config
        .validate_default_branch()
        .map_err(|e| AppError::BadRequest(format!("server configuration: {e}")))?;
    Ok(config)
}

fn target_matches(
    state: &AppState,
    repo: &Repository,
    config: &AppConfig,
) -> Result<bool, AppError> {
    let registered = |r: &Repository| config_names_pair(config, r);
    let repositories = state.db.list_repositories().map_err(import_read_error)?;
    let selected = setup_pair(state).map_err(import_read_error)?;
    let mut candidates = repositories.iter().filter(|r| registered(r));
    Ok(config.daemon.data_dir == state.config.daemon.data_dir
        && registered(repo)
        && selected
            .as_ref()
            .is_some_and(|selected| selected.id == repo.id)
        && candidates
            .next()
            .is_some_and(|selected| selected.id == repo.id)
        && candidates.next().is_none()
        && import::setup_checkout_matches(
            &config.daemon.data_dir.join("git-repo"),
            &config.github.clone_url(),
        ))
}

fn import_write_error(error: DatabaseError) -> AppError {
    match error {
        DatabaseError::Other(message) => AppError::BadRequest(message),
        other => AppError::Internal(format!("import operation persistence failed: {other}")),
    }
}

/// Record a terminal setup-import outcome on the database that already
/// admitted the operation. Returns the original detail when that write fails.
/// Does not open another database or acquire a lease.
fn persist_admitted_setup_outcome(
    db: &Database,
    repo_id: &str,
    operation_id: &str,
    state: ImportOperationState,
    detail: &str,
) -> Option<String> {
    match db.finish_import_operation(repo_id, operation_id, state, detail) {
        Ok(_) => None,
        Err(error) => {
            error!(
                repo_id,
                first_error = detail,
                error = %error,
                "setup failure persistence failed"
            );
            Some(detail.to_string())
        }
    }
}

fn note_unpersisted_setup_failure(slot: &mut Option<String>, missed: Option<String>) {
    if slot.is_none() {
        *slot = missed;
    }
}

fn apply_setup_import_failure_evidence(
    object: &mut serde_json::Map<String, serde_json::Value>,
    outcome_detail: Option<&str>,
    errors: &[String],
) {
    if let Some(detail) = outcome_detail
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
    {
        object.insert("outcome_detail".into(), serde_json::json!(detail));
        return;
    }
    if let Some(first) = errors
        .iter()
        .map(|detail| detail.trim())
        .find(|detail| !detail.is_empty())
    {
        object.insert("outcome_detail".into(), serde_json::json!(first));
        object.insert("error".into(), serde_json::json!(first));
    }
}

fn action_response(
    ok: bool,
    message: impl Into<String>,
    op: Option<&ImportOperation>,
) -> Json<ImportActionResponse> {
    Json(ImportActionResponse {
        ok,
        message: message.into(),
        operation_id: op.map(|o| o.id.clone()),
        lifecycle: op.map(|o| o.state.clone()),
    })
}

fn overlay_setup_import_status(
    progress: &ImportProgress,
    op: Option<&ImportOperation>,
    repo_id: Option<&str>,
) -> serde_json::Value {
    let mut value = serde_json::to_value(progress).unwrap_or_else(|_| serde_json::json!({}));
    let Some(object) = value.as_object_mut() else {
        return value;
    };
    let busy = repo_id.is_some_and(reposync_core::busy::is_busy)
        || setup_import_phase_busy(&progress.phase)
        || op.is_some_and(|o| !o.state.is_terminal());
    object.insert("busy".into(), serde_json::json!(busy));
    if let Some(op) = op {
        let terminal_phase = match op.state {
            ImportOperationState::Queued
            | ImportOperationState::Running
            | ImportOperationState::CancelRequested
            | ImportOperationState::Cancelling => None,
            ImportOperationState::Completed => Some("completed"),
            ImportOperationState::Cancelled => Some("cancelled"),
            ImportOperationState::Failed | ImportOperationState::ReconciliationRequired => {
                Some("failed")
            }
        };
        if let Some(phase) = terminal_phase {
            object.insert("phase".into(), serde_json::json!(phase));
        } else if op.state == ImportOperationState::CancelRequested
            || op.state == ImportOperationState::Cancelling
        {
            object.insert("cancelling".into(), serde_json::json!(true));
        }
        object.insert("operation_id".into(), serde_json::json!(op.id));
        object.insert("lifecycle".into(), serde_json::to_value(&op.state).unwrap());
        object.insert(
            "last_local_svn_rev".into(),
            serde_json::json!(op.last_local_svn_rev),
        );
        object.insert(
            "last_local_git_sha".into(),
            serde_json::json!(op.last_local_git_sha),
        );
        object.insert(
            "last_confirmed_svn_rev".into(),
            serde_json::json!(op.last_confirmed_svn_rev),
        );
        object.insert(
            "last_confirmed_git_sha".into(),
            serde_json::json!(op.last_confirmed_git_sha),
        );
        object.insert("intended_ref".into(), serde_json::json!(op.intended_ref));
        object.insert(
            "intended_git_sha".into(),
            serde_json::json!(op.intended_git_sha),
        );
        object.insert(
            "outcome_detail".into(),
            serde_json::json!(op.outcome_detail),
        );
        apply_setup_import_failure_evidence(object, op.outcome_detail.as_deref(), &progress.errors);
        object.insert("started_at".into(), serde_json::json!(op.created_at));
        if op.state.is_terminal() {
            object.insert("completed_at".into(), serde_json::json!(op.updated_at));
        }
    }
    value
}

async fn require_admin(
    state: &Arc<AppState>,
    authorization: Option<&str>,
) -> Result<(String, String), AppError> {
    let identity = validate_session_with_role(state, authorization).await?;
    if identity.1 != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }
    Ok(identity)
}

async fn setup_auth(
    state: &Arc<AppState>,
    headers: &HeaderMap,
) -> Result<(String, String), AppError> {
    if crate::api::auth::sign_in_required(state)? {
        require_admin(
            state,
            headers.get("authorization").and_then(|v| v.to_str().ok()),
        )
        .await
    } else {
        Ok(("setup-wizard".into(), "admin".into()))
    }
}

enum SetupAdmission {
    Ready {
        repo: Box<Repository>,
        operation: Box<ImportOperation>,
        busy_guard: PairBusyGuard,
        config: Box<AppConfig>,
    },
    AlreadyRecorded(Box<ImportOperation>),
    Busy {
        message: String,
        operation: Option<Box<ImportOperation>>,
    },
}

/// RS-C07 (#64): acquire the per-repository busy slot and enroll a durable
/// `import_operation_v1` row *before* clone/init/credential rewrite.
async fn admit_setup_import(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    user_id: &str,
    expected_repository_id: Option<&str>,
) -> Result<SetupAdmission, AppError> {
    let db = &state.db;
    let repo = setup_repository(state)?;
    if expected_repository_id.is_some_and(|expected| expected != repo.id) {
        return Ok(SetupAdmission::Busy {
            message: "Setup repository selection changed; refresh before starting an import".into(),
            operation: None,
        });
    }
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty() && v.len() <= 128)
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let owner = match db
        .observe_setup_import_ownership(&state.config.daemon.data_dir)
        .map_err(import_read_error)?
    {
        SetupImportOwnership::Owned(owner) => Some(owner),
        SetupImportOwnership::Unclaimed => None,
        SetupImportOwnership::Ambiguous => {
            return Ok(SetupAdmission::Busy {
                message: AMBIGUOUS_SETUP.into(),
                operation: None,
            })
        }
    };
    if let Some(owner) = owner {
        if owner.operation.request_id == request_id && owner.operation.initiator_id == user_id {
            return Ok(SetupAdmission::AlreadyRecorded(Box::new(owner.operation)));
        }
        if owner.blocks_admission() {
            return Ok(SetupAdmission::Busy {
                message: "A setup import is active or held".into(),
                operation: Some(Box::new(owner.operation)),
            });
        }
    }
    if let Some(previous) = db
        .latest_import_operation(&repo.id)
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        if previous.request_id == request_id && previous.initiator_id == user_id {
            return Ok(SetupAdmission::AlreadyRecorded(Box::new(previous)));
        }
    }
    if let Some(active) = db
        .active_import_operation(&repo.id)
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        return Ok(SetupAdmission::Busy {
            message: "An import is already running".into(),
            operation: Some(Box::new(active)),
        });
    }
    if !repo_import_baseline_is_pending_read_only(db, &repo.id).map_err(import_read_error)? {
        return Ok(SetupAdmission::Busy {
            message: "repository import baseline is not pending; refusing implicit full replay"
                .into(),
            operation: db
                .latest_import_operation(&repo.id)
                .ok()
                .flatten()
                .map(Box::new),
        });
    }
    {
        let p = state.import_progress.read().await;
        if setup_import_phase_busy(&p.phase) {
            return Ok(SetupAdmission::Busy {
                message: "An import is already running".into(),
                operation: None,
            });
        }
    }

    let busy_guard = {
        let mut guard = None;
        for attempt in 0..30 {
            if let Some(active) = db
                .active_import_operation(&repo.id)
                .map_err(|e| AppError::Internal(e.to_string()))?
            {
                if active.request_id == request_id && active.initiator_id == user_id {
                    return Ok(SetupAdmission::AlreadyRecorded(Box::new(active)));
                }
                return Ok(SetupAdmission::Busy {
                    message: "An import is already running".into(),
                    operation: Some(Box::new(active)),
                });
            }
            if let Some(g) =
                reposync_core::busy::try_acquire_pair(&repo.id, &setup_workdir_key(state))
            {
                guard = Some(g);
                break;
            }
            if reposync_core::busy::is_busy(&setup_workdir_key(state)) {
                return Ok(SetupAdmission::Busy {
                    message: "Another setup operation is using the shared checkout".into(),
                    operation: None,
                });
            }
            if attempt == 0 {
                info!(repo_id = %repo.id, "waiting for in-flight writer before setup import");
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        match guard {
            Some(g) => g,
            None => {
                return Ok(SetupAdmission::Busy {
                    message: "A sync cycle is currently running for this repository. Please retry in a moment.".into(),
                    operation: None,
                });
            }
        }
    };

    let config = setup_config(state)?;
    if !target_matches(state, &repo, &config)? {
        return Ok(SetupAdmission::Busy {
            message: TARGET_MISMATCH.into(),
            operation: None,
        });
    }
    let operation = db
        .create_setup_import_operation(&repo, user_id, &request_id, &config.daemon.data_dir)
        .map_err(import_write_error)?;
    Ok(SetupAdmission::Ready {
        repo: Box::new(repo),
        operation: Box::new(operation),
        busy_guard,
        config: Box::new(config),
    })
}

const SETUP_PREPARATION_HOLD_DETAIL: &str =
    "preparation stopped before worker start; inspect local work and target";

struct SetupPreparationGuard<'a> {
    db: &'a Database,
    repo_id: String,
    operation_id: String,
    armed: bool,
}

impl SetupPreparationGuard<'_> {
    fn try_finalize_preparation_hold(&mut self) -> Result<(), DatabaseError> {
        if !self.armed {
            return Ok(());
        }
        self.db.finish_import_operation(
            &self.repo_id,
            &self.operation_id,
            ImportOperationState::ReconciliationRequired,
            SETUP_PREPARATION_HOLD_DETAIL,
        )?;
        self.armed = false;
        Ok(())
    }

    fn finalize_preparation_hold(&mut self) -> Result<(), AppError> {
        self.try_finalize_preparation_hold()
            .map_err(import_write_error)
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SetupPreparationGuard<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.try_finalize_preparation_hold() {
            error!(repo_id = %self.repo_id, error = %e, "failed to persist setup import preparation outcome");
        }
    }
}

#[derive(Deserialize)]
struct StartImportQuery {
    expected_repository_id: Option<String>,
}

async fn start_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<StartImportQuery>,
) -> Result<Json<ImportActionResponse>, AppError> {
    let (user_id, _role) = setup_auth(&state, &headers).await?;
    match admit_setup_import(
        &state,
        &headers,
        &user_id,
        query.expected_repository_id.as_deref(),
    )
    .await?
    {
        SetupAdmission::AlreadyRecorded(operation) => Ok(Json(ImportActionResponse {
            ok: true,
            message: "Import request already recorded".into(),
            operation_id: Some(operation.id),
            lifecycle: Some(operation.state),
        })),
        SetupAdmission::Busy { message, operation } => {
            Ok(action_response(false, message, operation.as_deref()))
        }
        SetupAdmission::Ready {
            repo,
            operation,
            busy_guard,
            config,
        } => {
            let operation_id = operation.id.clone();
            let mut preparation_guard = SetupPreparationGuard {
                db: &state.db,
                repo_id: repo.id.clone(),
                operation_id: operation_id.clone(),
                armed: true,
            };

            let signal = {
                let mut p = state.import_progress.write().await;
                *p = ImportProgress::default();
                p.setup_operation_id = Some(operation_id.clone());
                p.phase = ImportPhase::Importing;
                p.started_at = Some(chrono::Utc::now().to_rfc3339());
                p.cancel_signal.clone()
            };

            if let Err(e) = spawn_import_task(
                &state,
                repo.id.clone(),
                operation_id.clone(),
                busy_guard,
                signal,
                *config,
            )
            .await
            {
                {
                    let mut p = state.import_progress.write().await;
                    p.phase = ImportPhase::Failed;
                    p.completed_at = Some(chrono::Utc::now().to_rfc3339());
                    p.push_log("[error] setup import preparation failed".into());
                }
                preparation_guard.finalize_preparation_hold()?;
                return Err(e);
            }
            preparation_guard.disarm();

            Ok(Json(ImportActionResponse {
                ok: true,
                message: "Import started".into(),
                operation_id: Some(operation_id),
                lifecycle: Some(ImportOperationState::Queued),
            }))
        }
    }
}

// Repository imports use a different workdir even when the repository and actor
// are the same. Old setup operations have the global workdir in their fingerprint.
fn is_setup_operation(
    state: &AppState,
    repo: &Repository,
    op: &ImportOperation,
    live: &ImportProgress,
) -> bool {
    op.operation_type == "full_import"
        && (live.setup_operation_id.as_deref() == Some(op.id.as_str())
            || op.target_fingerprint
                == import_target_fingerprint(repo, &state.config.daemon.data_dir.join("git-repo")))
}

fn import_read_error(error: DatabaseError) -> AppError {
    AppError::Internal(format!("could not read setup import state: {error}"))
}

async fn import_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, AppError> {
    setup_auth(&state, &headers).await?;
    let live = state.import_progress.read().await;
    let owner = match state
        .db
        .observe_setup_import_ownership(&state.config.daemon.data_dir)
        .map_err(import_read_error)?
    {
        SetupImportOwnership::Owned(owner) => Some(owner),
        SetupImportOwnership::Unclaimed => None,
        SetupImportOwnership::Ambiguous => {
            let mut status = overlay_setup_import_status(&ImportProgress::default(), None, None);
            status["busy"] = true.into();
            status["can_start"] = false.into();
            status["can_cancel"] = false.into();
            status["has_worker_progress"] = false.into();
            status["start_blocked_reason"] = AMBIGUOUS_SETUP.into();
            return Ok(Json(status));
        }
    };
    let setup_held = owner.as_ref().is_some_and(|owner| owner.blocks_admission());
    let repo = if let Some(owner) = owner.as_ref().filter(|_| setup_held) {
        state
            .db
            .get_repository(&owner.operation.repo_id)
            .map_err(import_read_error)?
    } else {
        setup_pair(&state).map_err(import_read_error)?
    };
    let active = if let Some(repo) = &repo {
        state
            .db
            .active_import_operation(&repo.id)
            .map_err(import_read_error)?
    } else {
        None
    };
    let mut start_blocked_reason = None;
    let can_start = match &repo {
        Some(repo)
            if !setup_held
                && active.is_none()
                && !setup_import_phase_busy(&live.phase)
                && !reposync_core::busy::is_busy(&repo.id)
                && !reposync_core::busy::is_busy(&setup_workdir_key(&state)) =>
        {
            if !repo_import_baseline_is_pending_read_only(&state.db, &repo.id)
                .map_err(import_read_error)?
            {
                false
            } else {
                match setup_config(&state) {
                    Ok(config) if target_matches(&state, repo, &config)? => true,
                    Ok(_) => {
                        start_blocked_reason = Some(TARGET_MISMATCH);
                        false
                    }
                    // Keep the status readable; the start itself refuses too.
                    Err(AppError::BadRequest(_)) => {
                        start_blocked_reason = Some(INVALID_DEFAULT_BRANCH);
                        false
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        _ => false,
    };
    let fallback_active = active.is_some();
    let observed = match (owner.as_ref(), active, &repo) {
        (Some(_), _, _) => None,
        (None, None, Some(repo)) => state
            .db
            .latest_import_operation(&repo.id)
            .map_err(import_read_error)?,
        (None, active, _) => active,
    };
    let (setup, holds_slot) = if let Some(owner) = &owner {
        (Some(&owner.operation), owner.holds_slot)
    } else {
        let fallback = observed.as_ref().filter(|op| {
            repo.as_ref()
                .is_some_and(|repo| is_setup_operation(&state, repo, op, &live))
        });
        (fallback, fallback_active)
    };
    let can_cancel = holds_slot
        && setup.is_some_and(|op| {
            matches!(
                op.state,
                ImportOperationState::Queued | ImportOperationState::Running
            )
        });
    // A singleton progress row can outlive its worker. Only attach counters or
    // errors to a durable operation when their in-process owner matches.
    let has_worker_progress =
        setup.is_some_and(|op| live.setup_operation_id.as_deref() == Some(&op.id));
    let mut historical_phase = None;
    let progress = match setup.or(observed.as_ref()) {
        Some(_) if has_worker_progress => live.clone(),
        Some(_) => ImportProgress::default(),
        None if live.setup_operation_id.is_some()
            || (!setup_import_phase_busy(&live.phase)
                && state
                    .db
                    .has_any_import_operation_history()
                    .map_err(import_read_error)?) =>
        {
            ImportProgress::default()
        }
        None if live.phase == ImportPhase::Idle => {
            let saved = state
                .db
                .load_import_progress()
                .map_err(import_read_error)?
                .unwrap_or_default();
            if setup_import_phase_busy(&saved.phase) {
                // The pre-journal singleton records a previous phase. It cannot
                // establish a live worker or supply current progress after restart.
                historical_phase = Some(saved.phase);
                ImportProgress::default()
            } else {
                saved
            }
        }
        None => live.clone(),
    };
    let mut status = overlay_setup_import_status(
        &progress,
        setup,
        setup
            .map(|op| op.repo_id.as_str())
            .or_else(|| repo.as_ref().map(|r| r.id.as_str())),
    );
    if setup_import_phase_busy(&live.phase)
        || observed.as_ref().is_some_and(|op| !op.state.is_terminal())
    {
        status["busy"] = true.into();
    }
    if let Some(phase) = historical_phase {
        status["historical_phase"] = serde_json::json!(phase);
    }
    if let Some(reason) = start_blocked_reason {
        status["start_blocked_reason"] = reason.into();
    }
    if let Some(op) = setup {
        status["operation_repository_id"] = op.repo_id.as_str().into();
    }
    if let Some(target) = repo.as_ref().filter(|_| can_start) {
        status["start_repository_id"] = target.id.as_str().into();
        status["start_repository_name"] = target.name.as_str().into();
    }
    status["has_worker_progress"] = has_worker_progress.into();
    status["can_start"] = can_start.into();
    status["can_cancel"] = can_cancel.into();
    Ok(Json(status))
}

#[derive(Deserialize)]
struct CancelImportQuery {
    operation_id: Option<String>,
}

async fn cancel_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<CancelImportQuery>,
) -> Result<Json<ImportActionResponse>, AppError> {
    setup_auth(&state, &headers).await?;
    // A successor cannot install its signal while this guard is held. The
    // database separately compares the requested ID inside its write transaction.
    let mut live = state.import_progress.write().await;
    let owner = match state
        .db
        .observe_setup_import_ownership(&state.config.daemon.data_dir)
        .map_err(import_read_error)?
    {
        SetupImportOwnership::Owned(owner) => Some(owner),
        SetupImportOwnership::Unclaimed => None,
        SetupImportOwnership::Ambiguous => {
            return Ok(action_response(false, AMBIGUOUS_SETUP, None))
        }
    };
    let op = if let Some(owner) = owner {
        // An explicit pointer remains authoritative even if the repository
        // was renamed, reordered or edited since registration.
        Some(owner.operation)
    } else if let Some(repo) = setup_pair(&state).map_err(import_read_error)? {
        let active = state
            .db
            .active_import_operation(&repo.id)
            .map_err(import_read_error)?;
        let observed = match (active, &query.operation_id) {
            (None, Some(_)) => state
                .db
                .latest_import_operation(&repo.id)
                .map_err(import_read_error)?
                .filter(|op| op.state.is_terminal()),
            (active, _) => active,
        };
        if observed
            .as_ref()
            .is_some_and(|op| !is_setup_operation(&state, &repo, op, &live))
        {
            return Ok(action_response(
                false,
                "The selected setup import is not current",
                None,
            ));
        }
        observed
    } else {
        None
    };
    if let Some(op) = op {
        if query.operation_id.as_ref().is_some_and(|id| id != &op.id) {
            return Ok(action_response(
                false,
                "The selected setup import is not current",
                None,
            ));
        }
        let op = if op.state.is_terminal() || op.cancel_requested {
            op
        } else {
            state
                .db
                .request_import_cancel(&op.repo_id, &op.id)
                .map_err(import_write_error)?
        };
        if op.state.is_terminal() {
            return Ok(action_response(
                true,
                "terminal outcome retained; published history is not undone",
                Some(&op),
            ));
        }
        if live.setup_operation_id.as_deref() == Some(&op.id) {
            live.cancel_signal.store(true, Ordering::Release);
        }
        return Ok(action_response(
            true,
            "cancellation durably requested; published history is not undone",
            Some(&op),
        ));
    }
    // Older clients could cancel a pre-journal setup phase. Never use this
    // unbound fallback for a request carrying a durable operation ID.
    if query.operation_id.is_none()
        && live.setup_operation_id.is_none()
        && setup_import_phase_busy(&live.phase)
    {
        live.cancel_requested = true;
        live.cancel_signal.store(true, Ordering::Release);
        Ok(action_response(
            true,
            "Cancellation requested; published history is not undone",
            None,
        ))
    } else {
        Ok(action_response(
            false,
            "No matching setup import is currently running",
            None,
        ))
    }
}

// ---------------------------------------------------------------------------
// Shared import helper
// ---------------------------------------------------------------------------

/// Resolve config, build clients, and spawn the background import task.
/// Used by both `start_import` and `reset_and_reimport`. Caller must already
/// hold `busy_guard` and a durable `import_operation_v1` row, and must keep
/// `SetupPreparationGuard` armed until this returns `Ok` so a failed clone
/// (or any other error before the worker starts) holds the enrolled row.
async fn spawn_import_task(
    state: &Arc<AppState>,
    repo_id: String,
    operation_id: String,
    busy_guard: PairBusyGuard,
    cancel_signal: Arc<AtomicBool>,
    mut config: AppConfig,
) -> Result<(), AppError> {
    config
        .resolve_env_vars()
        .map_err(|e| AppError::Internal(format!("failed to resolve env vars: {}", e)))?;

    // Load secrets from DB
    let db_svn_password = {
        let db = &state.db;
        let conn = db.conn();
        conn.query_row(
            "SELECT value FROM kv_state WHERE key = 'secret_svn_password'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
    };

    // Build clients
    let svn_password = config
        .svn
        .password
        .clone()
        .or(db_svn_password)
        .unwrap_or_default();
    let svn_import_url = reposync_core::svn::operand::configured_branch_url(
        &config.svn.url,
        if config.svn.trunk_path.is_empty() {
            "trunk"
        } else {
            &config.svn.trunk_path
        },
    )
    .map_err(|error| AppError::BadRequest(redact_vcs_error_detail(&error.to_string())))?;
    info!(svn_import_url = %svn_import_url, "SVN import URL");
    let svn_client = SvnClient::new(&svn_import_url, &config.svn.username, &svn_password)
        .with_cancel_signal(cancel_signal.clone());

    // Config remote credentials come only from config/env — never from a managed repo chain.
    let config_git_token = config.github.token.clone();
    let git_repo_path = config.daemon.data_dir.join("git-repo");

    std::fs::create_dir_all(&config.daemon.data_dir)
        .map_err(|e| AppError::Internal(format!("failed to create data dir: {}", e)))?;

    let git_client = if git_repo_path.join(".git").exists() {
        GitClient::new(&git_repo_path)
            .map_err(|e| AppError::Internal(format!("failed to open git repo: {}", e)))?
    } else {
        // A missing/unreachable target must never be replaced with a freshly
        // inited local repository. Leave the enrolled import_operation_v1 row
        // held; do not start the importer.
        let clone_url = config.github.clone_url();
        GitClient::clone_repo(&clone_url, &git_repo_path, config_git_token.as_deref()).map_err(
            |e| {
                AppError::BadRequest(format!(
                    "Git target could not be cloned; import held for inspection: {}",
                    redact_vcs_error_detail(&e.to_string())
                ))
            },
        )?
    };

    reposync_core::git::apply_config_remote_git_credentials(
        &git_client,
        config_git_token.as_deref(),
    )
    .map_err(|e| AppError::Internal(format!("failed to set git credentials: {}", e)))?;

    let git_client = Arc::new(std::sync::Mutex::new(git_client));
    let identity_mapper = IdentityMapper::new(&config.identity)
        .map_err(|e| AppError::Internal(format!("failed to init identity mapper: {}", e)))?;
    let file_policy = FilePolicy::from(&config.sync);
    let import_config = ImportConfig {
        committer_name: "RepoSync".into(),
        committer_email: "reposync@localhost".into(),
        remote_name: "origin".into(),
        branch: config.github.default_branch.clone(),
        push_token: config_git_token,
        message_prefix: None,
        trunk_path: config.svn.trunk_path.clone(),
    };

    let progress = state.import_progress.clone();
    let ws_broadcast = Some(state.ws_broadcast.clone());
    let worker_repo_id = repo_id;
    let worker_operation_id = operation_id;
    let worker_cancel = cancel_signal;

    let worker_state = state.clone();
    tokio::spawn(async move {
        let import_db = &worker_state.db;
        let _busy_guard = busy_guard;
        let mut unpersisted_detail = None;
        let result = match import_db.start_import_operation(&worker_repo_id, &worker_operation_id) {
            Ok(_) => {
                import::run_full_import(
                    // Team sync holds SVN content as SVN stores it, links included.
                    &svn_client.for_team_import(),
                    &git_client,
                    &identity_mapper,
                    import_db,
                    &file_policy,
                    &import_config,
                    import::ImportRunState {
                        progress: progress.clone(),
                        ws_broadcast: ws_broadcast.clone(),
                        repo_id: Some(worker_repo_id.clone()),
                        operation_id: Some(worker_operation_id.clone()),
                        cancel_signal: Some(worker_cancel),
                    },
                )
                .await
            }
            Err(error) => match import_db
                .get_import_operation(&worker_repo_id, &worker_operation_id)
            {
                Ok(Some(op))
                    if matches!(
                        op.state,
                        ImportOperationState::CancelRequested | ImportOperationState::Cancelling
                    ) =>
                {
                    Ok(import::ImportOutcome::Cancelled { commits: 0 })
                }
                _ => Err(error.into()),
            },
        };

        let terminal = match result {
            Ok(import::ImportOutcome::Completed {
                commits,
                svn_rev,
                git_sha,
            }) => {
                match import_db.complete_import_operation(
                    &worker_repo_id,
                    &worker_operation_id,
                    svn_rev,
                    &git_sha,
                ) {
                    Ok(_) => {
                        info!(repo_id = %worker_repo_id, commits, "setup import completed and confirmed");
                        ImportPhase::Completed
                    }
                    Err(e) => {
                        error!(repo_id = %worker_repo_id, error = %e, "setup import finalization failed");
                        let detail = format!("finalization failed: {e}");
                        note_unpersisted_setup_failure(
                            &mut unpersisted_detail,
                            persist_admitted_setup_outcome(
                                import_db,
                                &worker_repo_id,
                                &worker_operation_id,
                                ImportOperationState::ReconciliationRequired,
                                &detail,
                            ),
                        );
                        ImportPhase::Failed
                    }
                }
            }
            Ok(import::ImportOutcome::Cancelled { commits }) => {
                let op = import_db
                    .get_import_operation(&worker_repo_id, &worker_operation_id)
                    .ok()
                    .flatten();
                let uncertain = op.as_ref().is_some_and(|o| o.intended_git_sha.is_some());
                let state = if uncertain {
                    ImportOperationState::ReconciliationRequired
                } else {
                    ImportOperationState::Cancelled
                };
                let detail = format!(
                    "stopped after {commits} local commits; published history is not undone"
                );
                if let Some(missed) = persist_admitted_setup_outcome(
                    import_db,
                    &worker_repo_id,
                    &worker_operation_id,
                    state,
                    &detail,
                ) {
                    error!(repo_id = %worker_repo_id, first_error = %detail, "setup cancel finalization failed");
                    note_unpersisted_setup_failure(&mut unpersisted_detail, Some(missed));
                    ImportPhase::Failed
                } else if uncertain {
                    ImportPhase::Failed
                } else {
                    ImportPhase::Cancelled
                }
            }
            Ok(import::ImportOutcome::ReconciliationRequired { reason, .. }) => {
                note_unpersisted_setup_failure(
                    &mut unpersisted_detail,
                    persist_admitted_setup_outcome(
                        import_db,
                        &worker_repo_id,
                        &worker_operation_id,
                        ImportOperationState::ReconciliationRequired,
                        &reason,
                    ),
                );
                ImportPhase::Failed
            }
            Err(e) => {
                error!(repo_id = %worker_repo_id, error = %e, "setup import failed");
                let detail = format!("import stopped with error; inspect local work: {e:#}");
                note_unpersisted_setup_failure(
                    &mut unpersisted_detail,
                    persist_admitted_setup_outcome(
                        import_db,
                        &worker_repo_id,
                        &worker_operation_id,
                        ImportOperationState::Failed,
                        &detail,
                    ),
                );
                ImportPhase::Failed
            }
        };

        let mut p = progress.write().await;
        p.phase = terminal;
        if let Some(detail) = unpersisted_detail {
            if !p.errors.iter().any(|existing| existing == &detail) {
                p.errors.push(detail);
            }
        }
        p.completed_at = Some(chrono::Utc::now().to_rfc3339());

        if let Err(e) = import_db.persist_import_progress(&p) {
            tracing::warn!("failed to persist final import progress: {}", e);
        }

        if let Some(ref sender) = ws_broadcast {
            let json = serde_json::json!({
                "type": "import_progress",
                "phase": format!("{:?}", p.phase).to_lowercase(),
                "current_rev": p.current_rev,
                "total_revs": p.total_revs,
                "commits_created": p.commits_created,
            });
            let _ = sender.send(json.to_string());
        }
    });

    Ok(())
}

// ---------------------------------------------------------------------------
// Reset & Reimport
// ---------------------------------------------------------------------------

async fn reset_and_reimport(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<Json<ImportActionResponse>, AppError> {
    // Admin only
    let (user_id, role) = validate_session_with_role(
        &state,
        headers.get("authorization").and_then(|v| v.to_str().ok()),
    )
    .await?;
    if role != "admin" {
        return Err(AppError::Forbidden("admin access required".into()));
    }

    let repo = setup_repository(&state)?;
    // Reserve the shared checkout before inspecting holds or performing any
    // preparation. Keep both guards through terminal worker cleanup.
    let reservation = reposync_core::busy::try_acquire_pair(&repo.id, &setup_workdir_key(&state));
    match state
        .db
        .observe_setup_import_ownership(&state.config.daemon.data_dir)
        .map_err(import_read_error)?
    {
        SetupImportOwnership::Ambiguous => {
            return Ok(action_response(false, AMBIGUOUS_SETUP, None))
        }
        SetupImportOwnership::Owned(owner) if owner.blocks_admission() => {
            return Ok(action_response(
                false,
                "setup import is active or held; inspect or cancel before reset",
                Some(&owner.operation),
            ))
        }
        _ => {}
    }
    if let Some(op) = state
        .db
        .active_import_operation(&repo.id)
        .map_err(import_read_error)?
    {
        return Ok(action_response(
            false,
            "import is active or held; inspect or cancel before reset",
            Some(&op),
        ));
    }
    let Some(busy_guard) = reservation else {
        return Ok(action_response(
            false,
            "Another writer is using the setup checkout or repository",
            None,
        ));
    };
    if setup_import_phase_busy(&state.import_progress.read().await.phase) {
        return Ok(action_response(false, "An import is already running", None));
    }
    let mut config = setup_config(&state)?;
    if !target_matches(&state, &repo, &config)? {
        return Ok(action_response(false, TARGET_MISMATCH, None));
    }
    // Set phase to Connecting immediately — this pauses the scheduler
    {
        let mut p = state.import_progress.write().await;
        *p = ImportProgress::default();
        p.phase = ImportPhase::Connecting;
        p.started_at = Some(chrono::Utc::now().to_rfc3339());
        p.push_log("[info] Reset & Reimport: starting...".into());
    }

    // Load config to find paths and git remote info
    config
        .resolve_env_vars()
        .map_err(|e| AppError::Internal(format!("failed to resolve env vars: {}", e)))?;

    let git_repo_path = config.daemon.data_dir.join("git-repo");
    let git_token = {
        let db = &state.db;
        config
            .github
            .token
            .clone()
            .or_else(|| {
                db.conn()
                    .query_row(
                        "SELECT value FROM kv_state WHERE key = 'secret_git_token'",
                        [],
                        |row| row.get(0),
                    )
                    .ok()
            })
            .unwrap_or_default()
    };

    // 1. Wipe local git repo
    {
        let mut p = state.import_progress.write().await;
        p.push_log("[info] Deleting local git repository...".into());
    }
    if git_repo_path.exists() {
        std::fs::remove_dir_all(&git_repo_path)
            .map_err(|e| AppError::Internal(format!("failed to delete git repo: {}", e)))?;
    }
    info!("deleted local git repo at {}", git_repo_path.display());

    // 2. Create fresh empty repo and force-push to remote
    {
        let mut p = state.import_progress.write().await;
        p.push_log("[info] Creating empty git repository and resetting remote...".into());
    }
    std::fs::create_dir_all(&git_repo_path)
        .map_err(|e| AppError::Internal(format!("mkdir failed: {}", e)))?;
    let branch = &config.github.default_branch;
    let clean_remote_url = config.github.clone_url();

    // git init + empty commit + force push (credentials via env, never in argv)
    let init_cmds: [&[&str]; 3] = [
        &["init", "--initial-branch", branch],
        &[
            "commit",
            "--allow-empty",
            "-m",
            "Reset for full SVN reimport",
        ],
        &["remote", "add", "origin", clean_remote_url.as_str()],
    ];
    for args in &init_cmds {
        let output = std::process::Command::new("git")
            .args(*args)
            .current_dir(&git_repo_path)
            .output()
            .map_err(|e| AppError::Internal(format!("git {} failed: {}", args[0], e)))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // git init may fail with --initial-branch on older git, retry without
            if args[0] == "init" {
                let _ = std::process::Command::new("git")
                    .args(["init"])
                    .current_dir(&git_repo_path)
                    .output();
            } else {
                let msg = format!(
                    "git {} failed: {}",
                    args[0],
                    reposync_core::errors::redact_vcs_error_detail(&stderr)
                );
                let mut p = state.import_progress.write().await;
                p.phase = ImportPhase::Failed;
                p.push_log(format!("[error] {}", msg));
                return Ok(action_response(false, msg, None));
            }
        }
    }
    let mut push = std::process::Command::new("git");
    push.args(["push", "--force", "origin", branch])
        .current_dir(&git_repo_path);
    reposync_core::git::subprocess_auth::apply_git_http_auth_optional(
        &mut push,
        reposync_core::git::GitHttpAuth::for_workdir_push_remote(
            &git_repo_path,
            "origin",
            Some(&git_token),
        )
        .as_ref(),
    );
    let push_output = push
        .output()
        .map_err(|e| AppError::Internal(format!("git push failed: {}", e)))?;
    if !push_output.status.success() {
        let stderr = String::from_utf8_lossy(&push_output.stderr);
        let msg = format!(
            "git push failed: {}",
            reposync_core::errors::redact_vcs_error_detail(&stderr)
        );
        let mut p = state.import_progress.write().await;
        p.phase = ImportPhase::Failed;
        p.push_log(format!("[error] {}", msg));
        return Ok(action_response(false, msg, None));
    }
    info!("force-pushed empty commit to remote");

    // 3. Clear DB sync data
    {
        let mut p = state.import_progress.write().await;
        p.push_log("[info] Clearing sync data from database...".into());
    }
    state
        .db
        .clear_sync_data()
        .map_err(|e| AppError::Internal(format!("failed to clear sync data: {}", e)))?;

    // 4. Delete the git repo again so spawn_import_task can create it fresh
    //    (it expects either .git to exist or not — we need a clean state)
    std::fs::remove_dir_all(&git_repo_path).ok();

    // 5. Enroll a durable operation after destructive prep, then spawn.
    let request_id = format!("setup-reset-{}", Uuid::new_v4());
    let operation = state
        .db
        .create_setup_import_operation(&repo, &user_id, &request_id, &config.daemon.data_dir)
        .map_err(import_write_error)?;
    let operation_id = operation.id.clone();
    let mut preparation_guard = SetupPreparationGuard {
        db: &state.db,
        repo_id: repo.id.clone(),
        operation_id: operation_id.clone(),
        armed: true,
    };
    let signal = {
        let mut p = state.import_progress.write().await;
        p.setup_operation_id = Some(operation_id.clone());
        p.phase = ImportPhase::Importing;
        p.push_log("[info] Starting full SVN import from revision 0...".into());
        p.cancel_signal.clone()
    };

    if let Err(e) = spawn_import_task(
        &state,
        repo.id.clone(),
        operation_id.clone(),
        busy_guard,
        signal,
        config,
    )
    .await
    {
        {
            let mut p = state.import_progress.write().await;
            p.phase = ImportPhase::Failed;
            p.completed_at = Some(chrono::Utc::now().to_rfc3339());
            p.push_log("[error] setup import preparation failed".into());
        }
        preparation_guard.finalize_preparation_hold()?;
        return Err(e);
    }
    preparation_guard.disarm();

    Ok(Json(ImportActionResponse {
        ok: true,
        message: "Reset and reimport started".into(),
        operation_id: Some(operation_id),
        lifecycle: Some(ImportOperationState::Queued),
    }))
}

#[cfg(test)]
mod setup_import_failure_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::apply_setup_import_failure_evidence;
    use super::spawn_import_task;
    use crate::AppState;
    use reposync_core::config::AppConfig;
    use reposync_core::db::import_operations::ImportOperationState;
    use reposync_core::db::Database;
    use reposync_core::git::GitClient;
    use reposync_core::identity::IdentityMapper;
    use reposync_core::import::ImportProgress;
    use reposync_core::models::Repository;
    use reposync_core::svn::SvnClient;
    use reposync_core::sync_engine::SyncEngine;

    fn app_error_text(error: crate::api::status::AppError) -> String {
        match error {
            crate::api::status::AppError::BadRequest(message)
            | crate::api::status::AppError::NotFound(message)
            | crate::api::status::AppError::Unauthorized(message)
            | crate::api::status::AppError::Forbidden(message)
            | crate::api::status::AppError::Conflict(message)
            | crate::api::status::AppError::Internal(message) => message,
        }
    }

    struct OpenSubscriber {
        opens: Arc<AtomicUsize>,
    }

    impl tracing::Subscriber for OpenSubscriber {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            metadata.target() == "reposync_core::db"
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = MessageVisitor { message: None };
            event.record(&mut visitor);
            if visitor
                .message
                .as_deref()
                .is_some_and(|message| message.contains("opening database"))
            {
                self.opens.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    struct MessageVisitor {
        message: Option<String>,
    }

    impl tracing::field::Visit for MessageVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.message = Some(format!("{value:?}"));
            }
        }
    }

    #[test]
    fn empty_durable_detail_keeps_the_first_setup_failure() {
        let mut object = serde_json::Map::new();
        object.insert("lifecycle".into(), serde_json::json!("queued"));
        apply_setup_import_failure_evidence(
            &mut object,
            None,
            &["import stopped with error; inspect local work: setup first".into()],
        );
        assert_eq!(object["lifecycle"], "queued");
        assert_eq!(
            object["outcome_detail"],
            "import stopped with error; inspect local work: setup first"
        );
        assert_eq!(object["error"], object["outcome_detail"]);
    }

    #[test]
    fn durable_setup_detail_is_not_replaced() {
        let mut object = serde_json::Map::new();
        apply_setup_import_failure_evidence(
            &mut object,
            Some("import stopped with error; inspect local work: setup first"),
            &["database error: database is locked".into()],
        );
        assert_eq!(
            object["outcome_detail"],
            "import stopped with error; inspect local work: setup first"
        );
        assert!(object.get("error").is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn setup_worker_reuses_admitted_database_when_cancel_persists() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("reposync.db");
        let db = Database::new(&db_path).unwrap();
        db.initialize().unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db.insert_repository(&Repository {
            id: "setup-repo".into(),
            name: "setup".into(),
            svn_url: "file:///nonexistent".into(),
            svn_branch: "trunk".into(),
            svn_username: "fixture".into(),
            git_provider: "gitea".into(),
            git_api_url: "file:///nonexistent".into(),
            git_repo: "local/setup".into(),
            git_branch: "main".into(),
            sync_mode: "team".into(),
            poll_interval_secs: 30,
            lfs_threshold_mb: 0,
            auto_merge: false,
            enabled: false,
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
        })
        .unwrap();
        let operation = db
            .create_import_operation("setup-repo", "setup-wizard", "request", "fingerprint")
            .unwrap();
        db.request_import_cancel("setup-repo", &operation.id)
            .unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[daemon]\ndata_dir = \"{}\"\n[svn]\nurl = \"file:///nonexistent\"\nusername = \"fixture\"\n[github]\nrepo = \"local/setup\"\n",
                dir.path().display()
            ),
        )
        .unwrap();
        let config = AppConfig::load_from_file(&config_path).unwrap();
        let git_repo = dir.path().join("git-repo");
        std::fs::create_dir_all(&git_repo).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init"])
            .current_dir(&git_repo)
            .status()
            .unwrap()
            .success());
        let dummy = dir.path().join("dummy-git");
        std::fs::create_dir_all(&dummy).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init"])
            .current_dir(&dummy)
            .status()
            .unwrap()
            .success());
        let engine = SyncEngine::new(
            config.clone(),
            Database::in_memory().unwrap(),
            SvnClient::new("file:///nonexistent", "fixture", ""),
            GitClient::new(&dummy).unwrap(),
            Arc::new(
                IdentityMapper::new(&reposync_core::config::IdentityConfig::default()).unwrap(),
            ),
        );
        let (trigger, _rx) = tokio::sync::mpsc::channel(1);
        let (ws, _) = tokio::sync::broadcast::channel(1);
        let state = Arc::new(AppState {
            db,
            sync_engine: Arc::new(engine),
            config,
            sync_trigger: trigger,
            ws_broadcast: ws,
            sessions: tokio::sync::RwLock::new(std::collections::HashMap::new()),
            import_progress: Arc::new(tokio::sync::RwLock::new(ImportProgress::default())),
            config_path,
            prev_net_snapshot: std::sync::Mutex::new(None),
            repo_import_progress: tokio::sync::RwLock::new(std::collections::HashMap::new()),
            login_attempts: std::sync::Mutex::new(std::collections::HashMap::new()),
            import_handles: tokio::sync::Mutex::new(Vec::new()),
            scheduler_service: std::sync::Mutex::new(crate::SchedulerServiceState::running()),
        });
        let opens = Arc::new(AtomicUsize::new(0));
        let _tracing = tracing::subscriber::set_default(OpenSubscriber {
            opens: opens.clone(),
        });
        let busy =
            reposync_core::busy::try_acquire_pair("setup-repo", &super::setup_workdir_key(&state))
                .unwrap();
        if let Err(error) = spawn_import_task(
            &state,
            "setup-repo".into(),
            operation.id.clone(),
            busy,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            super::setup_config(&state).unwrap_or_else(|error| panic!("{}", app_error_text(error))),
        )
        .await
        {
            panic!(
                "setup import worker was not started: {}",
                app_error_text(error)
            );
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let stored = loop {
            let current = state
                .db
                .get_import_operation("setup-repo", &operation.id)
                .unwrap()
                .unwrap();
            if current.state == ImportOperationState::Cancelled {
                break current;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "setup worker did not persist cancellation on the admitted database: {:?}",
                current.state
            );
            tokio::task::yield_now().await;
        };
        assert_eq!(
            stored.outcome_detail.as_deref(),
            Some("stopped after 0 local commits; published history is not undone")
        );
        assert_eq!(
            opens.load(Ordering::SeqCst),
            0,
            "failure persistence must reuse the admitted database instead of opening another"
        );
    }
}
