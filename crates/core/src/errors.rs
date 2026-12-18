//! Comprehensive error types for the RepoSync core library.
//!
//! Each subsystem has its own error type derived with `thiserror`, and a
//! top-level [`CoreError`] enum unifies them all for callers that want a
//! single error type.

use thiserror::Error;

// ---------------------------------------------------------------------------
// Top-level error
// ---------------------------------------------------------------------------

/// Unified error type for the entire core library.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error(transparent)]
    Svn(#[from] SvnError),

    #[error(transparent)]
    Git(#[from] GitError),

    #[error(transparent)]
    GitHub(#[from] GitHubError),

    #[error(transparent)]
    Sync(#[from] SyncError),

    #[error(transparent)]
    Conflict(#[from] ConflictError),

    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Database(#[from] DatabaseError),

    #[error(transparent)]
    Identity(#[from] IdentityError),

    #[error(transparent)]
    Notification(#[from] NotificationError),
}

// ---------------------------------------------------------------------------
// SVN errors
// ---------------------------------------------------------------------------

/// Errors from SVN CLI operations.
#[derive(Debug, Error)]
pub enum SvnError {
    /// The `svn` binary was not found on `$PATH`.
    #[error("svn binary not found: {0}")]
    BinaryNotFound(String),

    /// An `svn` command exited with a non-zero status.
    #[error("svn command failed (exit {exit_code}): {stderr}")]
    CommandFailed { exit_code: i32, stderr: String },

    /// An otherwise successful log command omitted required evidence.
    /// The revision is unknown when the reply ended before its header.
    #[error("incomplete SVN log entry (revision {revision:?}, missing {missing}, {paths_seen} paths observed)")]
    IncompleteLogEntry {
        revision: Option<i64>,
        missing: &'static str,
        paths_seen: usize,
        raw_excerpt: String,
        complete_prefix: Vec<crate::svn::SvnLogEntry>,
    },

    /// Could not parse the XML output produced by `svn`.
    #[error("failed to parse svn XML output: {0}")]
    XmlParseError(String),

    /// A pair-refresh lineage precondition is permanently unproved.
    #[error("SVN lineage refused ({reason}): {detail}")]
    LineageRefused { reason: String, detail: String },

    /// An authentication problem with the SVN server.
    #[error("svn authentication failed for user '{username}': {detail}")]
    AuthenticationFailed { username: String, detail: String },

    /// The requested revision does not exist.
    #[error("svn revision {0} not found")]
    RevisionNotFound(i64),

    /// SVN commit returned success but nothing was committed (working copy clean).
    #[error("nothing to commit")]
    NothingToCommit,

    /// A checkout / working-copy operation failed.
    #[error("svn working copy error at '{path}': {detail}")]
    WorkingCopyError { path: String, detail: String },

    /// Network / connectivity issue.
    #[error("svn network error: {0}")]
    NetworkError(String),

    /// Generic I/O wrapper.
    #[error("svn I/O error: {0}")]
    IoError(#[from] std::io::Error),
}

impl SvnError {
    /// Returns true if this error is permanent and should NOT be retried.
    /// Permanent errors include: authentication failures, access denied by
    /// server hooks, and missing binaries.
    pub fn is_permanent(&self) -> bool {
        match self {
            SvnError::IncompleteLogEntry { .. } => false,
            SvnError::AuthenticationFailed { .. } => true,
            SvnError::BinaryNotFound(_) => true,
            SvnError::LineageRefused { .. } => true,
            SvnError::CommandFailed { stderr, .. } => {
                stderr.contains("E195023")   // forbidden by pre-commit hook
                    || stderr.contains("E175013") // access denied
                    || stderr.contains("E170001") // authentication failed
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Git errors
// ---------------------------------------------------------------------------

/// Errors from local Git (git2) operations.
#[derive(Debug, Error)]
pub enum GitError {
    /// An explicit managed-chain revocation forbids starting a clone.
    #[error("git credentials explicitly revoked; refusing fresh clone")]
    CredentialsRevoked,

    /// The repository path does not exist or is not a git repo.
    #[error("git repository not found at '{0}'")]
    RepositoryNotFound(String),

    /// A `git2` library error.
    #[error("git2 error: {0}")]
    Git2Error(#[from] git2::Error),

    /// A ref (branch, tag, SHA) could not be resolved.
    #[error("git ref not found: {0}")]
    RefNotFound(String),

    /// Push was rejected (e.g. non-fast-forward).
    #[error("git push rejected for branch '{branch}': {detail}")]
    PushRejected { branch: String, detail: String },

    /// Merge conflict detected during a local merge.
    #[error("git merge conflict: {0}")]
    MergeConflict(String),

    /// Failed to apply a diff / patch.
    #[error("git apply failed: {0}")]
    ApplyFailed(String),

    /// Pending history is a merge DAG, overflow, or unproven range.
    #[error("unsupported git history ({reason}): {detail}")]
    UnsupportedHistory { reason: String, detail: String },

    /// Generic I/O wrapper.
    #[error("git I/O error: {0}")]
    IoError(#[from] std::io::Error),
}

impl GitError {
    /// Returns true if this error is permanent and should NOT be retried.
    pub fn is_permanent(&self) -> bool {
        match self {
            GitError::PushRejected { detail, .. } => {
                // Non-fast-forward is transient — auto-resolves on retry
                // after the next pull incorporates remote changes.
                if detail.contains("non-fast-forward") {
                    return false;
                }
                // Large file rejection or pre-receive hook rejection
                detail.contains("pre-receive hook declined")
                    || detail.contains("exceeds GitHub")
                    || detail.contains("GH001")
            }
            GitError::UnsupportedHistory { .. } | GitError::CredentialsRevoked => true,
            _ => false,
        }
    }
}

/// Sanitize sensitive tokens from error messages before displaying to users.
/// Removes embedded credentials in Git/SVN remote URLs and known token patterns.
pub fn sanitize_error_message(msg: &str) -> String {
    let mut result = msg.to_string();

    // Redact x-access-token:TOKEN@ patterns in URLs.
    // Replace the token part only (between ":" and "@") to avoid
    // re-matching the replacement text in the while loop.
    {
        let mut search_from = 0;
        while let Some(pos) = result[search_from..].find("x-access-token:") {
            let start = search_from + pos;
            let after_prefix = start + "x-access-token:".len();
            if let Some(at_offset) = result[after_prefix..].find('@') {
                let at_pos = after_prefix + at_offset;
                result.replace_range(after_prefix..at_pos, "[REDACTED]");
                search_from = after_prefix + "[REDACTED]".len() + 1; // skip past the @
            } else {
                break;
            }
        }
    }

    // Redact GitHub tokens (ghp_, gho_, ghs_, ghu_, ghr_, github_pat_)
    for prefix in &["ghp_", "gho_", "ghs_", "ghu_", "ghr_", "github_pat_"] {
        while let Some(start) = result.find(prefix) {
            let token_end = result[start..]
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .map(|i| start + i)
                .unwrap_or(result.len());
            result.replace_range(start..token_end, "[REDACTED_TOKEN]");
        }
    }

    result = redact_authorization_headers(&result);
    redact_url_userinfo(&result)
}

fn redact_authorization_headers(msg: &str) -> String {
    let mut result = msg.to_string();
    for marker in [
        "Authorization: Basic ",
        "Authorization: Bearer ",
        "authorization: basic ",
        "authorization: bearer ",
    ] {
        let mut search_from = 0;
        while let Some(pos) = result[search_from..].find(marker) {
            let start = search_from + pos + marker.len();
            let end = result[start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ')' || c == ']')
                .map(|i| start + i)
                .unwrap_or(result.len());
            result.replace_range(start..end, "[REDACTED]");
            search_from = start + "[REDACTED]".len();
        }
    }
    result
}

fn userinfo_should_redact(userinfo: &str) -> bool {
    if userinfo.starts_with("x-access-token:") || userinfo.contains("[REDACTED]") {
        return false;
    }
    let decoded = userinfo.replace("%3A", ":").replace("%3a", ":");
    if decoded.contains(':') || decoded.contains("oauth2") {
        return true;
    }
    for prefix in [
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "ghr_",
        "github_pat_",
        "x-access-token",
    ] {
        if decoded.starts_with(prefix) {
            return true;
        }
    }
    false
}

/// Redact userinfo (`user:pass@`) from remote URLs in error text.
pub fn redact_url_userinfo(msg: &str) -> String {
    let mut result = msg.to_string();
    for scheme in ["https://", "http://", "svn+ssh://", "svn://", "ssh://"] {
        let mut search_from = 0;
        while let Some(pos) = result[search_from..].find(scheme) {
            let start = search_from + pos + scheme.len();
            let rest = &result[start..];
            let end_host = rest.find(&['/', '?', '#'][..]).unwrap_or(rest.len());
            let authority = &rest[..end_host];
            if let Some(at) = authority.find('@') {
                let userinfo = &authority[..at];
                if userinfo_should_redact(userinfo) {
                    let redacted = format!("{scheme}[REDACTED]@");
                    result.replace_range(search_from + pos..start + at + 1, &redacted);
                    search_from = search_from + pos + redacted.len();
                    continue;
                }
            }
            search_from = start + end_host;
        }
    }
    result
}

/// Shared redaction for git/svn stderr and operation detail persisted or returned to clients.
pub fn redact_vcs_error_detail(msg: &str) -> String {
    sanitize_error_message(msg)
}

// ---------------------------------------------------------------------------
// GitHub API errors
// ---------------------------------------------------------------------------

/// Errors from GitHub REST API interactions.
#[derive(Debug, Error)]
pub enum GitHubError {
    /// HTTP-level transport error (network, TLS, etc.).
    #[error("GitHub HTTP error: {0}")]
    HttpError(#[from] reqwest::Error),

    /// The API returned a non-success status code.
    #[error("GitHub API error (HTTP {status}): {body}")]
    ApiError { status: u16, body: String },

    /// The provider has more closed PR pages than the client can qualify.
    #[error("incomplete pull-request discovery: additional pages remain after the 10-page limit")]
    IncompletePrDiscovery,
    /// The provider returned only a prefix of the PR's commits.
    #[error("incomplete commit list for PR #{pr_number}: additional provider pages are required")]
    IncompletePrCommitList { pr_number: u64 },
    /// Authentication token is missing or invalid.
    #[error("GitHub authentication failed: {0}")]
    AuthenticationFailed(String),

    /// Rate limit exceeded.
    #[error("GitHub rate limit exceeded, resets at {reset_at}")]
    RateLimited { reset_at: String },

    /// Webhook signature verification failed.
    #[error("webhook signature verification failed")]
    WebhookSignatureInvalid,

    /// JSON deserialization failure.
    #[error("GitHub response parse error: {0}")]
    ParseError(String),
}

// ---------------------------------------------------------------------------
// Sync engine errors
// ---------------------------------------------------------------------------

/// Errors from the bidirectional synchronization engine.
#[derive(Debug, Error)]
pub enum SyncError {
    /// Another sync cycle is already running.
    #[error("sync already in progress (started at {started_at})")]
    AlreadyRunning { started_at: String },

    /// A repository-scoped team history inspection refused unsafe replay.
    #[error("team history reconciliation required ({reason}): {detail}")]
    HistoryBlocked { reason: String, detail: String },

    /// One Git→SVN commit is held until explicit remote inspection.
    #[error("git-to-svn commit reconciliation required ({reason}): {detail}")]
    SvnCommitHeld { reason: String, detail: String },

    /// One SVN→Git push is held until explicit remote inspection.
    #[error("svn-to-git push reconciliation required ({reason}): {detail}")]
    GitPushHeld { reason: String, detail: String },

    /// An ordinary team-cycle mapping is held until explicit inspection.
    #[error("team cycle mapping reconciliation required ({reason}): {detail}")]
    CycleMappingHeld { reason: String, detail: String },

    /// The sync detected an unresolvable conflict.
    #[error("unresolvable conflict on '{file_path}': {detail}")]
    UnresolvableConflict { file_path: String, detail: String },

    /// Echo detection failure — unable to determine if a commit is ours.
    #[error("echo detection failed for commit {sha}: {detail}")]
    EchoDetectionFailed { sha: String, detail: String },

    /// A state-machine transition was invalid.
    #[error("invalid sync state transition from {from} to {to}")]
    InvalidStateTransition { from: String, to: String },

    /// Underlying SVN error during sync.
    #[error("sync SVN error: {0}")]
    SvnError(#[from] SvnError),

    /// Underlying Git error during sync.
    #[error("sync Git error: {0}")]
    GitError(#[from] GitError),

    /// Underlying GitHub error during sync.
    #[error("sync GitHub error: {0}")]
    GitHubError(#[from] GitHubError),

    /// Database error during sync.
    #[error("sync database error: {0}")]
    DatabaseError(#[from] DatabaseError),

    /// Identity mapping error during sync.
    #[error("sync identity error: {0}")]
    IdentityError(#[from] IdentityError),
}

impl SyncError {
    /// Returns true if this error is permanent and should NOT be retried.
    pub fn is_permanent(&self) -> bool {
        match self {
            SyncError::SvnError(e) => e.is_permanent(),
            SyncError::GitError(e) => e.is_permanent(),
            SyncError::SvnCommitHeld { .. }
            | SyncError::CycleMappingHeld { .. }
            | SyncError::HistoryBlocked { .. } => true,
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Conflict errors
// ---------------------------------------------------------------------------

/// Errors from the conflict detection / resolution subsystem.
#[derive(Debug, Error)]
pub enum ConflictError {
    /// The requested conflict ID was not found.
    #[error("conflict not found: {0}")]
    NotFound(String),

    /// Attempted to resolve a conflict that is already resolved.
    #[error("conflict {0} is already resolved")]
    AlreadyResolved(String),

    /// The provided resolution content is invalid.
    #[error("invalid resolution for conflict {id}: {detail}")]
    InvalidResolution { id: String, detail: String },

    /// Three-way merge failed.
    #[error("three-way merge failed: {0}")]
    MergeFailed(String),

    /// Database error when persisting conflict data.
    #[error("conflict database error: {0}")]
    DatabaseError(#[from] DatabaseError),
}

// ---------------------------------------------------------------------------
// Configuration errors
// ---------------------------------------------------------------------------

/// Errors from configuration loading and validation.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Config file not found.
    #[error("configuration file not found: {0}")]
    FileNotFound(String),

    /// TOML parse error.
    #[error("configuration parse error: {0}")]
    ParseError(String),

    /// A required environment variable is not set.
    #[error(
        "required environment variable '{var}' is not set (referenced by config field '{field}')"
    )]
    EnvVarMissing { var: String, field: String },

    /// A config value is invalid.
    #[error("invalid configuration value for '{field}': {detail}")]
    InvalidValue { field: String, detail: String },

    /// Generic I/O error reading the config file.
    #[error("configuration I/O error: {0}")]
    IoError(#[from] std::io::Error),
}

// ---------------------------------------------------------------------------
// Database errors
// ---------------------------------------------------------------------------

/// Errors from the SQLite persistence layer.
#[derive(Debug, Error)]
pub enum DatabaseError {
    /// Underlying rusqlite error.
    #[error("database error: {0}")]
    SqliteError(#[from] rusqlite::Error),

    /// A migration failed.
    #[error("database migration failed (version {version}): {detail}")]
    MigrationFailed { version: u32, detail: String },

    /// The on-disk schema is newer than this executable.
    #[error("unsupported database schema version {found}; this executable supports {supported}")]
    UnsupportedSchema { found: u32, supported: u32 },

    /// Another process already owns this data directory via `reposync.lock`.
    #[error("{0}")]
    DataDirInUse(String),

    /// A durable writer-fence lease is held by another host or epoch.
    #[error("{0}")]
    WriterFenced(String),

    /// The import journal still holds this registration.
    #[error("repository has active or unresolved import work")]
    ImportBlocksDisable,

    /// The registration no longer identifies the target a managed import inspected.
    #[error(
        "repository import target changed before admission; review the current settings and retry"
    )]
    ImportTargetChanged,

    /// A record was not found.
    #[error("{entity} not found: {id}")]
    NotFound { entity: String, id: String },

    /// Generic I/O error (e.g. file permissions).
    #[error("database I/O error: {0}")]
    IoError(#[from] std::io::Error),

    /// Generic error with a descriptive message.
    #[error("{0}")]
    Other(String),
}

// ---------------------------------------------------------------------------
// Identity errors
// ---------------------------------------------------------------------------

/// Errors from the identity mapping subsystem.
#[derive(Debug, Error)]
pub enum IdentityError {
    /// The mapping file could not be loaded.
    #[error("identity mapping file error at '{path}': {detail}")]
    MappingFileError { path: String, detail: String },

    /// No mapping exists for the given SVN user.
    #[error("no git identity mapping for svn user '{0}'")]
    SvnUserNotFound(String),

    /// No mapping exists for the given Git identity.
    #[error("no svn user mapping for git identity '{name} <{email}>'")]
    GitIdentityNotFound { name: String, email: String },

    /// LDAP connection or query error.
    #[error("LDAP error: {0}")]
    LdapError(String),

    /// TOML parse error when reading the mapping file.
    #[error("identity mapping parse error: {0}")]
    ParseError(String),

    /// Generic I/O error.
    #[error("identity I/O error: {0}")]
    IoError(#[from] std::io::Error),
}

// ---------------------------------------------------------------------------
// Notification errors
// ---------------------------------------------------------------------------

/// Errors from the notification subsystem (Slack, email).
#[derive(Debug, Error)]
pub enum NotificationError {
    /// Slack webhook delivery failed.
    #[error("Slack notification failed: {0}")]
    SlackError(String),

    /// Email delivery failed.
    #[error("email notification failed: {0}")]
    EmailError(String),

    /// HTTP error during notification delivery.
    #[error("notification HTTP error: {0}")]
    HttpError(#[from] reqwest::Error),

    /// All notification channels failed.
    #[error("all notification channels failed: {0}")]
    AllChannelsFailed(String),
}

// ---------------------------------------------------------------------------
// Convenience conversions
// ---------------------------------------------------------------------------

// CoreError implements `std::error::Error` via `thiserror`, which means
// `anyhow::Error: From<CoreError>` is already provided by the blanket impl
// in `anyhow`. No manual `From` impl is needed.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display_messages() {
        let err = SvnError::RevisionNotFound(42);
        assert_eq!(err.to_string(), "svn revision 42 not found");

        let err = GitError::RepositoryNotFound("/tmp/repo".into());
        assert_eq!(err.to_string(), "git repository not found at '/tmp/repo'");

        let err = GitHubError::RateLimited {
            reset_at: "2025-01-01T00:00:00Z".into(),
        };
        assert!(err.to_string().contains("rate limit"));

        let err = ConfigError::EnvVarMissing {
            var: "SVN_PASSWORD".into(),
            field: "svn.password_env".into(),
        };
        assert!(err.to_string().contains("SVN_PASSWORD"));
    }

    #[test]
    fn test_core_error_from_subsystem() {
        let svn_err = SvnError::RevisionNotFound(1);
        let core_err: CoreError = svn_err.into();
        assert!(matches!(core_err, CoreError::Svn(_)));

        let db_err = DatabaseError::NotFound {
            entity: "commit".into(),
            id: "abc".into(),
        };
        let core_err: CoreError = CoreError::Database(db_err);
        assert!(matches!(core_err, CoreError::Database(_)));
    }

    // ---- is_permanent() tests ----

    #[test]
    fn test_svn_error_auth_failed_is_permanent() {
        let err = SvnError::AuthenticationFailed {
            username: "user".into(),
            detail: "bad password".into(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn test_svn_error_binary_not_found_is_permanent() {
        let err = SvnError::BinaryNotFound("svn".into());
        assert!(err.is_permanent());
    }

    #[test]
    fn test_svn_error_forbidden_by_hook_is_permanent() {
        let err = SvnError::CommandFailed {
            exit_code: 1,
            stderr: "svn: E195023: Changing file is forbidden by the server".into(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn test_svn_error_access_denied_is_permanent() {
        let err = SvnError::CommandFailed {
            exit_code: 1,
            stderr: "svn: E175013: Access denied".into(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn test_svn_error_auth_code_is_permanent() {
        let err = SvnError::CommandFailed {
            exit_code: 1,
            stderr: "svn: E170001: Authentication failed".into(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn test_svn_error_generic_command_failure_not_permanent() {
        let err = SvnError::CommandFailed {
            exit_code: 1,
            stderr: "svn: E200015: some other error".into(),
        };
        assert!(!err.is_permanent());
    }

    #[test]
    fn test_svn_error_network_not_permanent() {
        let err = SvnError::NetworkError("connection timeout".into());
        assert!(!err.is_permanent());
    }

    #[test]
    fn test_git_error_push_rejected_hook_is_permanent() {
        let err = GitError::PushRejected {
            branch: "main".into(),
            detail: "remote rejected: pre-receive hook declined".into(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn test_git_error_push_rejected_size_is_permanent() {
        let err = GitError::PushRejected {
            branch: "main".into(),
            detail: "file exceeds GitHub Enterprise file size limit".into(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn test_git_error_push_rejected_gh001_is_permanent() {
        let err = GitError::PushRejected {
            branch: "main".into(),
            detail: "GH001: Large files detected".into(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn test_git_error_push_rejected_generic_not_permanent() {
        let err = GitError::PushRejected {
            branch: "main".into(),
            detail: "non-fast-forward".into(),
        };
        assert!(!err.is_permanent());
    }

    #[test]
    fn test_git_error_other_not_permanent() {
        let err = GitError::RefNotFound("main".into());
        assert!(!err.is_permanent());
    }

    #[test]
    fn test_git_error_unsupported_history_is_permanent() {
        let err = GitError::UnsupportedHistory {
            reason: "unsupported_merge_dag".into(),
            detail: "pending Git history contains a merge commit".into(),
        };
        assert!(err.is_permanent());
    }

    #[test]
    fn test_sync_error_delegates_to_svn() {
        let svn_err = SvnError::AuthenticationFailed {
            username: "u".into(),
            detail: "d".into(),
        };
        let sync_err = SyncError::SvnError(svn_err);
        assert!(sync_err.is_permanent());
    }

    #[test]
    fn test_sync_error_delegates_to_git() {
        let git_err = GitError::PushRejected {
            branch: "main".into(),
            detail: "pre-receive hook declined".into(),
        };
        let sync_err = SyncError::GitError(git_err);
        assert!(sync_err.is_permanent());
    }

    #[test]
    fn test_sync_error_already_running_not_permanent() {
        let err = SyncError::AlreadyRunning {
            started_at: "2026-01-01".into(),
        };
        assert!(!err.is_permanent());
    }

    // ---- sanitize_error_message() tests ----

    #[test]
    fn test_sanitize_github_token() {
        let msg = "auth failed with ghp_ABC123DEF456";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("ghp_ABC123DEF456"));
        assert!(result.contains("[REDACTED_TOKEN]"));
    }

    #[test]
    fn test_sanitize_gho_token() {
        let msg = "token gho_XYZ789 is invalid";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("gho_XYZ789"));
        assert!(result.contains("[REDACTED_TOKEN]"));
    }

    #[test]
    fn test_sanitize_access_token_url() {
        let msg = "push to https://x-access-token:ghp_SECRET123@github.com/repo.git failed";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("ghp_SECRET123"));
        assert!(result.contains("x-access-token:[REDACTED]@"));
    }

    #[test]
    fn test_sanitize_no_tokens_unchanged() {
        let msg = "normal error message with no sensitive data";
        let result = sanitize_error_message(msg);
        assert_eq!(result, msg);
    }

    #[test]
    fn test_sanitize_empty_string() {
        assert_eq!(sanitize_error_message(""), "");
    }

    #[test]
    fn test_sanitize_multiple_tokens() {
        let msg = "token1=ghp_AAA token2=gho_BBB";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("ghp_AAA"));
        assert!(!result.contains("gho_BBB"));
    }

    #[test]
    fn test_sanitize_ghs_token() {
        let msg = "bad ghs_ABC123DEF";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("ghs_ABC123DEF"));
    }

    #[test]
    fn test_sanitize_svn_ssh_userinfo() {
        let msg = "svn: E170001: svn+ssh://user:secret@svn.example/repo";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("secret"));
        assert!(result.contains("svn+ssh://[REDACTED]@"));
    }

    #[test]
    fn test_sanitize_https_user_only_token_user() {
        let msg = "fatal: https://ghp_onlyuser@github.com/o/r.git";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("ghp_onlyuser"));
        assert!(
            result.contains("https://[REDACTED]@") || result.contains("https://[REDACTED_TOKEN]@")
        );
    }

    #[test]
    fn test_sanitize_percent_encoded_colon_userinfo() {
        let msg = "err https://x-access-token%3Aghp_embedded@host/x";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("ghp_embedded"));
    }

    #[test]
    fn test_sanitize_authorization_basic_header() {
        let msg = "HTTP 401 Authorization: Basic dXNlcjpzZWNyZXQ= failed";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("dXNlcjpzZWNyZXQ"));
        assert!(result.contains("Authorization: Basic [REDACTED]"));
    }

    #[test]
    fn test_sanitize_authorization_bearer_header() {
        let msg = "denied Authorization: Bearer ghu_leaked_token extra";
        let result = sanitize_error_message(msg);
        assert!(!result.contains("ghu_leaked_token"));
    }
}
