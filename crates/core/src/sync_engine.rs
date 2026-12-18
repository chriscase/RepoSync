//! Bidirectional SVN <-> Git synchronization engine.
//!
//! The [`SyncEngine`] is the heart of RepoSync. It implements a state machine
//! that orchestrates each sync cycle:
//!
//! 1. Fetch new SVN revisions since the last watermark.
//! 2. Fetch new Git commits since the last watermark.
//! 3. Detect conflicts between overlapping changes.
//! 4. If no conflicts (or auto-merge succeeds), apply changes in both directions.
//! 5. Update watermarks, commit map, and audit log.
//!
//! A lock mechanism prevents concurrent sync cycles.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

mod conflict_apply;
mod svn_content;
pub(crate) use svn_content::is_lfs_pointer_for;

use crate::config::AppConfig;
use crate::conflict::detector::{ChangeKind, ConflictDetector, FileChange};
use crate::conflict::merger::Merger;
use crate::conflict::Conflict;
use crate::db::git_push_operations::{
    git_push_target_fingerprint, GitPushIntent, GitPushOperation, GitPushOperationState,
};
use crate::db::import_operations::{resolve_repo_import_baseline, RepoImportBaseline};
use crate::db::queries::AuditLogInput;
use crate::db::svn_commit_operations::{
    svn_commit_target_fingerprint, SvnCommitIntent, SvnCommitOperation, SvnCommitOperationState,
};
use crate::db::team_cycle_mapping_operations::{
    team_cycle_mapping_fingerprint, TeamCycleMappingDirection, TeamCycleMappingIntent,
    TeamCycleMappingOperation, TeamCycleMappingOutcome, TeamCycleMappingState,
};
use crate::db::Database;
use crate::echo_receipt_scope::{
    collect_git_no_target_receipts_for_sha, handled_git_no_target_state_key,
    read_git_no_target_receipt, repo_echo_generation, stored_git_no_target_receipt_exists,
};
use crate::echo_suppression::{
    classify_incoming_git_commit, classify_incoming_svn_revision,
    git_no_target_outcome_is_verified, personal_mode_marker_echo,
    stale_generation_receipt_proves_emitted_git_column, verify_no_target_receipt, EchoDisposition,
    NoTargetReceiptVerdict, TeamEchoContext, SYNC_MARKER,
};
use crate::errors::SyncError;
use crate::git::client::{GitClient, PendingCommitSelection};
use crate::git_push::{
    inspect_svn_to_git_push, observed_git_ref, observed_git_tree, GitPushInspect,
};
use crate::history_inspect::{
    clear_transient_history_block, enforce_durable_history_block, history_block_key,
    is_full_git_oid, persist_history_block, HistoryInspectReject,
};
use crate::identity::IdentityMapper;
use crate::models::AuditEntry;
use crate::pair_refresh::PAIR_GENERATION;
use crate::path_projection::{
    checked_svn_path_identity, project_git_to_svn_changeset, svn_log_path_to_branch_relative,
    GitToSvnInputChange,
};
use crate::pending_frontier::{pending_frontier_is_merge_dag, GitReplayContinuation};
use crate::svn::client::SvnClient;
use crate::svn_commit::{intended_paths_from_contents, operation_commit_message};

// ---------------------------------------------------------------------------
// Sync state machine
// ---------------------------------------------------------------------------

/// States of a sync cycle.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    Idle,
    Detecting,
    Applying,
    Committed,
    ConflictFound,
    QueuedForResolution,
    ResolutionApplied,
}

impl std::fmt::Display for SyncState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => write!(f, "idle"),
            Self::Detecting => write!(f, "detecting"),
            Self::Applying => write!(f, "applying"),
            Self::Committed => write!(f, "committed"),
            Self::ConflictFound => write!(f, "conflict_found"),
            Self::QueuedForResolution => write!(f, "queued_for_resolution"),
            Self::ResolutionApplied => write!(f, "resolution_applied"),
        }
    }
}

/// A single commit synced during a cycle (for rich notifications).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncedCommit {
    /// "svn_to_git" or "git_to_svn"
    pub direction: String,
    /// Author name (Git author or SVN committer)
    pub author: String,
    /// Full commit message (first line used as summary)
    pub message: String,
    /// Number of files changed
    pub files_changed: usize,
    /// Short identifier — SVN revision ("r1234") or Git SHA prefix ("abc1234")
    pub revision_id: String,
}

/// Statistics from a single sync cycle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncStats {
    pub svn_to_git_count: usize,
    pub git_to_svn_count: usize,
    pub conflicts_detected: usize,
    pub conflicts_auto_resolved: usize,
    pub started_at: String,
    pub completed_at: Option<String>,
    /// Recent commit messages synced in this cycle (for notifications).
    pub recent_messages: Vec<String>,
    /// Rich commit details for Teams notifications (max 10).
    pub synced_commits: Vec<SyncedCommit>,
    /// True when Git replay continuation is incomplete after this cycle.
    pub git_replay_has_more: bool,
    /// Total pending Git commits on the admitted P→R frontier.
    pub git_pending_total: usize,
    /// True when the cycle deferred because Git continuation overlapped SVN work.
    pub deferred_mixed_pending: bool,
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// Inputs admitted for one team cycle. The Git replay cursor is P, not L or O.
struct TeamHistoryAdmission {
    checkpoint: String,
    remote_tip: String,
    local_tip: String,
    local_ref: String,
}

fn bridge_symbolic_head(git: &GitClient) -> Result<Option<String>, SyncError> {
    let reference = git
        .repo()
        .find_reference("HEAD")
        .map_err(crate::errors::GitError::from)?;
    Ok(reference.symbolic_target().map(str::to_owned))
}

/// Git changes selected for one sync cycle, including continuation metadata.
struct GitFetchResult {
    replay_batch: Vec<GitChangeSet>,
    conflict_coverage: Vec<GitChangeSet>,
    conflict_coverage_skipped: usize,
    /// Commit the conflict coverage ends at (the proposed Git side).
    coverage_tip: String,
    has_more: bool,
    reset_target: String,
    pending_total: usize,
    deferred_mixed_pending: bool,
    continuation_to_persist: Option<GitReplayContinuation>,
    clear_continuation: bool,
}

/// Durable merge-DAG continuation state for one replay batch apply.
struct GitReplayBatchContinuation {
    target: GitReplayContinuation,
    batch_shas: Vec<String>,
}

/// The bidirectional sync engine.
pub struct SyncEngine {
    config: AppConfig,
    db: Database,
    svn_client: std::sync::Mutex<SvnClient>,
    git_client: Arc<std::sync::Mutex<GitClient>>,
    identity_mapper: Arc<IdentityMapper>,
    /// Atomic flag preventing concurrent sync cycles.
    running: Arc<AtomicBool>,
    started_at: chrono::DateTime<Utc>,
    /// Optional repo ID for per-repo credential and watermark keys.
    repo_id: Option<String>,
    /// When true, git credential reload keeps a clean remote URL (late-pair replay).
    git_credential_apply_clean: AtomicBool,
    /// LFS threshold in bytes. Files larger than this are tracked via Git LFS.
    /// 0 means LFS is disabled.
    lfs_threshold_bytes: u64,
    /// Allowed path prefixes for Git-to-SVN sync. Empty means no restriction.
    allowed_paths: Vec<String>,
    /// Blocked path patterns for Git-to-SVN sync. Empty means no blocked patterns.
    blocked_patterns: Vec<String>,
    /// Counters of the most recent finished cycle that started sync work,
    /// kept even when it returned an error (for example an unresolved
    /// conflict). Cleared when each cycle starts; see `last_cycle_stats`.
    last_cycle_stats: std::sync::Mutex<Option<SyncStats>>,
    /// Fixture-only replay batch cap override (debug builds).
    #[cfg(debug_assertions)]
    pending_commit_cap_override: std::sync::Mutex<Option<usize>>,
    /// Fixture-only fault: truncate conflict coverage one commit short (debug builds).
    #[cfg(debug_assertions)]
    incomplete_conflict_coverage_test_fault: std::sync::Mutex<bool>,
    /// Fixture-only: skip persisted-conflict apply gate (debug builds).
    #[cfg(debug_assertions)]
    persisted_conflict_gate_test_bypass: std::sync::Mutex<bool>,
    /// Fixture-only: fail `get_file_content_at_commit` for one projected path.
    #[cfg(debug_assertions)]
    git_content_read_test_fault: std::sync::Mutex<Option<GitContentReadTestFault>>,
    /// Fixture-only: replace one SVN revision's git-apply stdin on this engine.
    #[cfg(debug_assertions)]
    svn_apply_test_fault: std::sync::Mutex<Option<SvnApplyTestFault>>,
    /// Fixture-only: paths whose blobs were read during Git→SVN apply.
    #[cfg(debug_assertions)]
    git_blob_reads_recorded: std::sync::Mutex<Vec<String>>,
    #[cfg(debug_assertions)]
    git_blob_read_recording_enabled: std::sync::Mutex<bool>,
    /// Fixture-only: fail credential reload before any authenticated transport.
    #[cfg(debug_assertions)]
    credential_reload_fault: std::sync::Mutex<Option<CredentialReloadTestFault>>,
    /// Fixture-only: the `PATH` the `git lfs version` probe runs with.
    #[cfg(debug_assertions)]
    lfs_probe_search_path: std::sync::Mutex<Option<std::ffi::OsString>>,
    /// Fixture-only: the largest Git LFS object carried to SVN, in place of
    /// [`crate::lfs::TEAM_LFS_OBJECT_MAX_BYTES`].
    #[cfg(debug_assertions)]
    lfs_object_max_bytes_override: std::sync::Mutex<Option<u64>>,
    /// Fixture-only: stop tag sync where a crash would.
    #[cfg(debug_assertions)]
    tag_sync_test_fault: std::sync::Mutex<Option<crate::tag_sync::TagSyncFault>>,
    /// Fixture-only: called between a tag write's check and the write.
    #[cfg(debug_assertions)]
    tag_sync_before_write: std::sync::Mutex<Option<crate::tag_sync::BeforeTagWrite>>,
    /// What the last tag sync pass of this engine did.
    last_tag_sync_report: std::sync::Mutex<Option<crate::tag_sync::TagSyncReport>>,
}

/// What SVN receives for a regular file of a Git commit.
enum GitBlobForSvn {
    /// The blob's own bytes: Git LFS would not replace them by anything.
    Literal,
    /// The object this complete Git LFS pointer names, under a Git LFS rule.
    LfsObject(crate::lfs::LfsPointer),
}

/// Why an SVN revision's files could not be staged for Git.
enum SvnStageRefusal {
    /// Git LFS is needed for this revision and cannot be used on this host.
    LfsUnavailable(String),
    /// A file above the threshold could not be put under Git LFS.
    LfsTracking(String),
    Other(String),
}

/// Per-engine credential reload fault (debug builds only).
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy)]
enum CredentialReloadTestFault {
    ReadFailure,
    ApplyFailure,
}

/// Per-engine Git blob read fault (debug builds only).
#[cfg(debug_assertions)]
#[derive(Debug, Clone)]
struct GitContentReadTestFault {
    sha: String,
    bridge: String,
    path: String,
}

/// Per-engine SVN→Git git-apply fault (debug builds only).
#[cfg(debug_assertions)]
#[derive(Debug, Clone)]
struct SvnApplyTestFault {
    revision: i64,
    bridge: String,
}

const GIT_PROBE_MAX_OUTPUT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbePipe {
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
enum ProbePipeSetupError {
    GetFlags(ProbePipe),
    SetFlags(ProbePipe),
    #[cfg(not(unix))]
    NoInterruptibleBackend,
}

#[cfg(unix)]
fn configure_probe_pipe_nonblocking(
    fd: std::os::unix::io::RawFd,
    pipe: ProbePipe,
) -> Result<(), ProbePipeSetupError> {
    #[cfg(test)]
    if pr245_probe_cleanup_tests::fail_getfl(pipe) {
        return Err(ProbePipeSetupError::GetFlags(pipe));
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(ProbePipeSetupError::GetFlags(pipe));
    }
    #[cfg(test)]
    if pr245_probe_cleanup_tests::fail_setfl(pipe) {
        return Err(ProbePipeSetupError::SetFlags(pipe));
    }
    let updated = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if updated < 0 {
        return Err(ProbePipeSetupError::SetFlags(pipe));
    }
    Ok(())
}

#[cfg(not(unix))]
fn configure_probe_pipe_nonblocking(pipe: ProbePipe) -> Result<(), ProbePipeSetupError> {
    let _ = pipe;
    Err(ProbePipeSetupError::NoInterruptibleBackend)
}

fn reap_owned_probe_child(child: &mut std::process::Child) {
    kill_git_probe_group(child);
    let reap_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < reap_deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn release_unready_probe(
    error: ProbePipeSetupError,
    child: &mut std::process::Child,
    stdout: std::process::ChildStdout,
    stderr: std::process::ChildStderr,
) -> Option<std::process::Output> {
    #[cfg(test)]
    {
        let running = matches!(child.try_wait(), Ok(None));
        pr245_probe_cleanup_tests::note_child_running_before_reap(running);
        pr245_probe_cleanup_tests::record_setup_error(error);
    }
    #[cfg(not(test))]
    let _ = error;
    drop(stdout);
    drop(stderr);
    reap_owned_probe_child(child);
    None
}

#[cfg_attr(not(unix), allow(dead_code))]
fn drain_limited(
    mut pipe: impl Read,
    max: usize,
    stop: &AtomicBool,
    #[cfg(test)] entered: Option<Arc<AtomicBool>>,
) -> (Vec<u8>, bool) {
    #[cfg(test)]
    if let Some(entered) = entered {
        entered.store(true, Ordering::Relaxed);
    }
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if stop.load(Ordering::Relaxed) {
            return (bytes, false);
        }
        match pipe.read(&mut chunk) {
            Ok(0) => return (bytes, true),
            Ok(n) => {
                if bytes.len() < max {
                    let take = n.min(max - bytes.len());
                    bytes.extend_from_slice(&chunk[..take]);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return (bytes, false),
        }
    }
}
fn kill_git_probe_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 0 {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
}

fn remaining_until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// The longest link target carried to SVN. A longer one cannot be created in a
/// working copy on every platform.
const MAX_LINK_TARGET_BYTES: usize = 1024;

/// Classify the effective entry, not its target or a path on disk.
fn git_link_for_svn(path: &str, mode: Option<i32>) -> Result<bool, &'static str> {
    let link = mode == Some(0o120000);
    if link && crate::import_links::is_git_control_name(path) {
        return Err("git_control_name_link");
    }
    Ok(link)
}

/// Count CRLF as one ending. An unterminated final line is not another style.
fn mixed_line_endings(bytes: &[u8]) -> bool {
    let mut first = None;
    let mut bytes = bytes.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        let ending = match byte {
            b'\r' if bytes.next_if_eq(&b'\n').is_some() => 2,
            b'\r' => 1,
            b'\n' => 0,
            _ => continue,
        };
        if *first.get_or_insert(ending) != ending {
            return true;
        }
    }
    false
}

/// Query the checked-out file, not a moving HEAD. Use literal WC operands
/// and proplist so an absent property is distinct from a command failure.
async fn native_eol(svn: &SvnClient, wc: &std::path::Path, path: &str) -> Result<bool, SyncError> {
    let xml = svn
        .run_svn_in_dir_public(wc, &["proplist", "--xml", "--verbose", "--", path])
        .await
        .map_err(SyncError::SvnError)?;
    let doc = roxmltree::Document::parse(&xml)
        .map_err(|e| SyncError::SvnError(crate::errors::SvnError::XmlParseError(e.to_string())))?;
    if !doc.root_element().has_tag_name("properties") {
        return Err(SyncError::SvnError(crate::errors::SvnError::XmlParseError(
            "expected SVN properties".into(),
        )));
    }
    Ok(doc.descendants().any(|n| {
        n.has_tag_name("property")
            && n.attribute("name") == Some("svn:eol-style")
            && n.text() == Some("native")
    }))
}

/// Put the bridge checkout back on `sha`.
///
/// Git's own reset is used because it replaces a folder by a file or a link, and
/// the reverse, where the library's checkout stops half way and leaves the tree
/// changed.
///
/// The reset runs with the Git LFS smudge filter off
/// ([`crate::lfs::NO_LFS_SMUDGE_GIT_OPTIONS`], where the checkout's invariant is
/// stated): a file under an LFS rule is written as its blob's bytes, nothing is
/// downloaded, and an object that is missing or too large cannot stop the reset
/// half way.
fn restore_bridge_checkout(
    repo_path: &Path,
    sha: &str,
    http_auth_token: Option<String>,
) -> Result<(), String> {
    let output = sync_git_command_output(
        repo_path,
        &crate::lfs::git_args_without_lfs_smudge(&["reset", "--hard", "--quiet", sha]),
        Duration::from_secs(120),
        http_auth_token,
    )
    .ok_or_else(|| "git reset could not be run".to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(())
}

pub(crate) fn sync_git_command_output(
    repo_path: &Path,
    args: &[&str],
    timeout: Duration,
    http_auth_token: Option<String>,
) -> Option<std::process::Output> {
    sync_git_command_output_with_env(repo_path, args, &[], timeout, http_auth_token)
}

/// `git check-attr -z --all` for `path` as commit `sha` defines its
/// attributes, read from that commit's `.gitattributes` files and not from
/// the checkout. Git before 2.40 (Debian 12 ships 2.39) has no
/// `check-attr --source`, so the commit's tree is read into a throwaway
/// index and asked with `--cached`; the checkout's own index is not touched.
/// `None` when Git could not answer.
fn commit_attributes_output(
    git: &GitClient,
    sha: &str,
    path: &str,
) -> Option<std::process::Output> {
    let scratch = tempfile::Builder::new()
        .prefix("reposync-attributes-")
        .tempdir_in(git.repo().path())
        .ok()?;
    let index = scratch.path().join("index");
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    let tree = format!("{sha}^{{tree}}");
    sync_git_command_output_with_env(
        git.repo_path(),
        &["read-tree", &tree],
        &env,
        Duration::from_secs(30),
        None,
    )
    .filter(|output| output.status.success())?;
    sync_git_command_output_with_env(
        git.repo_path(),
        &["check-attr", "-z", "--cached", "--all", "--", path],
        &env,
        Duration::from_secs(5),
        None,
    )
    .filter(|output| output.status.success())
}

/// [`sync_git_command_output`] with extra environment variables for Git.
fn sync_git_command_output_with_env(
    repo_path: &Path,
    args: &[&str],
    env: &[(&str, &std::ffi::OsStr)],
    timeout: Duration,
    http_auth_token: Option<String>,
) -> Option<std::process::Output> {
    let arg_refs: Vec<&str> = args.to_vec();
    let mut command = crate::git::subprocess_auth::build_git_cli_command(
        repo_path,
        &arg_refs,
        // Limited to the origin of the checkout's `origin` remote.
        crate::git::subprocess_auth::GitHttpAuth::for_workdir_origin(
            repo_path,
            http_auth_token.as_deref(),
        )
        .as_ref(),
    );
    for (key, value) in env {
        command.env(key, value);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return None,
    };
    #[cfg(test)]
    pr245_probe_cleanup_tests::note_child_pid(child.id());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (stdout, stderr) = match (stdout, stderr) {
        (Some(stdout), Some(stderr)) => (stdout, stderr),
        (stdout, stderr) => {
            drop(stdout);
            drop(stderr);
            reap_owned_probe_child(&mut child);
            return None;
        }
    };
    #[cfg(not(unix))]
    {
        return release_unready_probe(
            ProbePipeSetupError::NoInterruptibleBackend,
            &mut child,
            stdout,
            stderr,
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        if let Err(error) = configure_probe_pipe_nonblocking(stdout.as_raw_fd(), ProbePipe::Stdout)
        {
            return release_unready_probe(error, &mut child, stdout, stderr);
        }
        if let Err(error) = configure_probe_pipe_nonblocking(stderr.as_raw_fd(), ProbePipe::Stderr)
        {
            return release_unready_probe(error, &mut child, stdout, stderr);
        }
        let stop_stdout = Arc::new(AtomicBool::new(false));
        let stop_stderr = Arc::new(AtomicBool::new(false));
        let (tx_out, rx_out) = mpsc::channel();
        let (tx_err, rx_err) = mpsc::channel();
        let stop_stdout_reader = Arc::clone(&stop_stdout);
        let stop_stderr_reader = Arc::clone(&stop_stderr);
        #[cfg(test)]
        let stdout_entered = pr245_probe_cleanup_tests::drain_entered_flag(ProbePipe::Stdout);
        #[cfg(test)]
        let stderr_entered = pr245_probe_cleanup_tests::drain_entered_flag(ProbePipe::Stderr);
        #[cfg(test)]
        pr245_probe_cleanup_tests::mark_reader_started(ProbePipe::Stdout);
        let stdout_reader = std::thread::spawn(move || {
            let _ = tx_out.send(drain_limited(
                stdout,
                GIT_PROBE_MAX_OUTPUT,
                &stop_stdout_reader,
                #[cfg(test)]
                stdout_entered,
            ));
        });
        #[cfg(test)]
        pr245_probe_cleanup_tests::mark_reader_started(ProbePipe::Stderr);
        let stderr_reader = std::thread::spawn(move || {
            let _ = tx_err.send(drain_limited(
                stderr,
                GIT_PROBE_MAX_OUTPUT,
                &stop_stderr_reader,
                #[cfg(test)]
                stderr_entered,
            ));
        });
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if !remaining_until(deadline).is_zero() => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break None,
            }
        };
        let mut killed_group = false;
        if status.is_none() {
            reap_owned_probe_child(&mut child);
            killed_group = true;
        }
        let mut stdout_drain = None;
        let mut stderr_drain = None;
        let pull = |stdout_drain: &mut Option<(Vec<u8>, bool)>,
                    stderr_drain: &mut Option<(Vec<u8>, bool)>| {
            if stdout_drain
                .as_ref()
                .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1)
            {
                if let Ok(value) = rx_out.try_recv() {
                    *stdout_drain = Some(value);
                }
            }
            if stderr_drain
                .as_ref()
                .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1)
            {
                if let Ok(value) = rx_err.try_recv() {
                    *stderr_drain = Some(value);
                }
            }
        };
        let collect_deadline = if Instant::now() < deadline {
            deadline
        } else {
            Instant::now() + Duration::from_millis(200)
        };
        while Instant::now() < collect_deadline
            && (stdout_drain
                .as_ref()
                .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1)
                || stderr_drain
                    .as_ref()
                    .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1))
        {
            pull(&mut stdout_drain, &mut stderr_drain);
            std::thread::sleep(Duration::from_millis(5));
        }
        let clean_eof = !killed_group
            && stdout_drain
                .as_ref()
                .is_some_and(|drain: &(Vec<u8>, bool)| drain.1)
            && stderr_drain
                .as_ref()
                .is_some_and(|drain: &(Vec<u8>, bool)| drain.1);
        if !clean_eof && !killed_group {
            reap_owned_probe_child(&mut child);
            killed_group = true;
            let after_kill = Instant::now() + Duration::from_millis(800);
            while Instant::now() < after_kill
                && (stdout_drain
                    .as_ref()
                    .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1)
                    || stderr_drain
                        .as_ref()
                        .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1))
            {
                pull(&mut stdout_drain, &mut stderr_drain);
                std::thread::sleep(Duration::from_millis(5));
            }
        } else if killed_group {
            let after_kill = Instant::now() + Duration::from_millis(800);
            while Instant::now() < after_kill
                && (stdout_drain
                    .as_ref()
                    .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1)
                    || stderr_drain
                        .as_ref()
                        .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1))
            {
                pull(&mut stdout_drain, &mut stderr_drain);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if stdout_drain
            .as_ref()
            .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1)
        {
            stop_stdout.store(true, Ordering::Relaxed);
        }
        if stderr_drain
            .as_ref()
            .is_none_or(|drain: &(Vec<u8>, bool)| !drain.1)
        {
            stop_stderr.store(true, Ordering::Relaxed);
        }
        let join_reader = |handle: std::thread::JoinHandle<()>| -> bool {
            let join_deadline = Instant::now() + Duration::from_millis(800);
            while Instant::now() < join_deadline && !handle.is_finished() {
                std::thread::sleep(Duration::from_millis(5));
            }
            handle.join().is_ok()
        };
        let stdout_joined = join_reader(stdout_reader);
        let stderr_joined = join_reader(stderr_reader);
        pull(&mut stdout_drain, &mut stderr_drain);
        let stdout_eof = stdout_drain
            .as_ref()
            .is_some_and(|drain: &(Vec<u8>, bool)| drain.1);
        let stderr_eof = stderr_drain
            .as_ref()
            .is_some_and(|drain: &(Vec<u8>, bool)| drain.1);
        #[cfg(test)]
        pr245_probe_cleanup_tests::record_probe_drains(
            stdout_eof,
            stderr_eof,
            stdout_joined,
            stderr_joined,
        );
        if clean_eof && stdout_joined && stderr_joined {
            let status = status.expect("clean probe completion has the leader status");
            let (stdout, _) = stdout_drain.expect("clean stdout drain");
            let (stderr, _) = stderr_drain.expect("clean stderr drain");
            return Some(std::process::Output {
                status,
                stdout,
                stderr,
            });
        }
        let _ = (
            killed_group,
            stdout_eof,
            stderr_eof,
            stdout_joined,
            stderr_joined,
        );
        None
    }
}
impl SyncEngine {
    /// Create a new sync engine with all required dependencies.
    pub fn new(
        config: AppConfig,
        db: Database,
        svn_client: SvnClient,
        git_client: GitClient,
        identity_mapper: Arc<IdentityMapper>,
    ) -> Self {
        info!("initializing sync engine");
        Self {
            config,
            db,
            svn_client: std::sync::Mutex::new(svn_client),
            git_client: Arc::new(std::sync::Mutex::new(git_client)),
            identity_mapper,
            running: Arc::new(AtomicBool::new(false)),
            started_at: Utc::now(),
            repo_id: None,
            git_credential_apply_clean: AtomicBool::new(false),
            lfs_threshold_bytes: 0,
            allowed_paths: Vec::new(),
            blocked_patterns: Vec::new(),
            last_cycle_stats: std::sync::Mutex::new(None),
            #[cfg(debug_assertions)]
            pending_commit_cap_override: std::sync::Mutex::new(None),
            #[cfg(debug_assertions)]
            incomplete_conflict_coverage_test_fault: std::sync::Mutex::new(false),
            #[cfg(debug_assertions)]
            persisted_conflict_gate_test_bypass: std::sync::Mutex::new(false),
            #[cfg(debug_assertions)]
            git_content_read_test_fault: std::sync::Mutex::new(None),
            #[cfg(debug_assertions)]
            svn_apply_test_fault: std::sync::Mutex::new(None),
            #[cfg(debug_assertions)]
            git_blob_reads_recorded: std::sync::Mutex::new(Vec::new()),
            #[cfg(debug_assertions)]
            git_blob_read_recording_enabled: std::sync::Mutex::new(false),
            #[cfg(debug_assertions)]
            credential_reload_fault: std::sync::Mutex::new(None),
            #[cfg(debug_assertions)]
            lfs_probe_search_path: std::sync::Mutex::new(None),
            #[cfg(debug_assertions)]
            lfs_object_max_bytes_override: std::sync::Mutex::new(None),
            #[cfg(debug_assertions)]
            tag_sync_test_fault: std::sync::Mutex::new(None),
            #[cfg(debug_assertions)]
            tag_sync_before_write: std::sync::Mutex::new(None),
            last_tag_sync_report: std::sync::Mutex::new(None),
        }
    }

    /// Stop the next tag sync passes where a crash would (fixture tests).
    #[cfg(debug_assertions)]
    pub fn set_tag_sync_test_fault(&self, fault: Option<crate::tag_sync::TagSyncFault>) {
        *self
            .tag_sync_test_fault
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = fault;
    }

    /// Call `hook` with the SVN path of each tag replace or delete, after
    /// it was checked and before it is written (fixture tests).
    #[cfg(debug_assertions)]
    pub fn set_tag_sync_before_write(&self, hook: Option<crate::tag_sync::BeforeTagWrite>) {
        *self
            .tag_sync_before_write
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// What the last tag sync pass of this engine did, if one ran.
    pub fn last_tag_sync_report(&self) -> Option<crate::tag_sync::TagSyncReport> {
        self.last_tag_sync_report
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Git→SVN tag sync after the cycle's commits (#416). Off unless the
    /// pair turned it on; it never fails the cycle.
    ///
    /// It runs inside the cycle's writer window, before the window is
    /// finished: its SVN writes are the engine's, it reads the commit mapping
    /// a pair refresh rewrites, and refresh admission must not start while
    /// either is in flight. What it costs there when nothing changed is the
    /// tag fetch, one listing and one `svn info` (see [`crate::tag_sync`]).
    async fn sync_tags_after_commits(&self) {
        let Some(rid) = self.effective_repo_id() else {
            return;
        };
        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let (git_dir, git_token) = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            (git.repo_path().to_path_buf(), git.stored_http_auth_token())
        };
        #[cfg(debug_assertions)]
        let fault = *self
            .tag_sync_test_fault
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        #[cfg(not(debug_assertions))]
        let fault = None;
        let mut context =
            crate::tag_sync::TagSyncContext::new(&self.db, rid, svn, git_dir, git_token);
        context.fault = fault;
        #[cfg(debug_assertions)]
        {
            context.before_write = self
                .tag_sync_before_write
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
        }
        let report = crate::tag_sync::run(&context).await;
        debug!(repo_id = rid, ?report, "tag sync");
        *self
            .last_tag_sync_report
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(report);
    }

    /// Force credential reload to fail before authenticated transport (fixture tests).
    #[cfg(debug_assertions)]
    pub fn set_credential_reload_read_fault(&self) {
        *self.credential_reload_fault.lock().unwrap() =
            Some(CredentialReloadTestFault::ReadFailure);
    }

    /// Force credential apply/clear to fail before authenticated transport (fixture tests).
    #[cfg(debug_assertions)]
    pub fn set_credential_reload_apply_fault(&self) {
        *self.credential_reload_fault.lock().unwrap() =
            Some(CredentialReloadTestFault::ApplyFailure);
    }

    /// Counters from this engine's most recent cycle that started sync work.
    ///
    /// `run_sync_cycle` returns its [`SyncStats`] only on success. When a
    /// cycle stops on an error, such as unresolved conflicts, this still
    /// reports what it detected, including `conflicts_detected`. Returns
    /// `None` before the first cycle, while a cycle is in progress, when the
    /// latest cycle stopped during writer admission, credential reload or the
    /// scope schema upgrade, and when it panicked or was cancelled before
    /// finishing.
    pub fn last_cycle_stats(&self) -> Option<SyncStats> {
        self.last_cycle_stats
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Install a per-engine replay batch cap for fixture tests.
    #[cfg(debug_assertions)]
    pub fn set_pending_commit_cap_override(&self, cap: Option<usize>) {
        *self.pending_commit_cap_override.lock().unwrap() = cap;
    }

    /// Force incomplete conflict coverage on this engine only (fixture tests).
    #[cfg(debug_assertions)]
    pub fn set_incomplete_conflict_coverage_test_fault(&self, enabled: bool) {
        *self.incomplete_conflict_coverage_test_fault.lock().unwrap() = enabled;
    }

    #[cfg(debug_assertions)]
    fn incomplete_conflict_coverage_test_fault_enabled(&self) -> bool {
        *self.incomplete_conflict_coverage_test_fault.lock().unwrap()
    }

    /// Force the persisted-conflict apply gate open on this engine (fixture tests).
    #[cfg(debug_assertions)]
    pub fn set_persisted_conflict_gate_test_bypass(&self, enabled: bool) {
        *self.persisted_conflict_gate_test_bypass.lock().unwrap() = enabled;
    }

    #[cfg(debug_assertions)]
    fn persisted_conflict_gate_test_bypass_enabled(&self) -> bool {
        *self.persisted_conflict_gate_test_bypass.lock().unwrap()
    }

    /// Record Git blob paths read during Git→SVN apply (fixture tests).
    #[cfg(debug_assertions)]
    pub fn set_git_blob_read_recording(&self, enabled: bool) {
        *self.git_blob_read_recording_enabled.lock().unwrap() = enabled;
        if enabled {
            self.git_blob_reads_recorded.lock().unwrap().clear();
        }
    }

    /// Paths recorded since recording was enabled (fixture tests).
    #[cfg(debug_assertions)]
    pub fn git_blob_reads_recorded(&self) -> Vec<String> {
        self.git_blob_reads_recorded.lock().unwrap().clone()
    }

    /// Fail closed when reading one projected blob (fixture tests).
    #[cfg(debug_assertions)]
    pub fn set_git_content_read_test_fault(&self, sha: &str, bridge: &std::path::Path, path: &str) {
        *self.git_content_read_test_fault.lock().unwrap() = Some(GitContentReadTestFault {
            sha: sha.to_string(),
            bridge: bridge.display().to_string(),
            path: path.to_string(),
        });
    }

    #[cfg(debug_assertions)]
    pub fn clear_git_content_read_test_fault(&self) {
        *self.git_content_read_test_fault.lock().unwrap() = None;
    }

    #[cfg(debug_assertions)]
    fn git_content_read_test_fault_matches(&self, sha: &str, bridge: &str, path: &str) -> bool {
        self.git_content_read_test_fault
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|fault| fault.sha == sha && fault.bridge == bridge && fault.path == path)
    }

    /// Replace git-apply stdin for one SVN revision on this engine (fixture tests).
    #[cfg(debug_assertions)]
    pub fn set_svn_apply_test_fault(&self, revision: i64, bridge: &std::path::Path) {
        *self.svn_apply_test_fault.lock().unwrap() = Some(SvnApplyTestFault {
            revision,
            bridge: bridge.display().to_string(),
        });
    }

    #[cfg(debug_assertions)]
    pub fn clear_svn_apply_test_fault(&self) {
        *self.svn_apply_test_fault.lock().unwrap() = None;
    }

    #[cfg(debug_assertions)]
    fn svn_apply_test_fault_matches(&self, bridge: &std::path::Path, revision: i64) -> bool {
        self.svn_apply_test_fault
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|fault| {
                fault.revision == revision && fault.bridge == bridge.display().to_string()
            })
    }

    /// Fixture-only: run the `git lfs version` probe with this `PATH`, so that a
    /// host without git-lfs can be played on one that has it.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn set_lfs_probe_search_path(&self, path: Option<std::ffi::OsString>) {
        *self.lfs_probe_search_path.lock().unwrap() = path;
    }

    /// Fixture-only: carry Git LFS objects of at most `max` bytes to SVN, so
    /// that the size refusal can be played without a file of a gibibyte.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn set_lfs_object_max_bytes(&self, max: Option<u64>) {
        *self.lfs_object_max_bytes_override.lock().unwrap() = max;
    }

    /// The largest Git LFS object carried from Git to SVN.
    fn lfs_object_max_bytes(&self) -> u64 {
        #[cfg(debug_assertions)]
        if let Some(max) = *self.lfs_object_max_bytes_override.lock().unwrap() {
            return max;
        }
        crate::lfs::TEAM_LFS_OBJECT_MAX_BYTES
    }

    /// Git LFS can be used in the pair's checkout: the command runs and the
    /// checkout has its filters, which are installed here when missing.
    fn ensure_bridge_lfs(&self, repo_path: &Path) -> Result<(), String> {
        #[cfg(debug_assertions)]
        let search_path = self.lfs_probe_search_path.lock().unwrap().clone();
        #[cfg(not(debug_assertions))]
        let search_path: Option<std::ffi::OsString> = None;
        crate::lfs::ensure_bridge_lfs(repo_path, search_path.as_deref())
    }

    /// After an SVN revision's files are written and before they are staged,
    /// decide which of them Git must store as Git LFS pointers.
    ///
    /// A file above the pair's threshold that no attribute already gives to
    /// LFS gets a rule for exactly its own path, so that other files of the
    /// same extension stay as they are. A rule already in Git, whoever wrote
    /// it, is honoured as it stands, also for a file below the threshold.
    /// The returned paths are the written files whose `filter` attribute is
    /// `lfs`; when there is one, Git LFS must be usable in the checkout.
    fn track_large_files(
        &self,
        repo_path: &Path,
        content: &svn_content::RevisionContent,
    ) -> Result<Vec<String>, SvnStageRefusal> {
        // Never through a link: a link is not content, however large the file
        // it points at. An empty file has no object: Git LFS stores it as it is.
        let mut sizes: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
        for path in content.written_paths() {
            if let Ok(meta) = std::fs::symlink_metadata(repo_path.join(path)) {
                if meta.is_file() && meta.len() > 0 {
                    sizes.insert(path.to_string(), meta.len());
                }
            }
        }
        if sizes.is_empty() {
            return Ok(Vec::new());
        }
        let paths: Vec<String> = sizes.keys().cloned().collect();
        let filters = |paths: &[String]| {
            crate::lfs::checkout_filter_attributes(repo_path, paths).map_err(SvnStageRefusal::Other)
        };
        let mut current = filters(&paths)?;
        let large: Vec<&String> = paths
            .iter()
            .filter(|path| {
                self.lfs_threshold_bytes > 0 && sizes[path.as_str()] > self.lfs_threshold_bytes
            })
            .collect();
        let mut newly_tracked = false;
        for path in &large {
            if current.get(path.as_str()).map(String::as_str) == Some("lfs") {
                continue;
            }
            let pattern = crate::lfs::exact_lfs_pattern(path);
            crate::lfs::ensure_lfs_tracked(repo_path, &pattern).map_err(|error| {
                SvnStageRefusal::LfsTracking(format!(
                    "'{path}' is {} bytes, above the pair's LFS threshold of {} bytes, and the rule for it could not be written to .gitattributes: {error}",
                    sizes[path.as_str()], self.lfs_threshold_bytes
                ))
            })?;
            newly_tracked = true;
            info!(
                path = path.as_str(),
                size = sizes[path.as_str()],
                threshold = self.lfs_threshold_bytes,
                pattern = pattern.as_str(),
                "LFS: large file detected during sync, .gitattributes updated"
            );
        }
        if newly_tracked {
            current = filters(&paths)?;
        }
        for path in &large {
            if current.get(path.as_str()).map(String::as_str) != Some("lfs") {
                return Err(SvnStageRefusal::LfsTracking(format!(
                    "'{path}' is {} bytes, above the pair's LFS threshold of {} bytes, and another attribute rule in Git (filter={}) outranks the Git LFS rule for it",
                    sizes[path.as_str()],
                    self.lfs_threshold_bytes,
                    current.get(path.as_str()).map_or("unset", String::as_str)
                )));
            }
        }
        let lfs_paths: Vec<String> = paths
            .into_iter()
            .filter(|path| current.get(path).map(String::as_str) == Some("lfs"))
            .collect();
        if !lfs_paths.is_empty() {
            self.ensure_bridge_lfs(repo_path)
                .map_err(SvnStageRefusal::LfsUnavailable)?;
        }
        Ok(lfs_paths)
    }

    /// After SVN's root attributes file was written or deleted, put the engine's Git
    /// LFS tracking lines back, as import does. Returns whether the engine has any,
    /// which is when Git's copy of that file is not SVN's bytes alone.
    fn restore_engine_lfs_lines(
        &self,
        repo_path: &Path,
        content: &svn_content::RevisionContent,
    ) -> Result<bool, String> {
        let io = |error: std::io::Error| {
            format!("cannot keep the engine's LFS lines in .gitattributes: {error}")
        };
        let Some(engine) = crate::lfs::engine_gitattributes_body(repo_path).map_err(io)? else {
            return Ok(false);
        };
        if content.touches_root_attributes() {
            let path = repo_path.join(svn_content::ROOT_ATTRIBUTES);
            let from_svn = match std::fs::read(&path) {
                Ok(bytes) => String::from_utf8(bytes).map_err(|_| {
                    "SVN's .gitattributes is not UTF-8 text; the engine's LFS lines cannot be added to it".to_string()
                })?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(io(error)),
            };
            let merged = crate::lfs::merge_export_present_gitattributes(
                &from_svn,
                None,
                Some(&engine),
                true,
            );
            crate::import::publish_repo_root_gitattributes(repo_path, &merged)
                .map_err(|error| format!("cannot write .gitattributes: {error:#}"))?;
        }
        Ok(true)
    }

    /// A pair with an LFS threshold needs Git LFS before it carries anything in
    /// either direction: without it a large SVN file would be committed whole.
    fn require_lfs_for_threshold(&self, side: &str) -> Result<(), SyncError> {
        if self.lfs_threshold_bytes == 0 {
            return Ok(());
        }
        let repo_path = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            git.repo_path().to_path_buf()
        };
        tokio::task::block_in_place(|| self.ensure_bridge_lfs(&repo_path)).map_err(|reason| {
            self.lfs_unavailable_hold(
                "This pair has an LFS threshold (lfs_threshold_mb above 0)",
                side,
                &reason,
                None,
            )
        })
    }

    /// Stop the pair because Git LFS is needed and cannot be used on this host.
    /// `what` says which change needs it and `side` which side was not written.
    fn lfs_unavailable_hold(
        &self,
        what: &str,
        side: &str,
        reason: &str,
        git_sha: Option<&str>,
    ) -> SyncError {
        self.record_history_block(
            "lfs_unavailable",
            &format!(
                "{what}, and Git LFS cannot be used on the RepoSync host: {reason}. Nothing was written to {side}. {}",
                crate::lfs::LFS_UNAVAILABLE_ADVICE
            ),
            git_sha,
            None,
            None,
            None,
        )
    }

    /// Record that Git would not hold SVN's content for a revision, and build the
    /// error that stops the pair there. Nothing was pushed.
    fn svn_content_mismatch(&self, change: &SvnChangeSet, reason: &str) -> SyncError {
        warn!(
            rev = change.revision,
            reason = %reason,
            "Git commit does not match SVN content; not pushed"
        );
        let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
            action: "svn_to_git_content_mismatch",
            direction: Some("svn_to_git"),
            svn_rev: Some(change.revision),
            git_sha: None,
            author: Some(&change.author),
            details: Some(&format!(
                "Stopped at r{}: Git would not hold SVN's content and nothing was pushed: {reason}",
                change.revision
            )),
            success: false,
            repo_id: self.effective_repo_id(),
        });
        SyncError::GitError(crate::errors::GitError::ApplyFailed(format!(
            "SVN r{} could not be applied; later revisions remain pending: Git would not hold SVN's content and nothing was pushed: {reason}",
            change.revision
        )))
    }

    /// Record that SVN `revision` leaves nothing to write to Git: the pair's SVN
    /// position moves to it and one `svn_to_git_no_target` audit row is written.
    fn record_svn_no_target(
        &self,
        revision: i64,
        author: &str,
        detail: &str,
    ) -> Result<(), SyncError> {
        if let Some(rid) = self.effective_repo_id() {
            let (pre_svn_rev, pre_git_sha) = self.cycle_mapping_pre_write_watermarks(rid)?;
            let projection = self.no_target_projection();
            let fingerprint = team_cycle_mapping_fingerprint(rid, &projection);
            self.record_team_cycle_mapping(
                TeamCycleMappingIntent {
                    repo_id: rid,
                    initiator_id: "team_worker",
                    request_id: &format!("svn-r{}", revision),
                    target_fingerprint: &fingerprint,
                    direction: TeamCycleMappingDirection::SvnToGit,
                    outcome: TeamCycleMappingOutcome::SvnNoTargetContent,
                    source_svn_rev: Some(revision),
                    source_git_sha: None,
                    pre_write_svn_rev: pre_svn_rev,
                    pre_write_git_sha: &pre_git_sha,
                    projection: &projection,
                    intended_target_proof: None,
                },
                None,
            )?;
        } else {
            let per_repo_key = self
                .effective_repo_id()
                .map(|rid| format!("last_svn_rev_{}", rid));
            if let Some(ref key) = per_repo_key {
                self.db
                    .set_state(key, &revision.to_string())
                    .map_err(SyncError::DatabaseError)?;
            }
            if let Some(ref rid) = self.repo_id {
                self.db
                    .advance_svn_watermark(rid, revision)
                    .map_err(SyncError::DatabaseError)?;
            }
        }
        self.db
            .insert_audit_log_with_repo(AuditLogInput {
                action: "svn_to_git_no_target",
                direction: Some("svn_to_git"),
                svn_rev: Some(revision),
                git_sha: None,
                author: Some(author),
                details: Some(detail),
                success: true,
                repo_id: self.effective_repo_id(),
            })
            .map_err(SyncError::DatabaseError)?;
        Ok(())
    }

    /// Record the run of revisions `first..=last`, which the SVN log does not list
    /// for the pair's path, with one `svn_to_git_no_target` audit row at `last`.
    /// The path's content is compared across the whole run first: a difference
    /// means the log was incomplete, and the pair stops instead of recording it.
    /// Neither Git nor the pair's checkpoints are written.
    async fn record_outside_path_run(&self, run: &OutsidePathRun) -> Result<(), SyncError> {
        let OutsidePathRun { first, last } = *run;
        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let changes = svn
            .revision_changes(first - 1, last)
            .await
            .map_err(SyncError::SvnError)?;
        if let Some(entry) = changes.entries.first() {
            return Err(SyncError::GitError(crate::errors::GitError::ApplyFailed(
                format!(
                    "SVN r{last} could not be applied; later revisions remain pending: the SVN log lists no change under the pair's path in r{first}..r{last}, but '{}' differs between r{} and r{last}",
                    entry.path,
                    first - 1
                ),
            )));
        }
        let span = if first == last {
            format!("r{last}")
        } else {
            format!("r{first}..r{last}")
        };
        info!(
            first,
            last, "SVN revisions outside the pair's path leave nothing to write to Git"
        );
        self.db
            .insert_audit_log_with_repo(AuditLogInput {
                action: "svn_to_git_no_target",
                direction: Some("svn_to_git"),
                svn_rev: Some(last),
                git_sha: None,
                author: None,
                details: Some(&format!(
                    "No change under the pair's SVN path in {span}; Git and the pair's checkpoints are unchanged"
                )),
                success: true,
                repo_id: self.effective_repo_id(),
            })
            .map_err(SyncError::DatabaseError)?;
        Ok(())
    }

    /// Stop at a revision that sets `svn:externals` on a directory in the pair's
    /// path, with the named hold `svn_externals`: the revision adds the property,
    /// changes its value, or adds a directory that declares one. A revision that
    /// changes another property of a directory already carrying an external is
    /// not held. The hold lifts once no directory in the path declares an
    /// external any more: the revision then carries only its file changes, like
    /// any other.
    async fn hold_on_svn_externals(
        &self,
        svn: &SvnClient,
        change: &SvnChangeSet,
        changes: &crate::svn::client::SvnRevisionChanges,
    ) -> Result<(), SyncError> {
        // The log names a directory the revision put in the place of another; the
        // content difference shows that as changed properties, or not at all.
        let new_nodes: std::collections::BTreeSet<&str> = change
            .changed_files
            .iter()
            .filter(|file| file.action == "R" || file.action == "A")
            .map(|file| file.path.as_str())
            .collect();
        let declared =
            svn_content::externals_set_by_revision(svn, change.revision, changes, &new_nodes)
                .await
                .map_err(SyncError::SvnError)?;
        if declared.is_empty() {
            return Ok(());
        }
        let still_declared = svn
            .externals_declared("", None, true)
            .await
            .map_err(SyncError::SvnError)?;
        if still_declared.is_empty() {
            info!(
                rev = change.revision,
                "SVN no longer declares svn:externals; carrying the revision's file changes"
            );
            return Ok(());
        }
        let name = |path: &String| {
            if path.is_empty() {
                "'.'".to_string()
            } else {
                format!("'{path}'")
            }
        };
        let list = |paths: &[String]| paths.iter().map(name).collect::<Vec<_>>().join(", ");
        let reason = format!(
            "svn_externals: SVN r{} sets svn:externals on {}. An external pulls content in from another location and does not cross to Git; nothing was written. The pair continues once SVN declares no external under its path (now on {}): remove the property with 'svn propdel svn:externals'",
            change.revision,
            list(&declared),
            list(&still_declared)
        );
        warn!(rev = change.revision, reason = %reason, "SVN revision held on svn:externals");
        let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
            action: "svn_to_git_externals_held",
            direction: Some("svn_to_git"),
            svn_rev: Some(change.revision),
            git_sha: None,
            author: Some(&change.author),
            details: Some(&format!("Stopped at r{}: {reason}", change.revision)),
            success: false,
            repo_id: self.effective_repo_id(),
        });
        Err(SyncError::GitError(crate::errors::GitError::ApplyFailed(
            format!(
                "SVN r{} could not be applied; later revisions remain pending: {reason}",
                change.revision
            ),
        )))
    }

    /// Put the Git checkout back as it was before an SVN revision was written into it.
    fn undo_svn_content_write(&self, head_before: &str, created: &svn_content::WrittenPaths) {
        created.remove_created();
        let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(error) =
            restore_bridge_checkout(git.repo_path(), head_before, git.stored_http_auth_token())
        {
            tracing::error!(%error, "could not restore the Git checkout after a failed SVN revision");
            return;
        }
        // The LFS step may have created the root attributes file. A reset leaves a
        // file Git does not track where it is, and the next cycle would refuse the
        // checkout as changed.
        let attributes = git.repo_path().join(svn_content::ROOT_ATTRIBUTES);
        // The reset ran in another process: read the index it left on disk.
        let tracked = git.repo().index().is_ok_and(|mut index| {
            index.read(true).is_ok()
                && index
                    .get_path(Path::new(svn_content::ROOT_ATTRIBUTES), 0)
                    .is_some()
        });
        if !tracked && std::fs::symlink_metadata(&attributes).is_ok_and(|meta| meta.is_file()) {
            let _ = std::fs::remove_file(&attributes);
        }
    }

    fn replay_batch_cap(&self) -> Option<usize> {
        #[cfg(debug_assertions)]
        {
            return *self.pending_commit_cap_override.lock().unwrap();
        }
        #[cfg(not(debug_assertions))]
        {
            None
        }
    }

    /// Set the repository ID for per-repo credential and watermark keys.
    pub fn set_repo_id(&mut self, id: String) {
        self.repo_id = Some(id);
    }

    /// Late-pair publish replay: a missing git token clears the in-memory
    /// token too. Neither setting writes a token into `remote.origin.url`.
    pub fn set_git_credential_apply_clean(&self, clean: bool) {
        self.git_credential_apply_clean
            .store(clean, Ordering::Release);
    }

    /// Set the LFS threshold in bytes. Files larger than this will be
    /// tracked via Git LFS during SVN-to-Git sync.
    pub fn set_lfs_threshold_bytes(&mut self, threshold: u64) {
        self.lfs_threshold_bytes = threshold;
    }

    /// Set path validation rules for Git-to-SVN sync.
    pub fn set_path_rules(&mut self, allowed: Vec<String>, blocked: Vec<String>) {
        self.allowed_paths = allowed;
        self.blocked_patterns = blocked;
    }

    /// Return the kv_state key for the last SVN revision watermark.
    /// Uses per-repo key if repo_id is set, otherwise global key.
    fn svn_rev_key(&self) -> String {
        match &self.repo_id {
            Some(rid) if !rid.is_empty() => format!("last_svn_rev_{}", rid),
            _ => "last_svn_rev".to_string(),
        }
    }

    /// Return the kv_state key for the last Git SHA watermark.
    /// Uses per-repo key if repo_id is set, otherwise global key.
    fn git_sha_key(&self) -> String {
        match &self.repo_id {
            Some(rid) if !rid.is_empty() => {
                if let Ok(scope) =
                    crate::db::repo_scope_identity::repository_scope_uuid(&self.db.conn(), rid)
                {
                    return crate::db::repo_scope_identity::last_git_sha_kv_key(&scope);
                }
                format!("last_git_sha_{}", rid)
            }
            _ => "last_git_hash".to_string(),
        }
    }

    /// Return the effective repo_id if set and non-empty, for repo-table watermark operations.
    fn effective_repo_id(&self) -> Option<&str> {
        self.repo_id.as_deref().filter(|id| !id.is_empty())
    }

    /// Persist sync lifecycle state. Managed repos update only their own
    /// `repositories.sync_status`; legacy single-repo callers without a repo id
    /// continue to use the global `kv_state.sync_state` key.
    fn persist_sync_state(&self, state: &str) -> Result<(), SyncError> {
        if let Some(rid) = self.effective_repo_id() {
            self.db
                .update_repo_sync_status(rid, state)
                .map_err(SyncError::DatabaseError)?;
        } else {
            self.db
                .set_state("sync_state", state)
                .map_err(SyncError::DatabaseError)?;
        }
        Ok(())
    }

    /// Return a reference to the database.
    pub fn db(&self) -> &Database {
        &self.db
    }

    /// Return a reference to the configuration.
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Capture a recheckable database admin session and this running engine's
    /// effective policy. This read-only context does not enroll or publish a job.
    pub fn capture_pair_refresh_actor_policy(
        &self,
        bearer: &str,
    ) -> Result<
        crate::pair_refresh::actor_policy::LiveRefreshActorPolicy<'_>,
        crate::errors::DatabaseError,
    > {
        crate::pair_refresh::actor_policy::capture(
            self,
            &self.db,
            &self.allowed_paths,
            &self.blocked_patterns,
            &self.lfs_threshold_bytes,
            bearer,
        )
    }

    /// Return a reference to the identity mapper.
    pub fn identity_mapper(&self) -> &IdentityMapper {
        &self.identity_mapper
    }

    /// Check if a sync cycle is currently running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    // -----------------------------------------------------------------------
    // Main entry point
    // -----------------------------------------------------------------------

    /// Execute one full sync cycle.
    ///
    /// Returns statistics about what was synced, or an error if something
    /// went wrong. Conflicts that can be auto-merged are handled inline;
    /// conflicts that require manual resolution are recorded in the database
    /// and the cycle returns `UnresolvableConflict` before any SVN/Git apply.
    ///
    /// The sync lock is released via a drop guard so it is freed even if
    /// the cycle panics.
    pub async fn run_sync_cycle(&self) -> Result<SyncStats, SyncError> {
        self.run_sync_cycle_in_window(None).await
    }

    /// Consume the scheduler's admitted preparation window so mutable prep and
    /// the cycle share one continuous durable owner, without reacquisition.
    pub async fn run_sync_cycle_with_writer_window(
        &self,
        window: crate::db::ordinary_writer_windows::OrdinaryWriterWindow<'_>,
    ) -> Result<SyncStats, SyncError> {
        self.run_sync_cycle_in_window(Some(window)).await
    }

    async fn run_sync_cycle_in_window(
        &self,
        supplied_window: Option<crate::db::ordinary_writer_windows::OrdinaryWriterWindow<'_>>,
    ) -> Result<SyncStats, SyncError> {
        // Acquire the sync lock.
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(SyncError::AlreadyRunning {
                started_at: self.started_at.to_rfc3339(),
            });
        }

        // RAII guard that clears the running flag on drop (even on panic).
        let _guard = SyncLockGuard(self.running.clone());

        // A cycle that stops before sync work must not report an older
        // cycle's counters.
        *self
            .last_cycle_stats
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;

        // Admit before credential reload, schema changes or working-tree work.
        // Refresh admission checks this durable window in its own transaction.
        let writer_window = match supplied_window {
            Some(window) => {
                window
                    .require_engine_scope(&self.db, self.effective_repo_id())
                    .map_err(SyncError::DatabaseError)?;
                window
            }
            None => self
                .db
                .begin_ordinary_writer_window(self.effective_repo_id())
                .map_err(SyncError::DatabaseError)?,
        };

        // Hot-reload credentials from DB (changed via Setup Wizard).
        // Read/apply/revocation failures refuse this cycle's transport.
        self.reload_credentials()?;

        self.db
            .ensure_repository_scope_schema_upgrade()
            .map_err(SyncError::DatabaseError)?;

        let mut stats = SyncStats {
            started_at: Utc::now().to_rfc3339(),
            ..Default::default()
        };

        // Store the sync state (per-repo for managed pairs, global otherwise).
        let _ = self.persist_sync_state("detecting");

        let result = self.do_sync_cycle(&mut stats, &writer_window).await;

        // Record completion
        let (final_state, details) = match &result {
            Ok(()) => (
                "idle",
                format!(
                    "svn->git: {}, git->svn: {}, conflicts: {}",
                    stats.svn_to_git_count, stats.git_to_svn_count, stats.conflicts_detected
                ),
            ),
            Err(SyncError::HistoryBlocked { reason, detail, .. })
                if reason == "import_baseline_pending" =>
            {
                ("initializing", format!("awaiting import: {}", detail))
            }
            Err(e @ SyncError::HistoryBlocked { .. })
            | Err(e @ SyncError::SvnCommitHeld { .. })
            | Err(e @ SyncError::GitPushHeld { .. })
            | Err(e @ SyncError::CycleMappingHeld { .. }) => {
                ("reconciliation_required", format!("sync blocked: {}", e))
            }
            Err(e) => ("error", format!("sync failed: {}", e)),
        };

        let _ = self.persist_sync_state(final_state);
        let _ = self.db.set_state("last_sync_at", &Utc::now().to_rfc3339());
        stats.completed_at = Some(Utc::now().to_rfc3339());
        *self
            .last_cycle_stats
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(stats.clone());

        // Update per-repo error count
        if let Some(rid) = self.effective_repo_id() {
            let skip_error_count = matches!(
                &result,
                Err(SyncError::HistoryBlocked { reason, .. })
                    if reason == "import_baseline_pending"
            );
            if result.is_err() && !skip_error_count {
                let _ = self.db.increment_repo_error_count(rid);
            }
        }

        // Audit log
        let audit = if result.is_ok() {
            AuditEntry::success("sync_cycle", &details)
        } else {
            AuditEntry::failure("sync_cycle", &details)
        };
        let _ = self.db.insert_audit_entry(&audit);

        if result.is_ok() {
            let _ = clear_transient_history_block(&self.db, &self.history_block_key());
            writer_window.finish().map_err(SyncError::DatabaseError)?;
        }

        // Lock is released by _guard drop (happens here at scope end).
        result.map(|()| stats)
    }

    /// Get a status summary.
    pub fn get_status(&self) -> Result<crate::models::SyncStatus, SyncError> {
        // Use the consolidated summary query to reduce mutex acquisitions
        // (1 query instead of 8+ separate queries).
        let summary = self
            .db
            .get_status_summary(self.repo_id.as_deref())
            .map_err(SyncError::DatabaseError)?;

        let last_sync_at = summary.last_sync_at.and_then(|s| {
            chrono::DateTime::parse_from_rfc3339(&s)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        });

        // SVN rev and git hash need per-repo key lookups not in the summary.
        // Managed engines scope both cursors to the repo; legacy callers keep
        // the global fallback chain.
        let last_svn_rev = if let Some(rid) = self.effective_repo_id() {
            let scoped = self
                .db
                .get_state(&self.svn_rev_key())
                .map_err(SyncError::DatabaseError)?
                .and_then(|s| s.parse::<i64>().ok());
            if scoped.is_some() {
                scoped
            } else {
                self.db
                    .get_repository(rid)
                    .map_err(SyncError::DatabaseError)?
                    .and_then(|repo| {
                        if repo.last_svn_rev > 0 {
                            Some(repo.last_svn_rev)
                        } else {
                            None
                        }
                    })
            }
        } else {
            match self
                .db
                .get_state(&self.svn_rev_key())
                .map_err(SyncError::DatabaseError)?
            {
                Some(s) => s.parse::<i64>().ok(),
                None => self
                    .db
                    .get_last_svn_revision()
                    .map_err(SyncError::DatabaseError)?,
            }
        };
        let last_git_hash = if let Some(rid) = self.effective_repo_id() {
            let column = self
                .db
                .get_repository(rid)
                .map_err(SyncError::DatabaseError)?
                .and_then(|repo| {
                    if repo.last_git_sha.is_empty() {
                        None
                    } else {
                        Some(repo.last_git_sha)
                    }
                });
            if column.is_some() {
                column
            } else {
                self.db
                    .get_state(&self.git_sha_key())
                    .map_err(SyncError::DatabaseError)?
                    .filter(|s| !s.is_empty())
            }
        } else {
            crate::sync_status::resolve_unscoped_last_git_hash(&self.db)
                .map_err(SyncError::DatabaseError)?
        };
        let last_error_at = self.db.last_error_at().map_err(SyncError::DatabaseError)?;

        let uptime = (Utc::now() - self.started_at).num_seconds().max(0) as u64;

        let state_str = if let Some(rid) = self.effective_repo_id() {
            self.db
                .get_repository(rid)
                .map_err(SyncError::DatabaseError)?
                .map(|repo| repo.sync_status)
                .unwrap_or(summary.sync_state)
        } else {
            summary.sync_state
        };

        Ok(crate::models::SyncStatus {
            state: crate::models::SyncState::from_str_val(&state_str),
            last_sync_at,
            last_svn_revision: last_svn_rev,
            last_git_hash,
            total_syncs: summary.total_syncs,
            total_conflicts: summary.total_conflicts,
            active_conflicts: summary.active_conflicts,
            total_errors: summary.recent_errors,
            last_error_at,
            uptime_secs: uptime,
        })
    }

    // -----------------------------------------------------------------------
    // Inner sync cycle logic
    // -----------------------------------------------------------------------

    fn history_block_key(&self) -> String {
        match self.effective_repo_id() {
            Some(rid) => crate::history_inspect::history_block_key_for_repo(&self.db, rid)
                .unwrap_or_else(|_| history_block_key(Some(rid))),
            None => history_block_key(None),
        }
    }

    fn record_history_block(
        &self,
        reason: &str,
        detail: &str,
        p: Option<&str>,
        o: Option<&str>,
        r: Option<&str>,
        l: Option<&str>,
    ) -> SyncError {
        let reject = HistoryInspectReject {
            reason: reason.to_string(),
            detail: detail.to_string(),
            o: o.map(str::to_string),
            r: r.map(str::to_string),
            l: l.map(str::to_string),
        };
        match persist_history_block(
            &self.db,
            &self.history_block_key(),
            self.effective_repo_id(),
            &reject,
            p,
        ) {
            Ok(()) => SyncError::HistoryBlocked {
                reason: reason.to_string(),
                detail: detail.to_string(),
            },
            Err(error) => SyncError::DatabaseError(error),
        }
    }

    fn checkpoint_git_object_missing(&self, sha: &str) -> Result<bool, SyncError> {
        if !is_full_git_oid(sha) {
            return Ok(false);
        }
        let (repo_path, http_token) = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            (git.repo_path().to_path_buf(), git.stored_http_auth_token())
        };
        let timeout = Duration::from_secs(5);
        let spec = format!("{}^{{commit}}", sha);
        if sync_git_command_output(
            &repo_path,
            &["cat-file", "-e", &spec],
            timeout,
            http_token.clone(),
        )
        .is_some_and(|output| output.status.success())
        {
            return Ok(false);
        }
        let origin_url =
            sync_git_command_output(&repo_path, &["remote", "get-url", "origin"], timeout, None)
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .filter(|url| !url.is_empty());
        if origin_url.is_none() {
            return Ok(true);
        }
        if Some(sha)
            == Self::local_remote_branch_tip_sha(&repo_path, &self.config.github.default_branch)
                .as_deref()
        {
            return Ok(false);
        }
        if origin_url
            .as_deref()
            .is_some_and(|url| url.starts_with("file://"))
        {
            return Ok(true);
        }
        let probe_ref = format!("refs/reposync/checkpoint-missing-probe/{}", &sha[..8]);
        let fetched = sync_git_command_output(
            &repo_path,
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "origin",
                &format!("{}:{}", sha, probe_ref),
            ],
            timeout,
            http_token.clone(),
        )
        .is_some_and(|output| output.status.success());
        let present = fetched
            && sync_git_command_output(
                &repo_path,
                &["cat-file", "-e", &spec],
                timeout,
                http_token.clone(),
            )
            .is_some_and(|output| output.status.success());
        if present {
            let _ = sync_git_command_output(
                &repo_path,
                &["update-ref", "-d", &probe_ref],
                timeout,
                http_token,
            );
            return Ok(false);
        }
        Ok(true)
    }

    fn reject_missing_checkpoint_object(&self, sha: &str) -> Result<(), SyncError> {
        if self.checkpoint_git_object_missing(sha)? {
            return Err(self.record_history_block(
                "missing_checkpoint_object",
                "handled Git cursor object is absent or invalid",
                Some(sha),
                None,
                None,
                None,
            ));
        }
        Ok(())
    }

    fn refresh_origin_branch_tip(repo_path: &Path, branch: &str, http_auth_token: Option<&str>) {
        let timeout = Duration::from_secs(5);
        let origin_url =
            sync_git_command_output(repo_path, &["remote", "get-url", "origin"], timeout, None)
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .filter(|url| !url.is_empty());
        if origin_url
            .as_deref()
            .is_none_or(|url| url.starts_with("file://"))
        {
            return;
        }
        let _ = sync_git_command_output(
            repo_path,
            &["fetch", "--quiet", "--no-tags", "origin", branch],
            timeout,
            http_auth_token.map(str::to_string),
        );
    }

    fn local_remote_branch_tip_sha(repo_path: &Path, branch: &str) -> Option<String> {
        let timeout = Duration::from_secs(5);
        for refname in [
            format!("refs/remotes/origin/{}", branch),
            format!("origin/{}", branch),
        ] {
            if let Some(output) = sync_git_command_output(
                repo_path,
                &["rev-parse", "--verify", &refname],
                timeout,
                None,
            ) {
                if output.status.success() {
                    let tip = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if is_full_git_oid(&tip) {
                        return Some(tip);
                    }
                }
            }
        }
        sync_git_command_output(repo_path, &["rev-parse", "HEAD"], timeout, None)
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .filter(|tip| is_full_git_oid(tip))
    }

    /// Read a repository-owned legacy Git cursor without borrowing another
    /// pair's global maximum. A missing or conflicting cursor is not a new
    /// baseline. The schema transition remains #63.
    fn team_git_checkpoint(&self) -> Result<Option<String>, SyncError> {
        if let Some(rid) = self.effective_repo_id() {
            let column: Option<String> = {
                let conn = self.db.conn();
                conn.query_row(
                    "SELECT last_git_sha FROM repositories WHERE id = ?1",
                    [rid],
                    |row| row.get(0),
                )
                .optional()
                .map_err(crate::errors::DatabaseError::from)?
            };
            let column = column.filter(|value| !value.is_empty());
            let (bridge_repo_path, http_token) = {
                let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                (git.repo_path().to_path_buf(), git.stored_http_auth_token())
            };
            let branch = self.config.github.default_branch.clone();
            let kv = crate::echo_receipt_scope::read_team_inbound_git_checkpoint_kv(&self.db, rid)
                .map_err(SyncError::DatabaseError)?;
            if crate::echo_receipt_scope::inbound_git_checkpoint_mirror_conflict(&self.db, rid)
                .map_err(SyncError::DatabaseError)?
            {
                return Err(self.record_history_block(
                    "ambiguous_checkpoint",
                    "repository inbound checkpoint mirrors disagree",
                    column.as_deref(),
                    None,
                    None,
                    kv.as_deref(),
                ));
            }
            if let Some(ref sha) = column {
                self.reject_missing_checkpoint_object(sha)?;
            }
            // A no-target decision is authority for the handled frontier even
            // when the old cursor copies happen to agree. Check every present
            // copy before choosing between equal, split, or KV-only shapes.
            if let Some(ref sha) = column {
                // Stale-generation receipts on a split cursor (column emitted tip vs
                // scoped inbound KV) are reconciled below. Only a unified copy may
                // be blocked here without proving the emitted column SHA.
                if kv.as_deref() == Some(sha.as_str())
                    && self.checkpoint_sha_has_stale_verified_no_target_receipt(rid, sha)?
                    && !self.proved_svn_emitted_column_git_sha(rid, sha)?
                {
                    Self::refresh_origin_branch_tip(
                        &bridge_repo_path,
                        &branch,
                        http_token.as_deref(),
                    );
                    let remote_tip = Self::local_remote_branch_tip_sha(&bridge_repo_path, &branch);
                    if remote_tip.as_deref() == Some(sha.as_str()) {
                        return Err(self.record_history_block(
                            "ambiguous_checkpoint",
                            "stale no-target receipt conflicts with repository Git checkpoint",
                            Some(sha),
                            None,
                            None,
                            kv.as_deref(),
                        ));
                    }
                }
                self.checked_no_target_receipt(rid, sha)?;
            }
            let kv_no_target = if let Some(ref sha) = kv {
                if self.checkpoint_sha_has_stale_verified_no_target_receipt(rid, sha)? {
                    return Err(self.record_history_block(
                        "ambiguous_checkpoint",
                        "stale no-target receipt conflicts with repository Git checkpoint",
                        Some(sha),
                        None,
                        None,
                        column.as_deref(),
                    ));
                }
                self.checked_no_target_receipt(rid, sha)?
            } else {
                false
            };
            if let Some(handled) = kv.as_deref() {
                if column.as_deref() == Some(handled)
                    && crate::db::late_pair_publish_operations::verified_reconciliation_frontier(
                        &self.db.conn(),
                        rid,
                        handled,
                        &self.no_target_projection(),
                    )?
                {
                    self.reject_missing_checkpoint_object(handled)?;
                    return Ok(Some(handled.to_owned()));
                }
            }
            if column.is_some() && kv.is_some() && column != kv {
                let (applied_outbound, svn_origin) = {
                    let conn = self.db.conn();
                    let applied_outbound: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'git_to_svn' AND status = 'applied'",
                        rusqlite::params![rid, kv.as_deref()], |row| row.get(0),
                    ).map_err(crate::errors::DatabaseError::from)?;
                    let svn_origin: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'svn_to_git' AND status = 'applied' AND svn_rev IS NOT NULL AND svn_rev <= (SELECT last_svn_rev FROM repositories WHERE id = ?1)",
                        rusqlite::params![rid, kv.as_deref()], |row| row.get(0),
                    ).map_err(crate::errors::DatabaseError::from)?;
                    (applied_outbound, svn_origin)
                };
                // The column is also used by the old SVN->Git writer to hold
                // its emitted tip. That is not the inbound handled cursor P.
                // Keep the older handled cursor when its outcome (applied
                // outbound, imported SVN origin, or no-target receipt) and
                // ancestry to the emitted tip are both proved. Pending Git
                // ancestors remain in the replay range. The column pointer is
                // authoritative for the emitted tip only when
                // `proved_svn_emitted_column_git_sha` accepts it via an
                // applied svn_to_git row, an active no-target receipt, or a
                // verified stale-generation receipt for that SHA.
                let old_import_projection =
                    self.allowed_paths.is_empty() && self.blocked_patterns.is_empty();
                let kv_handled_proved = applied_outbound > 0
                    || (old_import_projection && svn_origin > 0)
                    || kv_no_target
                    || crate::skip_commit::receipt_proves_skip_frontier(
                        &self.db,
                        rid,
                        kv.as_deref().unwrap(),
                    )
                    .map_err(SyncError::DatabaseError)?
                    || crate::db::late_pair_publish_operations::verified_reconciliation_frontier(
                        &self.db.conn(),
                        rid,
                        kv.as_deref().unwrap(),
                        &self.no_target_projection(),
                    )?;
                let column_sha = column.as_deref().unwrap();
                let column_emit_proved = self.proved_svn_emitted_column_git_sha(rid, column_sha)?;
                let column_stale_receipt_only =
                    self.checkpoint_sha_has_stale_verified_no_target_receipt(rid, column_sha)?;
                let column_tip_accepted =
                    column_emit_proved || (column_stale_receipt_only && !column_emit_proved);
                if kv_handled_proved
                    && column_tip_accepted
                    && is_full_git_oid(column_sha)
                    && is_full_git_oid(kv.as_deref().unwrap())
                {
                    let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                    let ancestry = Command::new("git")
                        .args([
                            "merge-base",
                            "--is-ancestor",
                            kv.as_deref().unwrap(),
                            column_sha,
                        ])
                        .current_dir(git.repo_path())
                        .output();
                    match ancestry {
                        Ok(output) if output.status.code() == Some(0) => {
                            let legacy_mirror: Option<String> = {
                                let conn = self.db.conn();
                                conn.query_row(
                                    "SELECT value FROM kv_state WHERE key = ?1",
                                    [crate::db::repo_scope_identity::legacy_last_git_sha_kv_key(
                                        rid,
                                    )],
                                    |row| row.get(0),
                                )
                                .optional()
                                .map_err(crate::errors::DatabaseError::from)?
                                .filter(|value: &String| !value.is_empty())
                            };
                            if legacy_mirror.as_deref() == Some(column_sha)
                                && column_stale_receipt_only
                            {
                                Self::refresh_origin_branch_tip(
                                    &bridge_repo_path,
                                    &branch,
                                    http_token.as_deref(),
                                );
                                let remote_tip =
                                    Self::local_remote_branch_tip_sha(&bridge_repo_path, &branch);
                                if remote_tip.as_deref() == Some(column_sha) {
                                    return Err(self.record_history_block(
                                        "ambiguous_checkpoint",
                                        "stale no-target receipt conflicts with repository Git checkpoint",
                                        Some(column_sha),
                                        None,
                                        None,
                                        kv.as_deref(),
                                    ));
                                }
                            }
                            return Ok(kv);
                        }
                        Ok(output) if output.status.code() == Some(1) => (),
                        _ => {
                            return Err(self.record_history_block(
                                "ancestry_command_failed",
                                "repository cursor copies could not be reconciled",
                                kv.as_deref(),
                                None,
                                None,
                                column.as_deref(),
                            ))
                        }
                    }
                }
                return Err(self.record_history_block(
                    "ambiguous_checkpoint",
                    "repository column and repository-scoped legacy cursor disagree",
                    column.as_deref(),
                    None,
                    None,
                    None,
                ));
            }
            if let Some(ref emitted_tip) = column {
                if kv.is_none() {
                    let (emitted, last_handled): (i64, Option<String>) = {
                        let conn = self.db.conn();
                        let emitted = conn.query_row(
                            "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'svn_to_git' AND status = 'applied' AND svn_rev IS NOT NULL",
                            rusqlite::params![rid, emitted_tip], |row| row.get(0),
                        ).map_err(crate::errors::DatabaseError::from)?;
                        let last_handled = conn.query_row(
                            "SELECT git_sha FROM sync_records WHERE repo_id = ?1 AND direction = 'git_to_svn' AND status = 'applied' ORDER BY rowid DESC LIMIT 1",
                            [rid], |row| row.get(0),
                        ).optional().map_err(crate::errors::DatabaseError::from)?;
                        (emitted, last_handled)
                    };
                    if emitted > 0 {
                        // A retained first row is not a baseline: maintenance
                        // may already have deleted earlier applied rows.
                        let baseline = self
                            .db
                            .get_state(&format!("handled_git_baseline_{}", rid))
                            .map_err(SyncError::DatabaseError)?
                            .and_then(|value| {
                                serde_json::from_str::<serde_json::Value>(&value).ok()
                            });
                        let baseline_sha = baseline
                            .as_ref()
                            .and_then(|record| record["git_sha"].as_str());
                        let baseline_revision = baseline
                            .as_ref()
                            .and_then(|record| record["svn_rev"].as_i64());
                        let baseline_valid = baseline.as_ref().is_some_and(|record| {
                            record["version"] == 1
                                && record["repo_id"] == rid
                                && self
                                    .handled_git_baseline_projection_matches(&record["projection"])
                        }) && baseline_sha.is_some_and(is_full_git_oid)
                            && baseline_revision.is_some_and(|rev| rev > 0);
                        if !baseline_valid {
                            // The authority/collision-checked reader already found no
                            // inbound cursor. A raw human-id mirror cannot authorize
                            // adopting the SVN-emitted column as handled Git work.
                            return Err(self.record_history_block(
                                "ambiguous_checkpoint",
                                "missing durable handled Git baseline for absent repository cursor",
                                None,
                                None,
                                None,
                                Some(emitted_tip),
                            ));
                        }
                        let baseline_sha = baseline_sha.unwrap();
                        let baseline_revision = baseline_revision.unwrap();
                        let baseline_mapping: i64 = {
                            let conn = self.db.conn();
                            conn.query_row(
                                "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND svn_rev = ?2 AND git_sha = ?3 AND direction = 'svn_to_git' AND status = 'applied'",
                                rusqlite::params![rid, baseline_revision, baseline_sha], |row| row.get(0),
                            ).map_err(crate::errors::DatabaseError::from)?
                        };
                        if baseline_mapping == 0 {
                            return Err(self.record_history_block(
                                "ambiguous_checkpoint",
                                "durable baseline mapping is missing",
                                Some(baseline_sha),
                                None,
                                None,
                                Some(emitted_tip),
                            ));
                        }
                        let handled = last_handled.unwrap_or_else(|| baseline_sha.to_string());
                        if !is_full_git_oid(&handled) || !is_full_git_oid(emitted_tip) {
                            return Err(self.record_history_block(
                                "ambiguous_checkpoint",
                                "mapped legacy cursor is malformed",
                                Some(&handled),
                                None,
                                None,
                                Some(emitted_tip),
                            ));
                        }
                        let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                        let baseline_ancestry = Command::new("git")
                            .args(["merge-base", "--is-ancestor", baseline_sha, &handled])
                            .current_dir(git.repo_path())
                            .output();
                        if !matches!(baseline_ancestry, Ok(ref output) if output.status.code() == Some(0))
                        {
                            return Err(self.record_history_block(
                                "ambiguous_checkpoint",
                                "handled Git row is not descended from verified baseline",
                                Some(&handled),
                                None,
                                None,
                                Some(emitted_tip),
                            ));
                        }
                        let ancestry = Command::new("git")
                            .args(["merge-base", "--is-ancestor", &handled, emitted_tip])
                            .current_dir(git.repo_path())
                            .output();
                        match ancestry {
                            Ok(output) if output.status.code() == Some(0) => {
                                return Ok(Some(handled))
                            }
                            Ok(output) if output.status.code() == Some(1) => {
                                return Err(self.record_history_block(
                                    "ambiguous_checkpoint",
                                    "mapped legacy cursor is unrelated to emitted tip",
                                    Some(&handled),
                                    None,
                                    None,
                                    Some(emitted_tip),
                                ))
                            }
                            _ => {
                                return Err(self.record_history_block(
                                    "ancestry_command_failed",
                                    "mapped legacy cursor ancestry could not be established",
                                    Some(&handled),
                                    None,
                                    None,
                                    Some(emitted_tip),
                                ))
                            }
                        }
                    }
                }
            }
            if let Some(kv_sha) = kv {
                if column.is_none() {
                    self.reject_missing_checkpoint_object(&kv_sha)?;
                }
                // Unified column+KV copies claim inbound P; KV-only bootstrap may
                // precede a repository row (late pair checkpoint transition).
                if column.as_deref() == Some(kv_sha.as_str())
                    && !self.proved_scoped_inbound_git_checkpoint(rid, &kv_sha)?
                {
                    return Err(self.record_history_block(
                        "ambiguous_checkpoint",
                        "legacy Git cursor lacks scoped provenance for this repository",
                        Some(&kv_sha),
                        None,
                        None,
                        None,
                    ));
                }
                if self.checkpoint_sha_has_stale_verified_no_target_receipt(rid, &kv_sha)? {
                    return Err(self.record_history_block(
                        "ambiguous_checkpoint",
                        "stale no-target receipt conflicts with repository Git checkpoint",
                        Some(&kv_sha),
                        None,
                        None,
                        column.as_deref(),
                    ));
                }
                if column.is_none()
                    && !self.proved_scoped_inbound_git_checkpoint(rid, &kv_sha)?
                    && !self.repo_scoped_install_bootstrap_eligible(rid)?
                {
                    return Err(self.record_history_block(
                        "ambiguous_checkpoint",
                        "repository-scoped legacy cursor lacks scoped provenance for this repository",
                        Some(&kv_sha),
                        None,
                        None,
                        None,
                    ));
                }
                return Ok(Some(kv_sha));
            }
            if let Some(col) = column {
                if self.proved_scoped_inbound_git_checkpoint(rid, &col)? {
                    return Ok(Some(col));
                }
                if self.repo_scoped_install_bootstrap_eligible(rid)? {
                    return Ok(Some(col));
                }
                return Err(self.record_history_block(
                    "ambiguous_checkpoint",
                    "legacy Git cursor lacks scoped provenance for this repository",
                    Some(&col),
                    None,
                    None,
                    None,
                ));
            }
            return Ok(None);
        }

        // Older single-repository callers use a global key. It is never
        // borrowed when multiple repository rows can own that key.
        let registered: i64 = {
            let conn = self.db.conn();
            conn.query_row("SELECT COUNT(*) FROM repositories", [], |row| row.get(0))
                .map_err(crate::errors::DatabaseError::from)?
        };
        if registered > 1 {
            return Err(self.record_history_block(
                "ambiguous_checkpoint",
                "global legacy cursor has multiple possible repository owners",
                None,
                None,
                None,
                None,
            ));
        }
        if registered == 1 {
            let rid: String = {
                let conn = self.db.conn();
                conn.query_row("SELECT id FROM repositories LIMIT 1", [], |row| row.get(0))
                    .map_err(crate::errors::DatabaseError::from)?
            };
            let global = self
                .db
                .get_state("last_git_hash")
                .map_err(SyncError::DatabaseError)?
                .filter(|sha| !sha.is_empty());
            if let Some(ref sha) = global {
                self.reject_missing_checkpoint_object(sha)?;
                if !self.proved_scoped_inbound_git_checkpoint(&rid, sha)? {
                    return Err(self.record_history_block(
                        "ambiguous_checkpoint",
                        "global legacy Git cursor lacks scoped provenance for the managed repository",
                        Some(sha),
                        None,
                        None,
                        None,
                    ));
                }
            }
            return Ok(global);
        }
        self.db
            .get_state("last_git_hash")
            .map_err(SyncError::DatabaseError)
            .map(|value| value.filter(|sha| !sha.is_empty()))
    }

    fn no_target_projection(&self) -> String {
        serde_json::json!({"allowed_paths": self.allowed_paths, "blocked_patterns": self.blocked_patterns}).to_string()
    }

    /// Accept compact `"{}"` baselines when path rules are unfiltered (legacy fixtures).
    fn handled_git_baseline_projection_matches(&self, projection: &serde_json::Value) -> bool {
        if projection == &serde_json::Value::String(self.no_target_projection()) {
            return true;
        }
        projection.as_str() == Some("{}")
            && self.allowed_paths.is_empty()
            && self.blocked_patterns.is_empty()
    }

    /// The repository column may point at an SVN-emitted Git tip only when that
    /// SHA is backed by applied SVN→Git mapping, an active no-target receipt,
    /// or a verified stale-generation no-target receipt for the same SHA.
    fn proved_svn_emitted_column_git_sha(
        &self,
        rid: &str,
        column_sha: &str,
    ) -> Result<bool, SyncError> {
        if !is_full_git_oid(column_sha) {
            return Ok(false);
        }
        let emitted_mapping: i64 = {
            let conn = self.db.conn();
            conn.query_row(
                "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'svn_to_git' AND status = 'applied' AND svn_rev IS NOT NULL",
                rusqlite::params![rid, column_sha],
                |row| row.get(0),
            )
            .map_err(crate::errors::DatabaseError::from)?
        };
        if emitted_mapping > 0 {
            return Ok(true);
        }
        let projection = self.no_target_projection();
        if stored_git_no_target_receipt_exists(&self.db, rid, column_sha, &projection)
            .map_err(SyncError::DatabaseError)?
        {
            return Ok(true);
        }
        let generation = repo_echo_generation(&self.db, rid).map_err(SyncError::DatabaseError)?;
        let scope =
            crate::db::repo_scope_identity::repository_scope_uuid(&self.db.conn(), rid).ok();
        for record in collect_git_no_target_receipts_for_sha(&self.db, rid, column_sha)
            .map_err(SyncError::DatabaseError)?
        {
            if stale_generation_receipt_proves_emitted_git_column(
                &record,
                rid,
                column_sha,
                generation,
                scope.as_deref(),
            ) {
                if record.get("outcome").and_then(|value| value.as_str()) == Some("filtered") {
                    let outbound: i64 = {
                        let conn = self.db.conn();
                        conn.query_row(
                            "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
                            [rid],
                            |row| row.get(0),
                        )
                        .map_err(crate::errors::DatabaseError::from)?
                    };
                    if outbound > 0 {
                        continue;
                    }
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// True when a prior-generation verified no-target receipt still exists for `sha`.
    fn checkpoint_sha_has_stale_verified_no_target_receipt(
        &self,
        rid: &str,
        sha: &str,
    ) -> Result<bool, SyncError> {
        if !is_full_git_oid(sha) {
            return Ok(false);
        }
        let generation = repo_echo_generation(&self.db, rid).map_err(SyncError::DatabaseError)?;
        let scope =
            crate::db::repo_scope_identity::repository_scope_uuid(&self.db.conn(), rid).ok();
        for record in collect_git_no_target_receipts_for_sha(&self.db, rid, sha)
            .map_err(SyncError::DatabaseError)?
        {
            if record["git_sha"] != sha {
                continue;
            }
            if let Some(expected) = scope.as_deref() {
                if record.get("scope_uuid").and_then(|value| value.as_str()) != Some(expected) {
                    continue;
                }
            }
            if !crate::echo_receipt_scope::receipt_generation_accepted(&record, generation)
                && git_no_target_outcome_is_verified(&record)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// True only before any applied directional mapping or durable no-target receipt exists.
    fn repo_scoped_install_bootstrap_eligible(&self, rid: &str) -> Result<bool, SyncError> {
        let applied: i64 = {
            let conn = self.db.conn();
            conn.query_row(
                "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND status = 'applied' AND direction IN ('git_to_svn', 'svn_to_git')",
                [rid],
                |row| row.get(0),
            )
            .map_err(crate::errors::DatabaseError::from)?
        };
        if applied > 0 {
            return Ok(false);
        }
        Ok(!self.repo_has_stored_no_target_receipt_kv(rid)?)
    }

    fn repo_has_stored_no_target_receipt_kv(&self, rid: &str) -> Result<bool, SyncError> {
        crate::db::repo_scope_identity::repository_has_stored_no_target_receipt_kv(
            &self.db.conn(),
            rid,
        )
        .map_err(SyncError::DatabaseError)
    }

    /// Inbound Git checkpoint P must be backed by applied outbound work for this
    /// SHA, an applied SVN→Git import mapping for this SHA (only while no outbound
    /// history exists), or a generation-scoped no-target receipt for this SHA.
    fn proved_scoped_inbound_git_checkpoint(
        &self,
        rid: &str,
        sha: &str,
    ) -> Result<bool, SyncError> {
        if !is_full_git_oid(sha) {
            return Ok(false);
        }
        {
            let conn = self.db.conn();
            if crate::db::ordinary_writer_windows::OrdinaryWriterWindow::emitted_frontier_recorded(
                &conn, rid, sha,
            )
            .map_err(SyncError::DatabaseError)?
            {
                // Historical proof cannot repair missing or split current
                // copies through the predicate's KV-only/column-only callers.
                let emitted: String = conn
                    .query_row(
                        "SELECT last_git_sha FROM repositories WHERE id=?1",
                        [rid],
                        |row| row.get(0),
                    )
                    .map_err(crate::errors::DatabaseError::from)?;
                let inbound =
                    crate::echo_receipt_scope::read_team_inbound_git_checkpoint_kv_tx(&conn, rid)
                        .map_err(SyncError::DatabaseError)?;
                if emitted != sha || inbound.as_deref() != Some(sha) {
                    return Ok(false);
                }
                return crate::db::ordinary_writer_windows::OrdinaryWriterWindow::verified_emitted_git_frontier(
                    &conn,&self.db,rid,sha,&self.no_target_projection(),
                ).map_err(SyncError::DatabaseError);
            }
        }
        let (applied_outbound, applied_inbound, any_applied_outbound) = {
            let conn = self.db.conn();
            let applied_outbound: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'git_to_svn' AND status = 'applied'",
                    rusqlite::params![rid, sha],
                    |row| row.get(0),
                )
                .map_err(crate::errors::DatabaseError::from)?;
            let applied_inbound: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'svn_to_git' AND status = 'applied' AND svn_rev IS NOT NULL",
                    rusqlite::params![rid, sha],
                    |row| row.get(0),
                )
                .map_err(crate::errors::DatabaseError::from)?;
            let any_applied_outbound: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND direction = 'git_to_svn' AND status = 'applied'",
                    [rid],
                    |row| row.get(0),
                )
                .map_err(crate::errors::DatabaseError::from)?;
            (applied_outbound, applied_inbound, any_applied_outbound)
        };
        if applied_outbound > 0 {
            return Ok(true);
        }
        // An operator skip moved the cursor here and wrote this receipt in the
        // same transaction. The receipt names this repository, this commit and
        // this commit as the frontier the skip stopped at.
        if crate::skip_commit::receipt_proves_skip_frontier(&self.db, rid, sha)
            .map_err(SyncError::DatabaseError)?
        {
            return Ok(true);
        }
        if applied_inbound > 0 && any_applied_outbound == 0 {
            let conn = self.db.conn();
            if !crate::db::ordinary_writer_windows::OrdinaryWriterWindow::emitted_frontier_needs_retained_history(&conn,rid,sha)
                .map_err(SyncError::DatabaseError)? {
                return Ok(true);
            }
        }
        let projection = self.no_target_projection();
        if stored_git_no_target_receipt_exists(&self.db, rid, sha, &projection)
            .map_err(SyncError::DatabaseError)?
        {
            return Ok(true);
        }
        let generation = repo_echo_generation(&self.db, rid).map_err(SyncError::DatabaseError)?;
        for record in collect_git_no_target_receipts_for_sha(&self.db, rid, sha)
            .map_err(SyncError::DatabaseError)?
        {
            let scope =
                crate::db::repo_scope_identity::repository_scope_uuid(&self.db.conn(), rid).ok();
            if verify_no_target_receipt(
                &record,
                rid,
                sha,
                &projection,
                generation,
                scope.as_deref(),
            ) == NoTargetReceiptVerdict::Accepted
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn checked_no_target_receipt(&self, rid: &str, sha: &str) -> Result<bool, SyncError> {
        let legacy_authoritative =
            crate::db::repo_scope_identity::legacy_repo_id_kv_authoritative(&self.db.conn())
                .map_err(SyncError::DatabaseError)?;
        if !legacy_authoritative {
            let generation =
                repo_echo_generation(&self.db, rid).map_err(SyncError::DatabaseError)?;
            let scope =
                crate::db::repo_scope_identity::repository_scope_token(&self.db.conn(), rid)
                    .map_err(SyncError::DatabaseError)?;
            let canonical_key = handled_git_no_target_state_key(&scope, generation, sha);
            if let Some(raw) = self
                .db
                .get_state(&canonical_key)
                .map_err(SyncError::DatabaseError)?
            {
                if serde_json::from_str::<serde_json::Value>(&raw).is_err() {
                    let legacy_key = format!("handled_git_no_target_{}_{}", rid, sha);
                    let legacy_ok = self
                        .db
                        .get_state(&legacy_key)
                        .map_err(SyncError::DatabaseError)?
                        .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok())
                        .is_some();
                    if !legacy_ok {
                        return Err(self.record_history_block(
                            "unverified_no_target_receipt",
                            "no-target receipt is malformed; reconcile before replay",
                            Some(sha),
                            None,
                            None,
                            None,
                        ));
                    }
                }
            }
        }
        crate::echo_receipt_scope::quarantine_corrupt_scoped_git_no_target_if_legacy_recovered(
            &self.db, rid, sha,
        )
        .map_err(SyncError::DatabaseError)?;
        if let Some(record) =
            read_git_no_target_receipt(&self.db, rid, sha).map_err(SyncError::DatabaseError)?
        {
            let projection = self.no_target_projection();
            let generation =
                repo_echo_generation(&self.db, rid).map_err(SyncError::DatabaseError)?;
            let scope =
                crate::db::repo_scope_identity::repository_scope_uuid(&self.db.conn(), rid).ok();
            return match verify_no_target_receipt(
                &record,
                rid,
                sha,
                &projection,
                generation,
                scope.as_deref(),
            ) {
                NoTargetReceiptVerdict::Accepted => {
                    if crate::echo_receipt_scope::legacy_git_no_target_mirror_blocks(
                        &self.db,
                        rid,
                        sha,
                        &projection,
                        generation,
                    )
                    .map_err(SyncError::DatabaseError)?
                    {
                        return Err(self.record_history_block(
                            "unverified_no_target_receipt",
                            "no-target receipt lacks verified outcome evidence",
                            Some(sha),
                            None,
                            None,
                            None,
                        ));
                    }
                    Ok(true)
                }
                NoTargetReceiptVerdict::StaleGeneration => Ok(false),
                NoTargetReceiptVerdict::RepoOrShaMismatch => Err(self.record_history_block(
                    "unverified_no_target_receipt",
                    "no-target receipt does not identify this repository and Git commit",
                    Some(sha),
                    None,
                    None,
                    None,
                )),
                NoTargetReceiptVerdict::ProjectionMismatch => {
                    let reason = if record["outcome"] == "empty_commit" {
                        // Preserve the accepted legacy empty-commit rejection shape.
                        "ambiguous_checkpoint"
                    } else {
                        "receipt_policy_changed"
                    };
                    Err(self.record_history_block(
                        reason,
                        "no-target decision belongs to a different path policy; reconcile before writes",
                        Some(sha),
                        None,
                        None,
                        None,
                    ))
                }
                NoTargetReceiptVerdict::UnverifiedOutcome => Err(self.record_history_block(
                    "unverified_no_target_receipt",
                    "no-target receipt lacks verified outcome evidence",
                    Some(sha),
                    None,
                    None,
                    None,
                )),
            };
        }
        let generation = repo_echo_generation(&self.db, rid).map_err(SyncError::DatabaseError)?;
        let scope = crate::db::repo_scope_identity::repository_scope_token(&self.db.conn(), rid)
            .map_err(SyncError::DatabaseError)?;
        let legacy_key = format!("handled_git_no_target_{}_{}", rid, sha);
        let canonical_key = handled_git_no_target_state_key(&scope, generation, sha);
        for key in [canonical_key.clone(), legacy_key.clone()] {
            let Some(raw) = self.db.get_state(&key).map_err(SyncError::DatabaseError)? else {
                continue;
            };
            if serde_json::from_str::<serde_json::Value>(&raw).is_ok() {
                continue;
            }
            let malformed_blocks =
                key == canonical_key || (generation == PAIR_GENERATION && key == legacy_key);
            if malformed_blocks {
                return Err(self.record_history_block(
                    "unverified_no_target_receipt",
                    "no-target receipt is malformed; reconcile before replay",
                    Some(sha),
                    None,
                    None,
                    None,
                ));
            }
        }
        Ok(false)
    }

    /// A clean working-copy status is not proof that a nonempty Git delta is
    /// represented by SVN. Compare the exact selected paths with an exported,
    /// pinned target revision before creating durable handled evidence.
    async fn verify_no_svn_delta(
        &self,
        svn: &SvnClient,
        files: &[(String, String, Option<Vec<u8>>)],
        sha: &str,
    ) -> Result<serde_json::Value, SyncError> {
        #[cfg(debug_assertions)]
        self.test_outbound_pause("REPOSYNC_TEST_BEFORE_NO_TARGET_VERIFY", sha)
            .await?;
        let before = svn.info().await.map_err(SyncError::SvnError)?;
        let snapshot = tempfile::tempdir()
            .map_err(|error| SyncError::SvnError(crate::errors::SvnError::IoError(error)))?;
        let target = snapshot.path().join("target");
        // Every read of this export below is by exact path, never through a link.
        svn.carrying_links()
            .export("", before.latest_rev, &target)
            .await
            .map_err(SyncError::SvnError)?;
        let mut paths = serde_json::Map::new();
        for (action, path, content) in files {
            let relative = std::path::Path::new(path);
            if relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return Err(self.record_history_block(
                    "unverified_no_target",
                    "Git delta contains a non-relative target path",
                    Some(sha),
                    None,
                    None,
                    None,
                ));
            }
            let actual = target.join(relative);
            // An SVN special file may export as a symlink. Check every existing
            // component before any read or absence decision so the verifier
            // cannot follow an exported link outside the pinned snapshot.
            let mut checked = target.clone();
            let depth = relative.components().count();
            for (position, component) in relative.components().enumerate() {
                checked.push(component.as_os_str());
                match std::fs::symlink_metadata(&checked) {
                    // The path itself may be a link, which is compared as a
                    // link below. Nothing is read through a link in a parent.
                    Ok(meta) if meta.file_type().is_symlink() && position + 1 < depth => {
                        return Err(self.record_history_block(
                            "unverified_no_target",
                            "pinned SVN target reaches the path through a link",
                            Some(sha),
                            None,
                            None,
                            None,
                        ));
                    }
                    Ok(_) => {}
                    // A file in place of a parent (one a skip retained) means
                    // the path is absent from the target, as NotFound does.
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        break
                    }
                    Err(_) => {
                        return Err(self.record_history_block(
                            "unverified_no_target",
                            "pinned SVN target metadata is unreadable",
                            Some(sha),
                            None,
                            None,
                            None,
                        ));
                    }
                }
            }
            let git_mode = {
                let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                git.changed_entry_modes(sha, path)
                    .map_err(SyncError::GitError)?
                    .1
            };
            if action == "D" {
                // A file Git replaced with a folder is gone as a file when SVN
                // holds a folder there too.
                let folder_on_both = git_mode == Some(0o040000)
                    && std::fs::symlink_metadata(&actual).is_ok_and(|meta| meta.is_dir());
                if std::fs::symlink_metadata(&actual).is_ok() && !folder_on_both {
                    return Err(self.record_history_block(
                        "unverified_no_target",
                        "deleted Git path still exists at pinned SVN target",
                        Some(sha),
                        None,
                        None,
                        None,
                    ));
                }
                paths.insert(path.clone(), serde_json::Value::Null);
            } else {
                let Some(expected) = content else {
                    return Err(self.record_history_block(
                        "unverified_no_target",
                        "non-delete Git content is missing",
                        Some(sha),
                        None,
                        None,
                        None,
                    ));
                };
                let actual_type = std::fs::symlink_metadata(&actual)
                    .map_err(|_| {
                        self.record_history_block(
                            "unverified_no_target",
                            "pinned target type is unreadable",
                            Some(sha),
                            None,
                            None,
                            None,
                        )
                    })?
                    .file_type();
                if git_mode == Some(0o120000) {
                    // A Git link is matched by an SVN link with the same
                    // target and no property but `svn:special`.
                    #[cfg(unix)]
                    let same_target = actual_type.is_symlink()
                        && std::fs::read_link(&actual).is_ok_and(|target| {
                            use std::os::unix::ffi::OsStrExt;
                            target.as_os_str().as_bytes() == expected.as_slice()
                        });
                    #[cfg(not(unix))]
                    let same_target = false;
                    if !same_target {
                        return Err(self.record_history_block(
                            "unverified_no_target",
                            "pinned SVN target is not a link with the Git link's target",
                            Some(sha),
                            None,
                            None,
                            None,
                        ));
                    }
                    let props = svn
                        .file_properties_at_rev(path, before.latest_rev)
                        .await
                        .map_err(SyncError::SvnError)?;
                    if !svn_property_names(&props).is_some_and(|names| {
                        names.iter().any(|name| name == "svn:special")
                            && !names.iter().any(|name| name == "svn:executable")
                    }) {
                        return Err(self.record_history_block(
                            "unverified_no_target",
                            "pinned SVN link has properties outside the link projection",
                            Some(sha),
                            None,
                            None,
                            None,
                        ));
                    }
                    paths.insert(
                        path.clone(),
                        serde_json::json!({
                            "sha256": hex::encode(Sha256::digest(expected)),
                            "git_mode": 40960,
                            "svn_special": true,
                        }),
                    );
                    continue;
                }
                if !actual_type.is_file() {
                    return Err(self.record_history_block(
                        "unverified_no_target",
                        "pinned SVN target is not a regular file",
                        Some(sha),
                        None,
                        None,
                        None,
                    ));
                }
                let actual_bytes = std::fs::read(&actual).map_err(|_| {
                    self.record_history_block(
                        "unverified_no_target",
                        "Git path is absent or unreadable at pinned SVN target",
                        Some(sha),
                        None,
                        None,
                        None,
                    )
                })?;
                if actual_bytes != *expected {
                    return Err(self.record_history_block(
                        "unverified_no_target",
                        "pinned SVN target content differs from Git delta",
                        Some(sha),
                        None,
                        None,
                        None,
                    ));
                }
                let props = svn
                    .file_properties_at_rev(path, before.latest_rev)
                    .await
                    .map_err(SyncError::SvnError)?;
                // The Git entry is a regular file with or without the executable
                // bit. SVN must say the same: not a link, and `svn:executable`
                // exactly where Git has the bit. Other properties do not change
                // what the file is for Git; the exported bytes were compared above.
                let git_executable = match git_mode {
                    // No entry in this commit: the content is a conflict decision
                    // written in place of a Git delete. It is a plain file.
                    Some(0o100644) | None => false,
                    Some(0o100755) => true,
                    Some(_) => {
                        return Err(self.record_history_block(
                            "unverified_no_target",
                            "Git entry at the pinned target is not a regular file",
                            Some(sha),
                            None,
                            None,
                            None,
                        ));
                    }
                };
                let Some(property_names) = svn_property_names(&props) else {
                    return Err(self.record_history_block(
                        "unverified_no_target",
                        "pinned SVN target properties could not be read",
                        Some(sha),
                        None,
                        None,
                        None,
                    ));
                };
                let only_executable = property_names.iter().any(|name| name == "svn:executable");
                if property_names.iter().any(|name| name == "svn:special") {
                    return Err(self.record_history_block(
                        "unverified_no_target",
                        "pinned SVN target has file properties outside the regular-file projection",
                        Some(sha),
                        None,
                        None,
                        None,
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let svn_executable = std::fs::metadata(&actual)
                        .map_err(|_| {
                            self.record_history_block(
                                "unverified_no_target",
                                "pinned target metadata is unreadable",
                                Some(sha),
                                None,
                                None,
                                None,
                            )
                        })?
                        .permissions()
                        .mode()
                        & 0o111
                        != 0;
                    if svn_executable != git_executable || only_executable != git_executable {
                        return Err(self.record_history_block(
                            "unverified_no_target",
                            "pinned SVN target and the Git file differ in the executable bit",
                            Some(sha),
                            None,
                            None,
                            None,
                        ));
                    }
                }
                #[cfg(not(unix))]
                return Err(self.record_history_block(
                    "unverified_no_target",
                    "SVN executable semantics are unqualified on this platform",
                    Some(sha),
                    None,
                    None,
                    None,
                ));
                paths.insert(
                    path.clone(),
                    serde_json::json!({
                        "sha256": hex::encode(Sha256::digest(expected)),
                        "git_mode": if git_executable { 33261 } else { 33188 },
                        "svn_executable": git_executable,
                    }),
                );
            }
        }
        let after = svn.info().await.map_err(SyncError::SvnError)?;
        if before.uuid != after.uuid
            || before.url != after.url
            || before.latest_rev != after.latest_rev
        {
            return Err(self.record_history_block(
                "target_changed_during_verification",
                "SVN target changed while no-delta proof was checked",
                Some(sha),
                None,
                None,
                None,
            ));
        }
        Ok(serde_json::json!({
            "svn_revision": before.latest_rev, "svn_uuid": before.uuid,
            "svn_url": before.url, "paths": paths,
            "semantic_projection": "regular_file_bytes_no_properties_v1",
        }))
    }

    #[cfg(debug_assertions)]
    async fn test_outbound_pause(&self, key: &str, sha: &str) -> Result<(), SyncError> {
        let bridge = self
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_string_lossy()
            .to_string();
        let scoped_key = format!(
            "{key}_{sha}_{}",
            hex::encode(Sha256::digest(bridge.as_bytes()))
        );
        let Some(dir) = std::env::var(&scoped_key).ok() else {
            return Ok(());
        };
        let dir = std::path::Path::new(&dir);
        std::fs::write(dir.join("ready"), b"")
            .map_err(|error| SyncError::GitError(crate::errors::GitError::IoError(error)))?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while !dir.join("release").exists() {
            if tokio::time::Instant::now() >= deadline {
                return Err(SyncError::GitError(crate::errors::GitError::IoError(
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "test outbound pause timed out",
                    ),
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok(())
    }

    fn materialize_git_baseline(&self, sha: &str, revision: i64) -> Result<(), SyncError> {
        let Some(rid) = self.effective_repo_id() else {
            return Ok(());
        };
        // The pinned old import route used the unfiltered projection. Old
        // applied rows do not encode a policy, so a changed projection cannot
        // inherit an import baseline without a separate qualification.
        if !self.allowed_paths.is_empty() || !self.blocked_patterns.is_empty() {
            return Ok(());
        }
        if !is_full_git_oid(sha) || revision <= 0 {
            return Ok(());
        }
        let key = format!("handled_git_baseline_{}", rid);
        if self
            .db
            .get_state(&key)
            .map_err(SyncError::DatabaseError)?
            .is_some()
        {
            return Ok(());
        }
        let mapped: i64 = {
            let conn = self.db.conn();
            conn.query_row(
                "SELECT COUNT(*) FROM sync_records WHERE repo_id = ?1 AND svn_rev = ?2 AND git_sha = ?3 AND direction = 'svn_to_git' AND status = 'applied'",
                rusqlite::params![rid, revision, sha], |row| row.get(0),
            ).map_err(crate::errors::DatabaseError::from)?
        };
        if mapped != 1 {
            return Ok(());
        }
        let value = serde_json::json!({
            "version": 1, "repo_id": rid, "git_sha": sha,
            "svn_rev": revision, "projection": self.no_target_projection(),
        });
        self.db
            .set_state(&key, &value.to_string())
            .map_err(SyncError::DatabaseError)
    }

    /// Fetch the exact configured branch into an inspection ref and admit
    /// only a complete, linear path from the durably handled P to fresh R.
    /// This runs before SVN legacy adoption or any checkout reset.
    fn inspect_team_history(&self) -> Result<TeamHistoryAdmission, SyncError> {
        enforce_durable_history_block(&self.db, &self.history_block_key())?;
        if let Some(rid) = self.effective_repo_id() {
            let legacy = history_block_key(Some(rid));
            if legacy != self.history_block_key() {
                enforce_durable_history_block(&self.db, &legacy)?;
            }
        }
        let p = self.team_git_checkpoint()?;
        let git = self
            .git_client
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let local_ref = format!("refs/heads/{}", self.config.github.default_branch);
        if bridge_symbolic_head(&git)?.as_deref() != Some(local_ref.as_str()) {
            return Err(self.record_history_block(
                "checkout_branch_mismatch",
                "managed bridge HEAD is not on the configured branch",
                p.as_deref(),
                None,
                None,
                None,
            ));
        }
        let local_tip = git.head_sha()?;
        let http_token = git.stored_http_auth_token();
        let refresh = match (self.effective_repo_id(), p.as_deref()) {
            (Some(id), Some(checkpoint)) if local_tip != checkpoint => {
                // A refusal here grants no exception; the ordinary inspector
                // remains authoritative for all other local-history shapes.
                crate::pair_refresh::engine_checkout::CompletedRefreshCheckout::capture(
                    &self.db,
                    id,
                    &self.config.github.default_branch,
                    checkpoint,
                )
                .ok()
                .flatten()
            }
            _ => None,
        };
        match crate::history_inspect::inspect_fetched_history_with_refresh_baseline(
            git.repo_path(),
            &self.config.github.default_branch,
            p.clone(),
            http_token.as_deref(),
            refresh.as_ref(),
        ) {
            Ok(admission) => {
                if bridge_symbolic_head(&git)?.as_deref() != Some(local_ref.as_str())
                    || git.head_sha()? != local_tip
                {
                    return Err(self.record_history_block(
                        "checkout_drift",
                        "managed bridge branch or tip changed during Git admission",
                        Some(&admission.checkpoint),
                        None,
                        Some(&admission.remote_tip),
                        Some(&local_tip),
                    ));
                }
                Ok(TeamHistoryAdmission {
                    checkpoint: admission.checkpoint,
                    remote_tip: admission.remote_tip,
                    local_tip,
                    local_ref,
                })
            }
            Err(reject) => Err(self.record_history_block(
                &reject.reason,
                &reject.detail,
                p.as_deref(),
                reject.o.as_deref(),
                reject.r.as_deref(),
                reject.l.as_deref(),
            )),
        }
    }

    async fn do_sync_cycle(
        &self,
        stats: &mut SyncStats,
        writer_window: &crate::db::ordinary_writer_windows::OrdinaryWriterWindow<'_>,
    ) -> Result<(), SyncError> {
        if let Some(rid) = self.effective_repo_id() {
            if let Some(op) = self
                .db
                .active_team_cycle_mapping_operation(rid)
                .map_err(SyncError::DatabaseError)?
            {
                if let Some(error) = self.blocking_cycle_mapping_hold(&op) {
                    return Err(error);
                }
            }
            if let Some(op) = self
                .db
                .active_svn_commit_operation(rid)
                .map_err(SyncError::DatabaseError)?
            {
                if let Some(error) = self.blocking_svn_commit_hold(&op) {
                    return Err(error);
                }
            }
            if let Some(op) = self
                .db
                .active_git_push_operation(rid)
                .map_err(SyncError::DatabaseError)?
            {
                if let Some(error) = self.blocking_git_push_hold(&op) {
                    return Err(error);
                }
            }
        }
        self.refuse_apply_while_persisted_conflicts_block()?;
        // Authorized SVN→Git resume must publish the recorded local commit
        // before history inspect. The unpushed bridge tip is the intended
        // SHA; inspect would otherwise classify it as unpublished_local_history
        // and never issue that one push.
        self.resume_authorized_svn_to_git_push(stats)?;
        // SVN inspection may adopt a legacy checkpoint. Admit Git history
        // before that call, not merely before the later destructive reset.
        let admission = tokio::task::block_in_place(|| self.inspect_team_history())?;

        // 1. Fetch changes from both sides.
        let (svn_changes, outside_runs) = self.fetch_svn_changes(&admission).await?;
        let git_fetch = self.fetch_git_changes(&admission, &svn_changes).await?;

        stats.git_replay_has_more = git_fetch.has_more;
        stats.git_pending_total = git_fetch.pending_total;
        stats.deferred_mixed_pending = git_fetch.deferred_mixed_pending;

        if git_fetch.deferred_mixed_pending {
            info!(
                pending_git_total = git_fetch.pending_total,
                svn_pending = svn_changes.len(),
                reset_target = %git_fetch.reset_target,
                "Git replay continuation incomplete with pending SVN work; deferring cycle with no mutation"
            );
            return Ok(());
        }

        self.refuse_ambiguous_svn_publication(&admission, &svn_changes, &git_fetch)
            .await?;

        // #73: a decision is verified once nothing it covers is pending any more.
        {
            let pending_git: Vec<&GitChangeSet> = git_fetch
                .conflict_coverage
                .iter()
                .chain(git_fetch.replay_batch.iter())
                .collect();
            self.settle_conflict_decisions(&svn_changes, &pending_git)
                .await;
        }

        let batch_continuation =
            git_fetch
                .continuation_to_persist
                .as_ref()
                .map(|target| GitReplayBatchContinuation {
                    target: target.clone(),
                    batch_shas: git_fetch
                        .replay_batch
                        .iter()
                        .map(|change| change.sha.clone())
                        .collect(),
                });
        // 2. Detect conflicts against the full admitted P→R path, not only the
        // replay batch. Fetch already refused partial coverage before building
        // change sets, so this only re-states that invariant.
        debug_assert!(
            !git_fetch.has_more
                || git_fetch.conflict_coverage.len()
                    == git_fetch
                        .pending_total
                        .saturating_sub(git_fetch.conflict_coverage_skipped),
            "conflict coverage was admitted short of the pending frontier"
        );
        let conflicts =
            self.detect_conflicts_internal(&svn_changes, &git_fetch.conflict_coverage)?;
        stats.conflicts_detected = conflicts.len();

        if !conflicts.is_empty() {
            info!(count = conflicts.len(), "conflicts detected");
            let _ = self.persist_sync_state("conflict_found");

            // Decide auto-merge on the detected conflicts alone. Review
            // evidence is attached only afterwards, to rows that will be
            // held, so it can never turn a held conflict into a merge.
            let mut held: Vec<Conflict> = Vec::new();
            for conflict in &conflicts {
                if self.config.sync.auto_merge && self.try_auto_merge(conflict) {
                    stats.conflicts_auto_resolved += 1;
                } else {
                    held.push(conflict.clone());
                }
            }
            if !held.is_empty() {
                self.attach_conflict_evidence(&mut held, &svn_changes, &git_fetch)
                    .await;
                // #73: a conflict that is exactly the one a recorded decision was made
                // on is not held again. When that is every conflict, the cycle runs and
                // writes the decided content; otherwise the rest are held as usual.
                let decided = self
                    .authorize_conflict_decisions(&held, &svn_changes, &git_fetch.conflict_coverage)
                    .await?;
                held.retain(|conflict| !decided.contains(&conflict.file_path));
            }
            let unresolved = held.len();
            let first_unresolved_path = held.first().map(|c| c.file_path.clone());
            for conflict in &held {
                let mut db_conflict = crate::models::Conflict::new(conflict.file_path.clone());
                db_conflict.conflict_type = conflict.conflict_type.to_string();
                db_conflict.svn_content = conflict.svn_content.clone();
                db_conflict.git_content = conflict.git_content.clone();
                db_conflict.base_content = conflict.base_content.clone();
                db_conflict.svn_revision = conflict.svn_rev;
                db_conflict.git_hash = conflict.git_sha.clone();
                db_conflict.repo_id = self.repo_id.clone();
                let _ = self
                    .db
                    .record_detected_conflict(&db_conflict)
                    .map_err(SyncError::DatabaseError)?;
            }
            if unresolved > 0 {
                let file_path = first_unresolved_path.unwrap_or_else(|| "unknown".into());
                return Err(SyncError::UnresolvableConflict {
                    file_path,
                    detail: format!(
                        "{unresolved} unresolved conflict(s) recorded; refusing SVN/Git working-copy mutation"
                    ),
                });
            }
        }

        self.refuse_apply_while_persisted_conflicts_block()?;

        // On a pinned old import, both legacy copies point to the imported
        // SVN mapping. Materialize that verified baseline before diagnostics
        // can expire; never derive it from a later retained row.
        if let Some(rid) = self.effective_repo_id() {
            let (revision, column) = self
                .db
                .get_repo_watermark(rid)
                .map_err(SyncError::DatabaseError)?;
            let kv = crate::echo_receipt_scope::read_team_inbound_git_checkpoint_kv(&self.db, rid)
                .map_err(SyncError::DatabaseError)?;
            if column == admission.checkpoint && kv.as_deref() == Some(column.as_str()) {
                self.materialize_git_baseline(&column, revision)?;
            }
        }

        if let Some(continuation) = batch_continuation.as_ref() {
            self.persist_pre_batch_git_replay_continuation(continuation)?;
        }
        tokio::task::block_in_place(|| {
            self.checkout_admitted_git_batch(&admission, &git_fetch.reset_target)
        })?;

        // 3. Apply SVN -> Git.
        let convergence = if git_fetch.replay_batch.is_empty()
            && !git_fetch.has_more
            && self.allowed_paths.is_empty()
            && self.blocked_patterns.is_empty()
            && (svn_changes.is_empty()
                || (git_fetch.pending_total == 0 && admission.checkpoint == admission.remote_tip))
        {
            if let Some(rid) = self.effective_repo_id() {
                let origin = {
                    let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                    let repo = git2::Repository::open(git.repo_path())
                        .map_err(crate::errors::GitError::from)
                        .map_err(SyncError::GitError)?;
                    let remote = repo
                        .find_remote("origin")
                        .map_err(crate::errors::GitError::from)
                        .map_err(SyncError::GitError)?;
                    remote
                        .url()
                        .ok_or_else(|| {
                            SyncError::GitError(crate::errors::GitError::RefNotFound(
                                "origin URL is missing".into(),
                            ))
                        })?
                        .to_owned()
                };
                writer_window
                    .prepare_emitted_git_convergence(
                        rid,
                        &self.config.github.default_branch,
                        &origin,
                        &admission.checkpoint,
                        &admission.remote_tip,
                        &self.no_target_projection(),
                    )
                    .map_err(SyncError::DatabaseError)?
            } else {
                None
            }
        } else {
            None
        };
        let _ = self.persist_sync_state("applying");
        self.sync_svn_to_git(
            &svn_changes,
            &outside_runs,
            &mut stats.svn_to_git_count,
            writer_window,
        )
        .await?;

        // Keep the durable mapped baseline distinct from the inbound cursor.
        // Convergence below additionally requires the captured old state and
        // a freshly observed complete chain of actual completed publications.
        if git_fetch.replay_batch.is_empty()
            && !git_fetch.has_more
            && admission.checkpoint == admission.remote_tip
            && stats.svn_to_git_count > 0
        {
            if let Some(rid) = self.effective_repo_id() {
                let (revision, emitted) = self
                    .db
                    .get_repo_watermark(rid)
                    .map_err(SyncError::DatabaseError)?;
                self.materialize_git_baseline(&emitted, revision)?;
            }
        }

        // 4. Apply Git -> SVN.
        stats.git_to_svn_count = self
            .sync_git_to_svn(
                &git_fetch.replay_batch,
                batch_continuation.as_ref(),
                writer_window,
            )
            .await?;

        if let Some(converge) = convergence {
            // An unused bootstrap capture must not manufacture an empty-range
            // cursor after metadata-only SVN work. A quiet observation may
            // settle only a complete, genuinely emitted nonempty Git range.
            if stats.svn_to_git_count > 0 || svn_changes.is_empty() {
                let (observed, origin, chain) = tokio::task::block_in_place(|| {
                    let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                    let branch = &self.config.github.default_branch;
                    let token = git.stored_http_auth_token();
                    let fresh = crate::history_inspect::inspect_fetched_history(
                        git.repo_path(),
                        branch,
                        Some(admission.checkpoint.clone()),
                        token.as_deref(),
                    )
                    .map_err(|error| {
                        self.record_history_block(
                            &error.reason,
                            &error.detail,
                            Some(&admission.checkpoint),
                            error.o.as_deref(),
                            error.r.as_deref(),
                            error.l.as_deref(),
                        )
                    })?;
                    let selection = git
                        .pending_commits_between(
                            &admission.checkpoint,
                            &fresh.remote_tip,
                            self.replay_batch_cap(),
                        )
                        .map_err(SyncError::GitError)?;
                    if selection.has_more || selection.total != selection.commits.len() {
                        return Err(SyncError::DatabaseError(
                            crate::errors::DatabaseError::Other(
                                "emitted convergence requires complete selection".into(),
                            ),
                        ));
                    }
                    let repo = git2::Repository::open(git.repo_path())
                        .map_err(crate::errors::GitError::from)
                        .map_err(SyncError::GitError)?;
                    let remote = repo
                        .find_remote("origin")
                        .map_err(crate::errors::GitError::from)
                        .map_err(SyncError::GitError)?;
                    let origin = remote
                        .url()
                        .ok_or_else(|| {
                            SyncError::GitError(crate::errors::GitError::RefNotFound(
                                "origin URL is missing".into(),
                            ))
                        })?
                        .to_owned();
                    let mut previous = admission.checkpoint.clone();
                    let mut chain = Vec::with_capacity(selection.commits.len());
                    for selected in selection.commits {
                        let commit = repo
                            .find_commit(
                                git2::Oid::from_str(&selected.sha)
                                    .map_err(crate::errors::GitError::from)
                                    .map_err(SyncError::GitError)?,
                            )
                            .map_err(crate::errors::GitError::from)
                            .map_err(SyncError::GitError)?;
                        if commit.parent_count() != 1
                            || commit
                                .parent_id(0)
                                .map_err(crate::errors::GitError::from)
                                .map_err(SyncError::GitError)?
                                .to_string()
                                != previous
                        {
                            return Err(SyncError::DatabaseError(
                                crate::errors::DatabaseError::Other(
                                    "emitted convergence requires exact linear producer topology"
                                        .into(),
                                ),
                            ));
                        }
                        chain.push((selected.sha.clone(), commit.tree_id().to_string()));
                        previous = selected.sha;
                    }
                    Ok::<_, SyncError>((fresh.remote_tip, origin, chain))
                })?;
                converge(&observed, &origin, &chain).map_err(SyncError::DatabaseError)?;
            }
        }

        // A later quiet ordinary cycle may observe only SVN revisions emitted
        // by this parent. Settle its inbound cursor only from that complete
        // branch observation and current applied correspondence.
        if svn_changes.is_empty()
            && git_fetch.pending_total == 0
            && stats.svn_to_git_count == 0
            && stats.git_to_svn_count == 0
            && self.allowed_paths.is_empty()
            && self.blocked_patterns.is_empty()
        {
            self.settle_parent_svn_echoes(&admission.checkpoint, writer_window)
                .await?;
        }

        // Collect commit details for notifications (max 10 commits)
        for change in &svn_changes {
            let first_line = change.message.lines().next().unwrap_or("").to_string();
            if !first_line.is_empty() && stats.recent_messages.len() < 5 {
                stats.recent_messages.push(first_line);
            }
            if stats.synced_commits.len() < 10 {
                stats.synced_commits.push(SyncedCommit {
                    direction: "svn_to_git".to_string(),
                    author: change.author.clone(),
                    message: change.message.clone(),
                    files_changed: change.changed_files.len(),
                    revision_id: format!("r{}", change.revision),
                });
            }
        }
        for change in &git_fetch.replay_batch {
            let first_line = change.message.lines().next().unwrap_or("").to_string();
            if !first_line.is_empty() && stats.recent_messages.len() < 5 {
                stats.recent_messages.push(first_line);
            }
            if stats.synced_commits.len() < 10 {
                stats.synced_commits.push(SyncedCommit {
                    direction: "git_to_svn".to_string(),
                    author: change.author_name.clone(),
                    message: change.message.clone(),
                    files_changed: change.changed_files.len(),
                    revision_id: if change.sha.len() >= 7 {
                        change.sha[..7].to_string()
                    } else {
                        change.sha.clone()
                    },
                });
            }
        }

        if git_fetch.clear_continuation {
            self.clear_git_replay_continuation()?;
        }

        // 5. Git tags, after the commits they may point at (#416).
        self.sync_tags_after_commits().await;

        info!(
            svn_to_git = stats.svn_to_git_count,
            git_to_svn = stats.git_to_svn_count,
            "sync cycle completed"
        );

        Ok(())
    }

    // -----------------------------------------------------------------------
    // SVN -> Git
    // -----------------------------------------------------------------------

    /// Apply SVN changes to the Git repository.
    ///
    /// For each SVN revision:
    /// 1. Get the unified diff from SVN.
    /// 2. Apply the diff to the Git working tree.
    /// 3. Commit with the mapped Git identity and a `[reposync]` marker.
    /// 4. Push to the remote.
    /// 5. Only then record the sync in the database.
    async fn sync_svn_to_git(
        &self,
        svn_changes: &[SvnChangeSet],
        outside_runs: &[OutsidePathRun],
        applied: &mut usize,
        writer_window: &crate::db::ordinary_writer_windows::OrdinaryWriterWindow<'_>,
    ) -> Result<(), SyncError> {
        if !svn_changes.is_empty() {
            self.require_lfs_for_threshold("Git")?;
        }
        let resume_svn_rev = if let Some(rid) = self.effective_repo_id() {
            match self
                .db
                .active_git_push_operation(rid)
                .map_err(SyncError::DatabaseError)?
            {
                Some(op) => {
                    if let Some(error) = self.blocking_git_push_hold(&op) {
                        return Err(error);
                    }
                    if op.state == GitPushOperationState::ReconciliationRequired
                        && op.resume_authorized
                    {
                        Some(op.source_svn_rev)
                    } else {
                        None
                    }
                }
                None => None,
            }
        } else {
            None
        };

        // Runs of revisions outside the pair's path are recorded in revision order
        // with the content revisions, so a revision that stops the pair also stops
        // the record. While one held push resumes, nothing else is consumed.
        let outside_runs: &[OutsidePathRun] = if resume_svn_rev.is_none() {
            outside_runs
        } else {
            &[]
        };
        let mut next_outside_run = 0;

        for change in svn_changes {
            while next_outside_run < outside_runs.len()
                && outside_runs[next_outside_run].last < change.revision
            {
                self.record_outside_path_run(&outside_runs[next_outside_run])
                    .await?;
                next_outside_run += 1;
            }
            if let Some(allowed) = resume_svn_rev {
                if change.revision != allowed {
                    debug!(
                        rev = change.revision,
                        allowed,
                        "skipping SVN revision while one held push is authorized to resume"
                    );
                    continue;
                }
            }
            if self.should_skip_incoming_svn_revision(change.revision, &change.message)? {
                continue;
            }

            let git_identity = self
                .identity_mapper
                .svn_to_git(&change.author)
                .map_err(SyncError::IdentityError)?;

            // 1. Read which paths this revision changed.
            let svn = self
                .svn_client
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let revision_changes = svn
                .revision_changes(change.revision - 1, change.revision)
                .await
                .map_err(SyncError::SvnError)?;
            // 1b. svn:externals pulls content in from another location. Git has
            // nothing to hold it, so the pair stops here, before Git is touched,
            // until SVN no longer declares one.
            self.hold_on_svn_externals(&svn, change, &revision_changes)
                .await?;
            let entries = revision_changes.entries;

            let (repo_path, head_before) = {
                let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                (
                    git.repo_path().to_path_buf(),
                    git.head_sha().map_err(SyncError::GitError)?,
                )
            };

            // #73: paths with a decided conflict take the decided content, not this
            // revision's change to them.
            let decided = self.conflict_overrides_for_svn_rev(change.revision)?;
            let decided_paths: Vec<String> = decided.iter().map(|(path, _)| path.clone()).collect();
            let only_decided_paths = !decided.is_empty()
                && change
                    .changed_files
                    .iter()
                    .all(|cf| decided_paths.contains(&cf.path));

            // 2. Write each changed file into the Git checkout as the exact bytes SVN
            // stores at this revision. No patch is involved, so binary files, empty
            // files, bytes that are not UTF-8 and carriage returns arrive unchanged.
            // The content is exported outside the checkout first: an SVN failure
            // returns before Git is touched.
            let mut apply_error = None;
            let mut created = svn_content::WrittenPaths::default();
            let mut content = None;
            let written = if only_decided_paths {
                true
            } else {
                #[cfg(debug_assertions)]
                let inject_apply_fault = self
                    .svn_apply_test_fault_matches(&repo_path, change.revision)
                    || svn_apply_env_fault_matches(&repo_path, change.revision);
                #[cfg(not(debug_assertions))]
                let inject_apply_fault = false;
                if inject_apply_fault {
                    apply_error = Some("fixture fault before any Git write".to_string());
                    false
                } else {
                    let fetched = svn_content::fetch_revision_content(
                        &svn,
                        change.revision,
                        &entries,
                        &decided_paths,
                    )
                    .await
                    .map_err(SyncError::SvnError)?;
                    let result = tokio::task::block_in_place(|| {
                        svn_content::write_revision_content(&repo_path, &fetched, &mut created)
                    });
                    match result {
                        Ok(()) => {
                            content = Some(fetched);
                            true
                        }
                        Err(error) => {
                            warn!(
                                rev = change.revision,
                                error = %error,
                                "writing SVN content into the Git checkout failed"
                            );
                            apply_error = Some(error.to_string());
                            self.undo_svn_content_write(&head_before, &created);
                            false
                        }
                    }
                }
            };

            // 2b. Does the Git commit already hold this revision? The proof reads
            // the stored bytes of the current commit against SVN's, so SVN
            // properties, empty directories and content Git already holds leave
            // nothing to commit, and a Git attribute cannot hide a difference.
            // The written files Git must store as Git LFS pointers.
            let mut lfs_paths: Vec<String> = Vec::new();
            // Whether the engine wrote a Git LFS rule into the root attributes
            // file for this revision: the one path the commit may change
            // besides those the revision changed.
            let mut attributes_edited = false;
            let (diff_applied, no_target_content) = match (&content, written) {
                (_, false) => (false, false),
                (None, true) => (true, false),
                (Some(fetched), true) => {
                    let staged = tokio::task::block_in_place(|| {
                        // SVN's attributes file was written as SVN holds it. Git's
                        // copy also carries the engine's LFS lines, as after import.
                        let engine_attributes = self
                            .restore_engine_lfs_lines(&repo_path, fetched)
                            .map_err(SvnStageRefusal::Other)?;
                        let Some(difference) = svn_content::commit_difference(
                            &repo_path,
                            &head_before,
                            fetched,
                            engine_attributes,
                        )
                        .map_err(SvnStageRefusal::Other)?
                        else {
                            return Ok(None);
                        };
                        // LFS enforcement comes before staging so that the clean
                        // filter sees the updated .gitattributes. Exactly the
                        // paths this revision changed are staged, by name: an
                        // ignore rule in Git must not keep a file SVN holds out
                        // of the commit, and nothing else in the checkout may
                        // enter it, whatever Git's stat cache or a clean filter
                        // would make of a file the revision did not touch.
                        let attributes_file = repo_path.join(svn_content::ROOT_ATTRIBUTES);
                        let attributes_before = std::fs::read(&attributes_file).ok();
                        lfs_paths = self.track_large_files(&repo_path, fetched)?;
                        attributes_edited =
                            std::fs::read(&attributes_file).ok() != attributes_before;
                        svn_content::stage_revision_paths(&repo_path, fetched, attributes_edited)
                            .and_then(|()| svn_content::index_differs(&repo_path))
                            .map(|differs| Some((difference, differs)))
                            .map_err(|error| SvnStageRefusal::Other(error.to_string()))
                    });
                    match staged {
                        Ok(None) => (false, true),
                        Ok(Some((_, true))) => (true, false),
                        Ok(Some((difference, false))) => {
                            // Git stores other bytes than SVN for this revision and
                            // staging SVN's bytes changes nothing: an attribute in
                            // Git rewrites the content. Recording the revision as
                            // synced would leave the two sides different.
                            self.undo_svn_content_write(&head_before, &created);
                            return Err(self.svn_content_mismatch(
                                change,
                                &format!(
                                    "{difference}, and Git's attributes for it leave nothing to commit"
                                ),
                            ));
                        }
                        Err(SvnStageRefusal::LfsUnavailable(reason)) => {
                            self.undo_svn_content_write(&head_before, &created);
                            return Err(self.lfs_unavailable_hold(
                                &format!(
                                    "SVN r{} holds a file that Git stores through Git LFS",
                                    change.revision
                                ),
                                "Git",
                                &reason,
                                None,
                            ));
                        }
                        Err(SvnStageRefusal::LfsTracking(reason)) => {
                            self.undo_svn_content_write(&head_before, &created);
                            return Err(self.record_history_block(
                                "lfs_tracking_failed",
                                &format!(
                                    "SVN r{} could not be carried to Git: {reason}. Nothing was committed or pushed. Remove the conflicting rule in Git, or raise the pair's LFS threshold; the pair retries on its next cycle",
                                    change.revision
                                ),
                                None,
                                None,
                                None,
                                None,
                            ));
                        }
                        Err(SvnStageRefusal::Other(detail)) => {
                            // Leave no half-staged revision behind for the next cycle.
                            self.undo_svn_content_write(&head_before, &created);
                            return Err(SyncError::GitError(crate::errors::GitError::IoError(
                                std::io::Error::other(detail),
                            )));
                        }
                    }
                }
            };
            let no_target_detail = if decided.is_empty() {
                "No file-content delta under active SVN path"
            } else {
                "The decided conflict content leaves Git unchanged for this revision"
            };
            let (diff_applied, no_target_content) = if written && !decided.is_empty() {
                // With the decided content in place, a revision that only touched the
                // decided path may leave Git exactly as it is.
                tokio::task::block_in_place(|| {
                    self.write_conflict_overrides_to_git(&repo_path, &decided)
                })
                .inspect_err(|_| self.undo_svn_content_write(&head_before, &created))?;
                // Decided content at a path Git's attributes give to Git LFS is
                // committed as a pointer like any other file there, so Git LFS
                // must be usable before it is staged.
                let decided_written: Vec<String> = decided
                    .iter()
                    .filter(|(_, content)| content.is_some())
                    .map(|(path, _)| path.clone())
                    .collect();
                if !decided_written.is_empty() {
                    let usable = tokio::task::block_in_place(|| {
                        let filters =
                            crate::lfs::checkout_filter_attributes(&repo_path, &decided_written)
                                .map_err(|reason| (false, reason))?;
                        if filters.values().any(|filter| filter == "lfs") {
                            self.ensure_bridge_lfs(&repo_path)
                                .map_err(|reason| (true, reason))?;
                        }
                        Ok::<_, (bool, String)>(())
                    });
                    if let Err((lfs, reason)) = usable {
                        self.undo_svn_content_write(&head_before, &created);
                        return Err(if lfs {
                            self.lfs_unavailable_hold(
                                &format!(
                                    "The decided conflict content for SVN r{} is at a path that Git stores through Git LFS",
                                    change.revision
                                ),
                                "Git",
                                &reason,
                                None,
                            )
                        } else {
                            SyncError::GitError(crate::errors::GitError::IoError(
                                std::io::Error::other(reason),
                            ))
                        });
                    }
                }
                // The decided paths are staged by name, like the revision's
                // own. Whether there is anything to commit is read from the
                // index: the rest of the checkout does not count.
                let changed = tokio::task::block_in_place(|| {
                    svn_content::stage_decided_paths(&repo_path, &decided_paths)
                        .and_then(|()| svn_content::index_differs(&repo_path))
                })
                .map_err(|error| SyncError::GitError(crate::errors::GitError::IoError(error)))
                .inspect_err(|_| self.undo_svn_content_write(&head_before, &created))?;
                (changed, !changed)
            } else {
                (diff_applied, no_target_content)
            };
            if !diff_applied && no_target_content {
                info!(
                    rev = change.revision,
                    "recording SVN revision with no Git target content (metadata-only)"
                );
                self.record_svn_no_target(change.revision, &change.author, no_target_detail)?;
                continue;
            }

            if !diff_applied {
                // A nonempty revision that failed to apply remains pending.
                // Stop at this revision: continuing could acknowledge later
                // dependent work while leaving this tree change unapplied.
                warn!(
                    rev = change.revision,
                    message = %change.message,
                    files = change.changed_files.len(),
                    "SVN revision could not be written to Git; stopping at durable frontier"
                );
                let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
                    action: "svn_to_git_apply_failed",
                    direction: Some("svn_to_git"),
                    svn_rev: Some(change.revision),
                    git_sha: None,
                    author: Some(&change.author),
                    details: Some(&format!(
                        "Stopped at unapplied r{}: {}. Message: {}",
                        change.revision,
                        apply_error.as_deref().unwrap_or("not written"),
                        change.message.lines().next().unwrap_or("")
                    )),
                    success: false,
                    repo_id: self.effective_repo_id(),
                });
                return Err(SyncError::GitError(crate::errors::GitError::ApplyFailed(
                    format!(
                        "SVN r{} could not be applied; later revisions remain pending: {}",
                        change.revision,
                        apply_error.unwrap_or_else(|| "not written".to_string())
                    ),
                )));
            }

            // A revision's changed paths are a delta, not a full-tree keep
            // list. Only the files SVN reports as deleted in this revision are
            // removed; old wrong-path history needs separate reviewed
            // reconciliation.

            // 3. Commit with identity and sync marker, persist durable intent,
            // push, then confirm only with observed Git ref/tree evidence.
            let commit_message = svn_to_git_commit_message(&change.message, change.revision);
            let branch = self.config.github.default_branch.clone();
            let remote = "origin".to_string();
            let repo_id = self.effective_repo_id().map(str::to_owned);
            let (git_sha, intended_parent, intended_tree, pre_push_sha, pre_push_tree) =
                tokio::task::block_in_place(|| {
                    let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                    let pre_push_sha = git
                        .ls_remote_ref(&remote, &branch)
                        .map_err(SyncError::GitError)?
                        .unwrap_or_default();
                    let pre_push_tree = if pre_push_sha.is_empty() {
                        None
                    } else {
                        Some(
                            git.commit_parent_and_tree(&pre_push_sha)
                                .map_err(SyncError::GitError)?
                                .1,
                        )
                    };
                    // No local hook runs on this commit, and Git LFS writes none.
                    // It holds exactly what was staged above by name; nothing
                    // is staged here.
                    let oid = git
                        .commit_staged_without_hooks(
                            &commit_message,
                            &git_identity.name,
                            &git_identity.email,
                            "reposync",
                            "sync@reposync.local",
                        )
                        .map_err(SyncError::GitError)?;
                    let local_sha = oid.to_string();
                    let (parent, tree) = git
                        .commit_parent_and_tree(&local_sha)
                        .map_err(SyncError::GitError)?;
                    // Read the commit and the checkout back against SVN's bytes
                    // before anything is published. A difference removes the
                    // local commit and stops the pair at this revision.
                    // The commit must also change no path but the revision's
                    // own, the decided ones, and the root attributes file when
                    // the engine wrote a rule into it: every other file is in
                    // it exactly as in its parent.
                    let mut also_changed = decided_paths.clone();
                    if attributes_edited {
                        also_changed.push(svn_content::ROOT_ATTRIBUTES.to_string());
                    }
                    let verified = match &content {
                        Some(content) => {
                            let engine_attributes =
                                crate::lfs::engine_gitattributes_body(&repo_path)
                                    .map_err(|error| {
                                        SyncError::GitError(crate::errors::GitError::IoError(
                                            error,
                                        ))
                                    })?
                                    .is_some();
                            svn_content::verify_revision_commit(
                                &repo_path,
                                &local_sha,
                                content,
                                engine_attributes,
                                &also_changed,
                            )
                        }
                        // Only decided conflict content was written.
                        None => {
                            let expected: std::collections::BTreeSet<&str> =
                                also_changed.iter().map(String::as_str).collect();
                            svn_content::unexpected_commit_change(
                                &repo_path, &local_sha, &expected,
                            )
                            .and_then(|difference| difference.map_or(Ok(()), Err))
                        }
                    };
                    if let Err(reason) = verified {
                        created.remove_created();
                        if let Err(error) = restore_bridge_checkout(
                            &repo_path,
                            &head_before,
                            git.stored_http_auth_token(),
                        ) {
                            tracing::error!(%error, "could not remove the unverified local commit");
                            return Err(SvnContentCommitError::Mismatch(format!(
                                "{reason}; the Git checkout could not be restored either: {error}"
                            )));
                        }
                        return Err(SvnContentCommitError::Mismatch(reason));
                    }
                    if let Some(content) = &content {
                        for path in content.written_paths() {
                            info!(path = %path, "Git commit path matches branch-relative SVN change");
                        }
                    }
                    // A file Git's attributes give to Git LFS is in the commit
                    // as the pointer for its content, never as the bytes under
                    // an LFS attribute, and its object is on the remote before
                    // the branch names the commit. This holds for every commit
                    // made here, also one that only carries decided conflict
                    // content: the branch push below runs no hook, so nothing
                    // else would upload the object.
                    {
                        let undo = |refusal: fn(String) -> SvnContentCommitError,
                                    reason: String| {
                            created.remove_created();
                            match restore_bridge_checkout(
                                &repo_path,
                                &head_before,
                                git.stored_http_auth_token(),
                            ) {
                                Ok(()) => refusal(reason),
                                Err(error) => {
                                    tracing::error!(%error, "could not remove the local commit after an LFS refusal");
                                    refusal(format!(
                                        "{reason}; the Git checkout could not be restored either: {error}"
                                    ))
                                }
                            }
                        };
                        let oids = match svn_content::committed_lfs_objects(
                            &repo_path,
                            &local_sha,
                            content.as_ref(),
                            &lfs_paths,
                        ) {
                            Ok(oids) => oids,
                            Err(svn_content::LfsCommitRefusal::NotPointer(reason)) => {
                                return Err(undo(SvnContentCommitError::LfsNotPointer, reason))
                            }
                            Err(svn_content::LfsCommitRefusal::SvnHoldsPointerText(reason)) => {
                                return Err(undo(SvnContentCommitError::LfsSvnPointerText, reason))
                            }
                        };
                        if let Err(reason) = crate::lfs::push_lfs_objects(
                            &repo_path,
                            &remote,
                            &oids,
                            git.stored_http_auth_token().as_deref(),
                        ) {
                            return Err(undo(SvnContentCommitError::LfsUpload, reason));
                        }
                    }
                    Ok::<_, SvnContentCommitError>((
                        local_sha,
                        parent,
                        tree,
                        pre_push_sha,
                        pre_push_tree,
                    ))
                })
                .map_err(|error| match error {
                    SvnContentCommitError::Other(error) => {
                        // Nothing was published. Leave the checkout as it was, so
                        // that the next cycle starts this revision from clean.
                        self.undo_svn_content_write(&head_before, &created);
                        error
                    }
                    SvnContentCommitError::Mismatch(reason) => {
                        self.svn_content_mismatch(change, &reason)
                    }
                    SvnContentCommitError::LfsNotPointer(reason) => self.record_history_block(
                        "lfs_pointer_not_committed",
                        &format!(
                            "SVN r{} could not be carried to Git: {reason}. The local commit was removed and nothing was pushed. The Git LFS filter configured in the pair's checkout did not turn the file into a pointer: check that `git config --get filter.lfs.clean` in the checkout names `git-lfs clean -- %f` (`git lfs install --local --skip-repo --force` sets it); the pair retries on its next cycle",
                            change.revision
                        ),
                        None,
                        None,
                        None,
                        None,
                    ),
                    SvnContentCommitError::LfsSvnPointerText(reason) => self.record_history_block(
                        "lfs_pointer_text_in_svn",
                        &format!(
                            "SVN r{} could not be carried to Git: {reason}. Git would store that text as a pointer to an object nobody has. The local commit was removed and nothing was pushed. Commit the file's real content to SVN in place of the pointer text, or remove the Git LFS rule for that path from .gitattributes in Git; the pair retries on its next cycle",
                            change.revision
                        ),
                        None,
                        None,
                        None,
                        None,
                    ),
                    SvnContentCommitError::LfsUpload(reason) => self.record_history_block(
                        "lfs_upload_failed",
                        &format!(
                            "SVN r{} could not be carried to Git: its Git LFS objects could not be uploaded to the Git remote: {reason}. The local commit was removed and the branch was not pushed. Check that the Git host serves Git LFS for this repository and that the pair's token may write to it; the pair retries on its next cycle",
                            change.revision
                        ),
                        None,
                        None,
                        None,
                        None,
                    ),
                })?;

            let mut intent: Option<GitPushOperation> = None;
            if let Some(ref rid) = repo_id {
                intent = Some(
                    self.db
                        .begin_svn_to_git_push(GitPushIntent {
                            repo_id: rid,
                            initiator_id: "team_worker",
                            request_id: &format!("svn-r{}", change.revision),
                            target_fingerprint: &git_push_target_fingerprint(rid, &remote, &branch),
                            source_svn_rev: change.revision,
                            source_svn_author: &change.author,
                            source_svn_message: &change.message,
                            pre_push_git_remote: &remote,
                            pre_push_git_branch: &branch,
                            pre_push_git_sha: &pre_push_sha,
                            pre_push_git_tree: pre_push_tree.as_deref(),
                            intended_local_git_sha: &git_sha,
                            intended_local_git_parent: intended_parent.as_deref(),
                            intended_local_git_tree: &intended_tree,
                        })
                        .map_err(SyncError::DatabaseError)?,
                );
                #[cfg(debug_assertions)]
                if self.git_push_fixture_flag("REPOSYNC_GIT_PUSH_CRASH_BEFORE", rid) {
                    let op = intent.as_ref().unwrap();
                    let _ = self.db.hold_svn_to_git_reconciliation(
                        rid,
                        &op.id,
                        "intent recorded; planned Git push was not issued",
                    );
                    return Err(SyncError::GitPushHeld {
                        reason: "intent_recorded_push_not_issued".into(),
                        detail: "fixture: crash after durable intent and before git push".into(),
                    });
                }
            }

            writer_window
                .mark_unjournalled_publication_possible()
                .map_err(SyncError::DatabaseError)?;
            let push_result = tokio::task::block_in_place(|| {
                let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                // No local hook runs on this push. The commit's Git LFS
                // objects were uploaded and checked above, so Git LFS's
                // pre-push hook has nothing to add, and where one exists (left
                // by an import, or in a shared hooks directory) it would
                // refuse a file that merely holds pointer text.
                git.push_without_hooks(&remote, &branch)
                    .map_err(SyncError::GitError)
            });

            if let Err(push_err) = push_result {
                if let (Some(ref rid), Some(ref op)) = (&repo_id, &intent) {
                    let _ = self.db.hold_svn_to_git_reconciliation(
                        rid,
                        &op.id,
                        &format!("git push failed after intent was recorded: {push_err}"),
                    );
                    return Err(SyncError::GitPushHeld {
                        reason: "push_outcome_uncertain".into(),
                        detail: format!("git push failed after durable intent: {push_err}"),
                    });
                }
                // Legacy path without durable intent: roll back the local commit.
                tokio::task::block_in_place(|| {
                    let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                    if let Ok(prev) = git.head_sha() {
                        if prev == git_sha {
                            if let Ok(Some(prev_sha)) = git
                                .commit_parent_and_tree(&git_sha)
                                .map(|(parent, _)| parent)
                            {
                                let _ = git.reset_hard(&prev_sha);
                            }
                        }
                    }
                });
                return Err(push_err);
            }

            if let (Some(ref rid), Some(ref op)) = (&repo_id, &intent) {
                #[cfg(debug_assertions)]
                if self.git_push_fixture_flag("REPOSYNC_GIT_PUSH_LOST_REPLY", rid) {
                    let _ = self.db.hold_svn_to_git_reconciliation(
                        rid,
                        &op.id,
                        "Git accepted the push but the reply was lost before local checkpoint",
                    );
                    return Err(SyncError::GitPushHeld {
                        reason: "lost_push_reply".into(),
                        detail: "fixture: accepted Git push reply lost before verification".into(),
                    });
                }
                let (observed_sha, observed_tree) = tokio::task::block_in_place(|| {
                    let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                    let observed_sha =
                        observed_git_ref(&git, &remote, &branch).map_err(SyncError::GitError)?;
                    let observed_tree =
                        observed_git_tree(&git, &observed_sha).map_err(SyncError::GitError)?;
                    Ok::<_, SyncError>((observed_sha, observed_tree))
                })?;
                #[cfg(debug_assertions)]
                let observed_tree = if self
                    .git_push_fixture_flag("REPOSYNC_GIT_PUSH_OBSERVED_TREE_MISMATCH", rid)
                {
                    "ffffffffffffffffffffffffffffffffffffffff".into()
                } else {
                    observed_tree
                };
                if observed_sha != git_sha {
                    let detail = format!(
                        "remote ref {branch} is {observed_sha} but intended local commit was {git_sha}"
                    );
                    let _ = self.db.hold_svn_to_git_reconciliation(rid, &op.id, &detail);
                    return Err(SyncError::GitPushHeld {
                        reason: "observed_ref_mismatch".into(),
                        detail,
                    });
                }
                if observed_tree != intended_tree {
                    let detail = format!(
                        "remote commit tree {observed_tree} does not match intended local tree {intended_tree}"
                    );
                    let _ = self.db.hold_svn_to_git_reconciliation(rid, &op.id, &detail);
                    return Err(SyncError::GitPushHeld {
                        reason: "observed_tree_mismatch".into(),
                        detail,
                    });
                }
                match op.confirm_team(&self.db, &self.git_client, &observed_sha, &observed_tree) {
                    Ok(confirmed) => {
                        debug!(
                            operation_id = %confirmed.id,
                            direction = "svn_to_git",
                            svn_rev = change.revision,
                            git_sha = %&observed_sha[..12.min(observed_sha.len())],
                            git_tree = %&observed_tree[..12.min(observed_tree.len())],
                            "svn-to-git push verified and checkpointed"
                        );
                    }
                    Err(error) => {
                        let _ = self.db.hold_svn_to_git_reconciliation(
                            rid,
                            &op.id,
                            &format!(
                                "Git push verified but the local checkpoint write failed: {error}"
                            ),
                        );
                        return Err(SyncError::GitPushHeld {
                            reason: "checkpoint_write_failed".into(),
                            detail: format!("Git push verified but checkpoint failed: {error}"),
                        });
                    }
                }
            } else {
                // Legacy path when no repository scope is pinned.
                let record = crate::models::SyncRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    repo_id: self.effective_repo_id().map(|s| s.to_string()),
                    svn_revision: Some(change.revision),
                    git_hash: Some(git_sha.clone()),
                    direction: crate::models::SyncDirection::SvnToGit,
                    author: change.author.clone(),
                    message: change.message.clone(),
                    timestamp: Utc::now(),
                    synced_at: Utc::now(),
                    status: crate::models::SyncRecordStatus::Applied,
                };
                self.db
                    .insert_sync_record(&record)
                    .map_err(SyncError::DatabaseError)?;
                self.db
                    .set_state(&self.svn_rev_key(), &change.revision.to_string())
                    .map_err(SyncError::DatabaseError)?;
                if let Some(rid) = self.effective_repo_id() {
                    self.db
                        .update_repo_watermark(rid, change.revision, &git_sha)
                        .map_err(SyncError::DatabaseError)?;
                    self.db
                        .increment_repo_sync_count(rid)
                        .map_err(SyncError::DatabaseError)?;
                }
            }

            *applied += 1;

            // Audit log for successful sync
            let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
                action: "sync_cycle",
                direction: Some("svn_to_git"),
                svn_rev: Some(change.revision),
                git_sha: Some(&git_sha),
                author: Some(&change.author),
                details: Some(&format!(
                    "synced SVN r{} -> Git {}",
                    change.revision,
                    &git_sha[..8.min(git_sha.len())]
                )),
                success: true,
                repo_id: self.repo_id.as_deref(),
            });

            info!(
                rev = change.revision,
                git_sha = %git_sha,
                git_name = %git_identity.name,
                "synced SVN r{} -> Git {}",
                change.revision,
                &git_sha[..8.min(git_sha.len())]
            );
        }
        for run in &outside_runs[next_outside_run..] {
            self.record_outside_path_run(run).await?;
        }

        Ok(())
    }

    /// Refuse SVN/Git apply while the conflicts table still has blocking rows
    /// for this repository (read from SQLite; do not trust in-cycle detection).
    fn refuse_apply_while_persisted_conflicts_block(&self) -> Result<(), SyncError> {
        #[cfg(debug_assertions)]
        if self.persisted_conflict_gate_test_bypass_enabled() {
            return Ok(());
        }
        let _ = self
            .db
            .attribute_null_conflict_repo_ids()
            .map_err(SyncError::DatabaseError)?;
        let unattributed_rows = self
            .db
            .unattributed_null_conflict_rows_blocking_apply()
            .map_err(SyncError::DatabaseError)?;
        let (count, file_path) = match self.effective_repo_id() {
            Some(rid) => {
                let count = self
                    .db
                    .count_conflicts_blocking_apply_for_repo(rid)
                    .map_err(SyncError::DatabaseError)?;
                let file_path = self
                    .db
                    .first_conflict_blocking_apply_for_repo(rid)
                    .map_err(SyncError::DatabaseError)?
                    .map(|(_, path)| path)
                    .unwrap_or_else(|| "unknown".into());
                (count, file_path)
            }
            None => {
                let count = self
                    .db
                    .count_conflicts_blocking_apply_unscoped()
                    .map_err(SyncError::DatabaseError)?;
                let file_path = self
                    .db
                    .first_conflict_blocking_apply_unscoped()
                    .map_err(SyncError::DatabaseError)?
                    .map(|(_, path)| path)
                    .unwrap_or_else(|| "unknown".into());
                (count, file_path)
            }
        };
        if count == 0 {
            return Ok(());
        }
        let legacy_hint = if unattributed_rows.is_empty() {
            String::new()
        } else {
            let described = unattributed_rows
                .iter()
                .map(|(id, path)| format!("id={id} path={path}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "; unattributed legacy conflict row id(s): {described} (set conflicts.repo_id to the owning repository id or dismiss each row)"
            )
        };
        Err(SyncError::UnresolvableConflict {
            file_path,
            detail: format!(
                "{count} persisted conflict row(s) block apply; only resolved or dismissed rows allow SVN/Git mutation{legacy_hint}"
            ),
        })
    }

    /// Issue the one recorded SVN→Git push after observe-first resume, or
    /// finalize a unique match that landed before the worker ran.
    ///
    /// Re-reads the remote first. Conflict and unavailable stay held without a
    /// push, watermark, mapping, or remote mutation. The local branch tip must
    /// still be the recorded intended commit — this is not a new SHA and not a
    /// blind re-push.
    fn resume_authorized_svn_to_git_push(&self, stats: &mut SyncStats) -> Result<(), SyncError> {
        let Some(rid) = self.effective_repo_id() else {
            return Ok(());
        };
        self.refuse_apply_while_persisted_conflicts_block()?;
        let Some(op) = self
            .db
            .active_git_push_operation(rid)
            .map_err(SyncError::DatabaseError)?
        else {
            return Ok(());
        };
        if op.state != GitPushOperationState::ReconciliationRequired || !op.resume_authorized {
            return Ok(());
        }

        let inspect = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            inspect_svn_to_git_push(&git, &op)
        };
        match inspect {
            GitPushInspect::UniqueMatch { git_sha, git_tree } => {
                let fingerprint = git_push_target_fingerprint(
                    rid,
                    &op.pre_push_git_remote,
                    &op.pre_push_git_branch,
                );
                self.db
                    .finalize_verified_svn_to_git_push_with_author(
                        rid,
                        &op.id,
                        &git_sha,
                        &git_tree,
                        &fingerprint,
                        Some(op.published_author(&self.git_client)?),
                    )
                    .map_err(SyncError::DatabaseError)?;
                self.record_resumed_svn_to_git_push(&op, &git_sha, false);
                stats.svn_to_git_count += 1;
                return Ok(());
            }
            GitPushInspect::Conflict { reason } | GitPushInspect::Unavailable { reason } => {
                let _ = self
                    .db
                    .note_git_push_reconciliation_reason(rid, &op.id, &reason);
                return Err(SyncError::GitPushHeld {
                    reason: "reconciliation_required".into(),
                    detail: reason,
                });
            }
            GitPushInspect::AbsentUnchanged => {}
        }

        let local_tip = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            let spec = format!("refs/heads/{}", op.pre_push_git_branch);
            let output = Command::new("git")
                .args(["rev-parse", "--verify", &spec])
                .current_dir(git.repo_path())
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .map_err(|e| SyncError::GitError(crate::errors::GitError::IoError(e)))?;
            if !output.status.success() {
                let detail = format!(
                    "could not read local branch {} for the recorded push",
                    op.pre_push_git_branch
                );
                let _ = self
                    .db
                    .note_git_push_reconciliation_reason(rid, &op.id, &detail);
                return Err(SyncError::GitPushHeld {
                    reason: "intended_commit_unreadable".into(),
                    detail,
                });
            }
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        if local_tip != op.intended_local_git_sha {
            let detail = format!(
                "bridge branch {} is {local_tip} but the recorded intended commit was {}",
                op.pre_push_git_branch, op.intended_local_git_sha
            );
            let _ = self
                .db
                .note_git_push_reconciliation_reason(rid, &op.id, &detail);
            return Err(SyncError::GitPushHeld {
                reason: "intended_commit_not_at_branch_tip".into(),
                detail,
            });
        }
        let local_tree = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            observed_git_tree(&git, &op.intended_local_git_sha).map_err(SyncError::GitError)?
        };
        if local_tree != op.intended_local_git_tree {
            let detail = format!(
                "recorded intended tree {} does not match local tree {local_tree}",
                op.intended_local_git_tree
            );
            let _ = self
                .db
                .note_git_push_reconciliation_reason(rid, &op.id, &detail);
            return Err(SyncError::GitPushHeld {
                reason: "intended_tree_mismatch".into(),
                detail,
            });
        }

        // The Git LFS objects of what this push publishes must be on the remote
        // before the branch names the commit. The first attempt may have stopped
        // before or during its upload, and the push below runs no hook, so
        // nothing else would send them. They are read from the commit itself,
        // and uploading an object the remote already has sends nothing.
        //
        // What the push publishes is bounded by the commit the remote branch
        // was at. When the bridge checkout does not hold that commit it is
        // fetched; if it still cannot be read, the pair is held on that, which
        // is not an upload failure. Neither hold withdraws the authorization
        // to resume: the next cycle starts here again.
        let uploaded = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            let list = || {
                svn_content::unpublished_lfs_objects(
                    git.repo_path(),
                    &op.intended_local_git_sha,
                    &op.pre_push_git_sha,
                    &op.pre_push_git_remote,
                    &op.pre_push_git_branch,
                )
            };
            let listed = match list() {
                Err(svn_content::UnpublishedLfsError::PublishedTipUnknown(_)) => {
                    let fetched = git.fetch(
                        &op.pre_push_git_remote,
                        git.stored_http_auth_token().as_deref(),
                    );
                    match (list(), fetched) {
                        (
                            Err(svn_content::UnpublishedLfsError::PublishedTipUnknown(unknown)),
                            fetched,
                        ) => {
                            let detail = match fetched {
                                Ok(()) => format!(
                                    "{unknown}, also after a fetch from {}; the recorded push was not attempted",
                                    op.pre_push_git_remote
                                ),
                                Err(error) => format!(
                                    "{unknown}, and the fetch from {} failed: {error}; the recorded push was not attempted",
                                    op.pre_push_git_remote
                                ),
                            };
                            // Nothing was pushed and nothing about the
                            // recorded outcome changed: the resume stays
                            // authorized, as for a failed upload below, and
                            // the next cycle tries the fetch again.
                            let _ = self.db.hold_svn_to_git_reconciliation(rid, &op.id, &detail);
                            return Err(SyncError::GitPushHeld {
                                reason: "recorded_remote_tip_unavailable".into(),
                                detail,
                            });
                        }
                        (listed, _) => listed,
                    }
                }
                listed => listed,
            };
            listed
                .map_err(|error| match error {
                    svn_content::UnpublishedLfsError::PublishedTipUnknown(reason)
                    | svn_content::UnpublishedLfsError::Refused(reason) => reason,
                })
                .and_then(|oids| {
                    crate::lfs::push_lfs_objects(
                        git.repo_path(),
                        &op.pre_push_git_remote,
                        &oids,
                        git.stored_http_auth_token().as_deref(),
                    )
                })
        };
        if let Err(reason) = uploaded {
            // Nothing was pushed: the resume stays authorized and the next
            // cycle tries again.
            let detail = format!(
                "the Git LFS objects of the recorded commit {} could not be put on the Git remote, and the branch was not pushed: {reason}",
                op.intended_local_git_sha
            );
            let _ = self.db.hold_svn_to_git_reconciliation(rid, &op.id, &detail);
            return Err(SyncError::GitPushHeld {
                reason: "lfs_upload_failed".into(),
                detail,
            });
        }

        self.db
            .begin_svn_to_git_push(op.intent())
            .map_err(SyncError::DatabaseError)?;

        let push_result = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            // No local hook runs on this push either, for the reasons given at
            // the first attempt: a Git LFS pre-push hook left in the checkout
            // or in a shared hooks directory refuses a file that merely holds
            // pointer text, and the objects were uploaded just above.
            git.push_without_hooks(&op.pre_push_git_remote, &op.pre_push_git_branch)
                .map_err(SyncError::GitError)
        };
        if let Err(push_err) = push_result {
            let detail = format!("git push failed after resume was authorized: {push_err}");
            let _ = self.db.hold_svn_to_git_reconciliation(rid, &op.id, &detail);
            return Err(SyncError::GitPushHeld {
                reason: "push_outcome_uncertain".into(),
                detail,
            });
        }

        let (observed_sha, observed_tree) = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            let observed_sha =
                observed_git_ref(&git, &op.pre_push_git_remote, &op.pre_push_git_branch)
                    .map_err(SyncError::GitError)?;
            let observed_tree =
                observed_git_tree(&git, &observed_sha).map_err(SyncError::GitError)?;
            (observed_sha, observed_tree)
        };
        if observed_sha != op.intended_local_git_sha {
            let detail = format!(
                "remote ref {} is {observed_sha} but intended local commit was {}",
                op.pre_push_git_branch, op.intended_local_git_sha
            );
            let _ = self.db.hold_svn_to_git_reconciliation(rid, &op.id, &detail);
            return Err(SyncError::GitPushHeld {
                reason: "observed_ref_mismatch".into(),
                detail,
            });
        }
        if observed_tree != op.intended_local_git_tree {
            let detail = format!(
                "remote commit tree {observed_tree} does not match intended local tree {}",
                op.intended_local_git_tree
            );
            let _ = self.db.hold_svn_to_git_reconciliation(rid, &op.id, &detail);
            return Err(SyncError::GitPushHeld {
                reason: "observed_tree_mismatch".into(),
                detail,
            });
        }
        match op.confirm_team(&self.db, &self.git_client, &observed_sha, &observed_tree) {
            Ok(_) => {
                self.record_resumed_svn_to_git_push(&op, &observed_sha, true);
                stats.svn_to_git_count += 1;
                Ok(())
            }
            Err(error) => {
                let _ = self.db.hold_svn_to_git_reconciliation(
                    rid,
                    &op.id,
                    &format!("Git push verified but the local checkpoint write failed: {error}"),
                );
                Err(SyncError::GitPushHeld {
                    reason: "checkpoint_write_failed".into(),
                    detail: format!("Git push verified but checkpoint failed: {error}"),
                })
            }
        }
    }

    fn record_resumed_svn_to_git_push(
        &self,
        op: &GitPushOperation,
        git_sha: &str,
        issued_push: bool,
    ) {
        let details = if issued_push {
            format!(
                "resumed the one recorded SVN r{} -> Git {} push",
                op.source_svn_rev,
                &git_sha[..8.min(git_sha.len())]
            )
        } else {
            format!(
                "finalized the recorded SVN r{} -> Git {} push without a second push",
                op.source_svn_rev,
                &git_sha[..8.min(git_sha.len())]
            )
        };
        let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
            action: "sync_cycle",
            direction: Some("svn_to_git"),
            svn_rev: Some(op.source_svn_rev),
            git_sha: Some(git_sha),
            author: Some(&op.source_svn_author),
            details: Some(&details),
            success: true,
            repo_id: self.repo_id.as_deref(),
        });
        info!(
            rev = op.source_svn_rev,
            git_sha = %git_sha,
            issued_push,
            "resumed recorded SVN-to-Git push"
        );
    }

    // -----------------------------------------------------------------------
    // Git -> SVN
    // -----------------------------------------------------------------------

    /// Apply Git changes to the SVN repository.
    ///
    /// For each Git commit:
    /// 1. Get the changed files from the commit.
    /// 2. Copy changed files into the SVN working copy.
    /// 3. Stage additions/deletions with `svn add`/`svn rm`.
    /// 4. Commit to SVN with a `[reposync]` marker.
    /// 5. Only then record the sync in the database.
    fn blocking_git_push_hold(&self, op: &GitPushOperation) -> Option<SyncError> {
        if op.state == GitPushOperationState::ReconciliationRequired && !op.resume_authorized {
            return Some(SyncError::GitPushHeld {
                reason: "reconciliation_required".into(),
                detail: op
                    .outcome_detail
                    .clone()
                    .unwrap_or_else(|| "held SVN-to-Git push requires explicit reconcile".into()),
            });
        }
        if !op.state.is_terminal() && op.state != GitPushOperationState::Running {
            return Some(SyncError::GitPushHeld {
                reason: "unfinished_write".into(),
                detail: "an unfinished SVN-to-Git push is still active".into(),
            });
        }
        None
    }

    #[cfg(debug_assertions)]
    fn git_push_fixture_flag(&self, var: &str, repo_id: &str) -> bool {
        let scoped = format!("{}__{}", var, repo_id);
        if std::env::var(&scoped).is_ok() {
            return true;
        }
        std::env::var(var).ok().as_deref() == Some(repo_id)
    }

    fn blocking_svn_commit_hold(&self, op: &SvnCommitOperation) -> Option<SyncError> {
        if op.state == SvnCommitOperationState::ReconciliationRequired && !op.resume_authorized {
            return Some(SyncError::SvnCommitHeld {
                reason: "reconciliation_required".into(),
                detail: op
                    .outcome_detail
                    .clone()
                    .unwrap_or_else(|| "held Git-to-SVN commit requires explicit reconcile".into()),
            });
        }
        if !op.state.is_terminal() && op.state != SvnCommitOperationState::Running {
            return Some(SyncError::SvnCommitHeld {
                reason: "unfinished_write".into(),
                detail: "an unfinished Git-to-SVN commit is still active".into(),
            });
        }
        None
    }

    fn blocking_cycle_mapping_hold(&self, op: &TeamCycleMappingOperation) -> Option<SyncError> {
        if op.state == TeamCycleMappingState::ReconciliationRequired && !op.resume_authorized {
            return Some(SyncError::CycleMappingHeld {
                reason: "reconciliation_required".into(),
                detail: op.outcome_detail.clone().unwrap_or_else(|| {
                    "held team cycle mapping requires explicit reconcile".into()
                }),
            });
        }
        if !op.state.is_terminal() && op.state != TeamCycleMappingState::Running {
            return Some(SyncError::CycleMappingHeld {
                reason: "unfinished_mapping".into(),
                detail: "an unfinished team cycle mapping is still active".into(),
            });
        }
        None
    }

    fn cycle_mapping_pre_write_watermarks(&self, rid: &str) -> Result<(i64, String), SyncError> {
        let (svn_rev, git_sha) = self
            .db
            .get_repo_watermark(rid)
            .map_err(SyncError::DatabaseError)?;
        Ok((svn_rev, git_sha))
    }

    fn record_team_cycle_mapping(
        &self,
        intent: TeamCycleMappingIntent<'_>,
        observed_proof: Option<serde_json::Value>,
    ) -> Result<(), SyncError> {
        let rid = intent.repo_id;
        let op = self
            .db
            .begin_team_cycle_mapping(intent)
            .map_err(SyncError::DatabaseError)?;
        #[cfg(debug_assertions)]
        if self.cycle_mapping_fixture_flag("REPOSYNC_CYCLE_MAPPING_CHECKPOINT_FAIL", rid) {
            let _ = self.db.hold_team_cycle_mapping_reconciliation(
                rid,
                &op.id,
                "mapping intent recorded but the local checkpoint write failed",
            );
            return Err(SyncError::CycleMappingHeld {
                reason: "checkpoint_write_failed".into(),
                detail: "fixture: mapping intent could not be checkpointed".into(),
            });
        }
        match self
            .db
            .confirm_team_cycle_mapping(rid, &op.id, observed_proof)
        {
            Ok(_) => Ok(()),
            Err(error) => {
                let _ = self.db.hold_team_cycle_mapping_reconciliation(
                    rid,
                    &op.id,
                    &format!("mapping verified but the local checkpoint write failed: {error}"),
                );
                Err(SyncError::CycleMappingHeld {
                    reason: "checkpoint_write_failed".into(),
                    detail: error.to_string(),
                })
            }
        }
    }

    #[cfg(debug_assertions)]
    fn cycle_mapping_fixture_flag(&self, var: &str, repo_id: &str) -> bool {
        let scoped = format!("{}__{}", var, repo_id);
        if std::env::var(&scoped).is_ok() {
            return true;
        }
        std::env::var(var).ok().as_deref() == Some(repo_id)
    }

    #[cfg(debug_assertions)]
    fn svn_commit_fixture_flag(&self, var: &str, repo_id: &str) -> bool {
        let scoped = format!("{}__{}", var, repo_id);
        if std::env::var(&scoped).is_ok() {
            return true;
        }
        // Legacy single-threaded harness: one global var names the target repo.
        std::env::var(var).ok().as_deref() == Some(repo_id)
    }

    async fn persist_git_to_svn_intent(
        &self,
        change: &GitChangeSet,
        file_contents: &[(String, String, Option<Vec<u8>>)],
        svn_wc: &std::path::Path,
        svn: &SvnClient,
    ) -> Result<Option<SvnCommitOperation>, SyncError> {
        let Some(rid) = self.effective_repo_id() else {
            return Ok(None);
        };
        let (parent, tree) = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            git.commit_parent_and_tree(&change.sha)
                .map_err(SyncError::GitError)?
        };
        let info = svn.info().await.map_err(SyncError::SvnError)?;
        let snapshot = tempfile::tempdir()
            .map_err(|e| SyncError::SvnError(crate::errors::SvnError::IoError(e)))?;
        let io = |e: std::io::Error| SyncError::SvnError(crate::errors::SvnError::IoError(e));
        // Both trees are taken as SVN stores them (keywords unexpanded, no
        // line-ending translation) and hashed without following a link. The
        // working copy itself holds expanded keywords in files this commit
        // does not touch, and the revision SVN creates expands them in the
        // files it does, so the working files cannot be compared directly.
        let exported = snapshot.path().join("pre-write");
        svn.export_exact("", info.latest_rev, &exported)
            .await
            .map_err(SyncError::SvnError)?;
        let pre_write_tree = crate::svn_commit::stored_tree_hash(&exported).map_err(io)?;
        let intended = snapshot.path().join("intended");
        svn.export_working_copy_stored(svn_wc, &intended)
            .await
            .map_err(SyncError::SvnError)?;
        // SVN must be about to store the bytes Git holds. An `svn:eol-style`
        // or `svn:keywords` property on a file can make it store others.
        for (action, path, content) in file_contents {
            let (false, Some(content)) = (action == "D", content) else {
                continue;
            };
            // Read without following a link in any component of the path.
            let same =
                match crate::svn_commit::node_without_following(&intended, path).map_err(io)? {
                    #[cfg(unix)]
                    Some((stored, meta)) if meta.file_type().is_symlink() => {
                        use std::os::unix::ffi::OsStrExt;
                        std::fs::read_link(&stored)
                            .is_ok_and(|target| target.as_os_str().as_bytes() == content.as_slice())
                    }
                    Some((stored, meta)) if meta.is_file() => {
                        std::fs::read(&stored).map_err(io)? == *content
                    }
                    _ => false,
                };
            if !same {
                return Err(self.record_history_block(
                    "svn_would_store_other_bytes",
                    &format!(
                        "SVN would not store the bytes Git commit {} holds for '{path}': an svn:eol-style or svn:keywords property on that file changes them, or SVN changed the file while this commit was being prepared. Nothing was written to SVN",
                        change.sha
                    ),
                    Some(&change.sha),
                    None,
                    None,
                    None,
                ));
            }
        }
        // The intended tree is the pre-write tree with this commit's paths
        // laid over it, so every other path keeps the bytes SVN holds.
        crate::svn_commit::overlay_changed_paths(
            &exported,
            &intended,
            file_contents.iter().map(|(_, path, _)| path.as_str()),
        )
        .map_err(io)?;
        let mut intended_tree = crate::svn_commit::stored_tree_hash(&exported).map_err(io)?;
        // An operation journalled before trees were taken in stored form, and
        // authorised to resume, is matched in the form it was recorded in.
        let resumes_older_form = self
            .db
            .latest_svn_commit_operation(rid)
            .map_err(SyncError::DatabaseError)?
            .is_some_and(|op| {
                op.resume_authorized
                    && op.source_git_sha == change.sha
                    && !op
                        .intended_svn_tree
                        .starts_with(crate::svn_commit::STORED_TREE_PREFIX)
            });
        let pre_write_tree = if resumes_older_form {
            let plain = snapshot.path().join("pre-write-plain");
            svn.carrying_links()
                .export("", info.latest_rev, &plain)
                .await
                .map_err(SyncError::SvnError)?;
            intended_tree = crate::svn_commit::hash_regular_file_tree(svn_wc).map_err(io)?;
            crate::svn_commit::hash_regular_file_tree(&plain).map_err(io)?
        } else {
            pre_write_tree
        };
        // `file_contents` is the pre-mutation projected set — the same paths
        // that were staged into this working copy.
        let projection = self.no_target_projection();
        let fingerprint =
            svn_commit_target_fingerprint(rid, &info.uuid, svn.url(), &info.url, &projection);
        let identity = crate::path_projection::svn_path_identity(&info.root_url, &info.url)
            .map_err(SyncError::SvnError)?;
        let op = self
            .db
            .begin_git_to_svn_commit(SvnCommitIntent {
                repo_id: rid,
                initiator_id: "team_worker",
                request_id: &change.sha,
                target_fingerprint: &fingerprint,
                source_git_sha: &change.sha,
                source_git_parent: parent.as_deref(),
                source_git_tree: &tree,
                target_svn_uuid: &info.uuid,
                target_svn_path: &info.url,
                target_svn_root_url: &identity.root_url,
                target_svn_branch_path: &identity.branch_path,
                pre_write_svn_rev: info.latest_rev,
                pre_write_svn_tree: &pre_write_tree,
                projection: &projection,
                intended_changed_paths: intended_paths_from_contents(file_contents),
                intended_svn_tree: &intended_tree,
                author: &change.author_name,
                source_message: &change.message,
            })
            .map_err(SyncError::DatabaseError)?;
        Ok(Some(op))
    }

    async fn sync_git_to_svn(
        &self,
        git_changes: &[GitChangeSet],
        batch_continuation: Option<&GitReplayBatchContinuation>,
        writer_window: &crate::db::ordinary_writer_windows::OrdinaryWriterWindow<'_>,
    ) -> Result<usize, SyncError> {
        let mut count = 0;
        if !git_changes.is_empty() {
            self.require_lfs_for_threshold("SVN")?;
        }
        let resume_sha = if let Some(rid) = self.effective_repo_id() {
            match self
                .db
                .active_svn_commit_operation(rid)
                .map_err(SyncError::DatabaseError)?
            {
                Some(op) => {
                    if let Some(error) = self.blocking_svn_commit_hold(&op) {
                        return Err(error);
                    }
                    if op.state == SvnCommitOperationState::ReconciliationRequired
                        && op.resume_authorized
                    {
                        Some(op.source_git_sha.clone())
                    } else {
                        None
                    }
                }
                None => None,
            }
        } else {
            None
        };

        // Reuse a single SVN working copy across all commits (P4 optimization).
        // Create the tempdir once and use `svn update` between commits instead
        // of a fresh `checkout_head` per commit.
        let svn_wc_dir = tempfile::tempdir()
            .map_err(|e| SyncError::SvnError(crate::errors::SvnError::IoError(e)))?;
        let mut svn_wc_initialized = false;

        for change in git_changes {
            if let Some(allowed) = resume_sha.as_deref() {
                if change.sha != allowed {
                    debug!(
                        sha = %change.sha,
                        allowed,
                        "skipping Git commit while one held write is authorized to resume"
                    );
                    continue;
                }
            }
            if self.should_skip_incoming_git_commit(&change.sha, &change.message)? {
                continue;
            }

            let svn_username = self
                .identity_mapper
                .git_to_svn(&change.author_name, &change.author_email)
                .map_err(SyncError::IdentityError)?;

            // 1. Get changed files and their contents from the Git commit.
            //    Lock is scoped in a block so the guard is dropped before any
            //    .await (std::sync::MutexGuard is !Send).
            let raw_inputs: Vec<GitToSvnInputChange> = change
                .changed_files
                .iter()
                .map(|f| GitToSvnInputChange {
                    action: f.action.clone(),
                    path: f.path.clone(),
                    content: None,
                    rename_from: f.rename_from.clone(),
                })
                .collect();

            // 1b. Project the typed changeset BEFORE any SVN working-copy
            // mutation or out-of-scope Git blob read. Allow prefixes, blocked
            // patterns, and deletes share one component-aware matcher. Staging,
            // verification, journal, and receipts below consume this same
            // included set.
            let mut projected = project_git_to_svn_changeset(
                raw_inputs,
                &self.allowed_paths,
                &self.blocked_patterns,
            )
            .map_err(|err| {
                SyncError::GitError(crate::errors::GitError::ApplyFailed(err.to_string()))
            })?;
            if !projected.excluded.is_empty() {
                let violations =
                    projected.exclusion_messages(&self.allowed_paths, &self.blocked_patterns);
                for (action, path) in &projected.excluded {
                    debug!(
                        sha = %change.sha,
                        action = %action,
                        path = %path,
                        "projection: excluding path from Git→SVN write"
                    );
                }
                if projected.is_empty() {
                    warn!(
                        sha = %change.sha,
                        violations = ?violations,
                        "skipping entire commit: all files are outside the active projection"
                    );
                    let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
                        action: "path_violation_skipped",
                        direction: Some("git_to_svn"),
                        svn_rev: None,
                        git_sha: Some(&change.sha),
                        author: Some(&change.author_name),
                        details: Some(&format!(
                            "Skipped entire commit {}: {}",
                            &change.sha[..8.min(change.sha.len())],
                            violations.join("; ")
                        )),
                        success: false,
                        repo_id: self.effective_repo_id(),
                    });
                } else {
                    warn!(
                        sha = %change.sha,
                        violations = ?violations,
                        valid_files = projected.included.len(),
                        "projection: {} file(s) outside scope, {} in-scope file(s) remain",
                        projected.excluded.len(),
                        projected.included.len(),
                    );
                    let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
                        action: "path_violation_filtered",
                        direction: Some("git_to_svn"),
                        svn_rev: None,
                        git_sha: Some(&change.sha),
                        author: Some(&change.author_name),
                        details: Some(&format!(
                            "Commit {} filtered: removed {} violating file(s), synced {} valid file(s). Violations: {}",
                            &change.sha[..8.min(change.sha.len())],
                            projected.excluded.len(),
                            projected.included.len(),
                            violations.join("; ")
                        )),
                        success: true,
                        repo_id: self.effective_repo_id(),
                    });
                }
            }
            {
                let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                // A submodule is a pointer to a commit in another repository.
                // SVN has nothing to hold it, so a commit that adds one or moves
                // its pointer waits for a skip. A commit that removes one needs
                // nothing from SVN, which never held it.
                for item in &projected.included {
                    if let Some(commit) = git
                        .submodule_at(&change.sha, &item.path)
                        .map_err(SyncError::GitError)?
                    {
                        return Err(self.record_history_block(
                            "git_submodule",
                            &format!(
                                "Git commit {} adds the submodule '{}' or moves its pointer, to commit {commit}. Submodules do not cross to SVN; nothing was written. Skipping this commit lets the pair continue",
                                change.sha, item.path
                            ),
                            Some(&change.sha),
                            None,
                            None,
                            None,
                        ));
                    }
                }
                for item in &mut projected.included {
                    if item.action == "D" {
                        continue;
                    }
                    #[cfg(debug_assertions)]
                    let bridge = git.repo_path().display().to_string();
                    #[cfg(debug_assertions)]
                    if *self.git_blob_read_recording_enabled.lock().unwrap() {
                        self.git_blob_reads_recorded
                            .lock()
                            .unwrap()
                            .push(item.path.clone());
                    }
                    #[cfg(debug_assertions)]
                    let read = if self.git_content_read_test_fault_matches(
                        &change.sha,
                        &bridge,
                        &item.path,
                    ) {
                        Err(crate::errors::GitError::RefNotFound(item.path.clone()))
                    } else {
                        git.get_file_content_at_commit(&change.sha, &item.path)
                    };
                    #[cfg(not(debug_assertions))]
                    let read = git.get_file_content_at_commit(&change.sha, &item.path);
                    item.content = Some(read.map_err(SyncError::GitError)?.ok_or_else(|| {
                        SyncError::GitError(crate::errors::GitError::RefNotFound(item.path.clone()))
                    })?);
                    // A link's blob is its target, not file content: it is never
                    // an LFS pointer and no attribute filters it.
                    let is_link = git
                        .changed_entry_modes(&change.sha, &item.path)
                        .map_err(SyncError::GitError)?
                        .1
                        == Some(0o120000);
                    if is_link {
                        continue;
                    }
                    // The SVN writer below consumes committed blobs, never
                    // working-tree bytes (the checkout does not smudge). What
                    // this blob gives SVN is decided for this exact source
                    // commit, not for HEAD or the index (which may be a later
                    // commit): its own bytes, or the proven object of a
                    // complete Git LFS pointer. Anything else is held.
                    let hydrated = {
                        let content = item.content.as_deref().unwrap_or_default();
                        match self.classify_git_blob_for_svn(
                            &git,
                            &change.sha,
                            &item.path,
                            content,
                        )? {
                            GitBlobForSvn::Literal => None,
                            GitBlobForSvn::LfsObject(pointer) => {
                                let bytes = tokio::task::block_in_place(|| {
                                    self.lfs_object_for_svn(
                                        &git,
                                        &change.sha,
                                        &item.path,
                                        content,
                                        &pointer,
                                    )
                                })?;
                                info!(
                                    sha = %change.sha,
                                    path = %item.path,
                                    oid = %pointer.oid,
                                    size = pointer.size,
                                    "Git LFS pointer replaced by its verified object for SVN"
                                );
                                Some(bytes)
                            }
                        }
                    };
                    if let Some(bytes) = hydrated {
                        item.content = Some(bytes);
                    }
                }
            }
            let mut file_contents = projected.into_file_contents();
            self.apply_conflict_overrides_to_git_replay(&change.sha, &mut file_contents)?;
            let file_contents = file_contents;
            for (_, path, _) in &file_contents {
                crate::svn::operand::validate_relative_path(path).map_err(SyncError::SvnError)?;
            }
            if let Err(violations) = validate_file_paths_impl(
                &self.allowed_paths,
                &self.blocked_patterns,
                &file_contents,
            ) {
                return Err(self.record_history_block(
                    "projected_changeset_inconsistent",
                    &format!(
                        "projected Git→SVN set still contains out-of-scope paths: {}",
                        violations.join("; ")
                    ),
                    Some(&change.sha),
                    None,
                    None,
                    None,
                ));
            }

            // The bridge maps regular files (their bytes and the executable
            // bit, which is `svn:executable` in SVN) and links, which are
            // `svn:special` in SVN. A link's target is data and is never
            // resolved. A submodule cannot be acknowledged by an empty SVN
            // status or by a no-target receipt.
            let mut executable_by_path: Vec<(String, bool, bool)> = Vec::new();
            let mut link_paths: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            // A submodule deletion cannot authorize removal of an SVN file.
            let mut submodule_folders = std::collections::BTreeSet::new();
            // Paths Git holds as a folder after this commit.
            let mut folder_paths: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            {
                let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
                for (_, path, content) in &file_contents {
                    let (previous, current) = git
                        .changed_entry_modes(&change.sha, path)
                        .map_err(SyncError::GitError)?;
                    // A folder on one side is the other half of a swap between
                    // a file and a folder: this path itself is added or deleted.
                    if current == Some(0o040000) {
                        folder_paths.insert(path.clone());
                        if previous == Some(0o160000) {
                            submodule_folders.insert(path.as_str());
                        }
                    }
                    // A submodule this commit removes, or turns into a folder,
                    // never reached SVN. Nothing is written for this path
                    // itself; a folder's files are entries of their own.
                    if previous == Some(0o160000)
                        && (current.is_none() || current == Some(0o040000))
                    {
                        continue;
                    }
                    // A submodule that was here before never reached SVN, so for
                    // SVN this path held nothing.
                    let previous = previous.filter(|mode| *mode != 0o040000 && *mode != 0o160000);
                    let current = current.filter(|mode| *mode != 0o040000);
                    if (previous.is_none() && current.is_none())
                        || previous
                            .into_iter()
                            .chain(current)
                            .any(|mode| mode != 0o100644 && mode != 0o100755 && mode != 0o120000)
                    {
                        return Err(self.record_history_block("unsupported_git_semantics",
                            &format!("'{path}' is a submodule or another entry that is not a file or a link in this Git commit; only files and links cross to SVN"),
                            Some(&change.sha), None, None, None));
                    }
                    // A conflict decision replaces the content of this path with
                    // decided text. That text is a file, not a link target.
                    let decided = current == Some(0o120000)
                        && content.as_ref().is_some_and(|decided| {
                            git.get_file_content_at_commit(&change.sha, path)
                                .ok()
                                .flatten()
                                .is_none_or(|blob| blob != *decided)
                        });
                    if git_link_for_svn(path, current.filter(|_| !decided)).map_err(|reason| {
                        self.record_history_block(reason, &format!(
                            "Git commit {} would carry a link at '{path}', a name Git reserves for its rules. Nothing was written to SVN", change.sha
                        ), Some(&change.sha), None, None, None)
                    })? {
                        if let Some(target) = content {
                            if target.is_empty()
                                || target.len() > MAX_LINK_TARGET_BYTES
                                || std::str::from_utf8(target).is_err()
                                || target.contains(&0)
                                || target.contains(&b'\n')
                            {
                                return Err(self.record_history_block("unsupported_git_semantics",
                                    &format!("the link '{path}' in Git commit {} has a target SVN cannot store: it is empty, longer than {MAX_LINK_TARGET_BYTES} bytes, not UTF-8, or holds a NUL byte or a line break", change.sha),
                                    Some(&change.sha), None, None, None));
                            }
                            link_paths.insert(path.clone());
                        }
                        continue;
                    }
                    if decided {
                        executable_by_path.push((path.clone(), false, true));
                        continue;
                    }
                    // Only a commit that adds the file or changes its bit decides
                    // `svn:executable`. An edit that leaves the mode alone leaves
                    // SVN's property alone, so a file SVN marked executable before
                    // the bit was carried does not lose it to an unrelated edit.
                    if let Some(mode) = current {
                        executable_by_path.push((
                            path.clone(),
                            mode == 0o100755,
                            previous != current,
                        ));
                    }
                }
            }
            #[cfg(not(unix))]
            if !link_paths.is_empty() {
                return Err(self.record_history_block(
                    "unsupported_git_semantics",
                    "a link cannot be carried to SVN on this platform",
                    Some(&change.sha),
                    None,
                    None,
                    None,
                ));
            }

            if file_contents.is_empty() {
                // All files were filtered out — record a durable no-target mapping.
                if let Some(rid) = self.effective_repo_id() {
                    let (pre_svn_rev, pre_git_sha) =
                        self.cycle_mapping_pre_write_watermarks(rid)?;
                    let projection = self.no_target_projection();
                    let fingerprint = team_cycle_mapping_fingerprint(rid, &projection);
                    let mapping_outcome = if change.changed_files.is_empty() {
                        TeamCycleMappingOutcome::GitEmptyCommit
                    } else {
                        TeamCycleMappingOutcome::GitFiltered
                    };
                    self.record_team_cycle_mapping(
                        TeamCycleMappingIntent {
                            repo_id: rid,
                            initiator_id: "team_worker",
                            request_id: &change.sha,
                            target_fingerprint: &fingerprint,
                            direction: TeamCycleMappingDirection::GitToSvn,
                            outcome: mapping_outcome,
                            source_svn_rev: None,
                            source_git_sha: Some(&change.sha),
                            pre_write_svn_rev: pre_svn_rev,
                            pre_write_git_sha: &pre_git_sha,
                            projection: &projection,
                            intended_target_proof: None,
                        },
                        None,
                    )?;
                    self.append_git_replay_handled_commit(batch_continuation, &change.sha)?;
                } else {
                    self.db
                        .set_state("last_git_hash", &change.sha)
                        .map_err(SyncError::DatabaseError)?;
                }
                continue;
            }

            #[cfg(debug_assertions)]
            self.test_outbound_pause("REPOSYNC_TEST_BEFORE_GIT_TO_SVN_CHECKOUT", &change.sha)
                .await?;

            // 2. Prepare SVN working copy: checkout on first use, update thereafter.
            let svn_url_for_log;
            {
                let svn = self
                    .svn_client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                svn_url_for_log = svn.url().to_string();
                if !svn_wc_initialized {
                    debug!(
                        sha = %change.sha,
                        svn_url = %svn_url_for_log,
                        wc_path = %svn_wc_dir.path().display(),
                        "checking out SVN HEAD into temp working copy"
                    );
                    svn.checkout_head(svn_wc_dir.path())
                        .await
                        .map_err(SyncError::SvnError)?;
                    svn_wc_initialized = true;
                } else {
                    debug!(sha = %change.sha, "updating SVN working copy to HEAD");
                    svn.update(svn_wc_dir.path())
                        .await
                        .map_err(SyncError::SvnError)?;
                }
            }

            // Links are carried: the working copy and every export below are
            // read without following one.
            let svn_write_client = self
                .svn_client
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .carrying_links();
            svn_write_client
                .require_supported_working_copy(svn_wc_dir.path())
                .await
                .map_err(SyncError::SvnError)?;

            // 3. Copy changed files from Git into the SVN working copy.
            //    If a file is marked as modified ("M") in Git but does not
            //    exist in the SVN working copy, treat it as an add so that
            //    `svn add` is called.  This handles the case where the SVN
            //    repo has fewer files than Git (e.g. freshly created repo).
            use crate::svn::working_copy::NodeKind;
            let mut added_files = Vec::new();
            let mut deleted_files = Vec::new();
            let svn = svn_write_client.clone();
            let wc_io =
                |e: std::io::Error| SyncError::GitError(crate::errors::GitError::IoError(e));

            let confined = crate::svn::working_copy::ConfinedWorkingCopy::open(svn_wc_dir.path())
                .map_err(wc_io)?;
            // Only inspect ancestors on ENOTDIR. A link or an unrelated
            // I/O failure must never be interpreted as an absent child.
            let inspect = |path: &str, action: &str| -> Result<Option<NodeKind>, SyncError> {
                let err = match confined.node_kind(path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => e,
                    result => return result.map_err(wc_io),
                };
                for (at, _) in path.match_indices('/') {
                    let prefix = &path[..at];
                    match confined.node_kind(prefix).map_err(wc_io)? {
                        Some(NodeKind::Directory) => continue,
                        Some(NodeKind::File) if action != "D" => {
                            return Err(self.record_history_block(
                                "svn_file_where_git_has_folder",
                                &format!("Git commit {} needs a folder at '{prefix}', but SVN still holds a file there. Nothing was written to SVN", change.sha),
                                Some(&change.sha), None, None, None));
                        }
                        // A deletion under a file SVN still holds: a skipped
                        // commit left that file, so the child was never in SVN
                        // and there is nothing to delete.
                        Some(NodeKind::File) => return Ok(None),
                        _ => break,
                    }
                }
                Err(wc_io(err))
            };
            // 3a. Deletions first. A path that changes between a file and a
            // folder in one commit is free before what replaces it is written.
            // Nothing is looked up or removed through a link.
            for (action, file_path, _) in &file_contents {
                if action != "D" {
                    continue;
                }
                if submodule_folders.contains(file_path.as_str()) {
                    // Nothing from the pointer reached SVN. Leave any retained
                    // file in place for the child-path check below.
                    continue;
                }
                match inspect(file_path, action)? {
                    Some(NodeKind::File | NodeKind::Link) => deleted_files.push(file_path.as_str()),
                    Some(NodeKind::Directory) if !folder_paths.contains(file_path) => {
                        return Err(self.record_history_block(
                            "svn_folder_holds_other_content",
                            &format!(
                                "Git commit {} deletes the file '{file_path}', and SVN holds a folder at that path; nothing was written to SVN",
                                change.sha
                            ),
                            Some(&change.sha),
                            None,
                            None,
                            None,
                        ));
                    }
                    // SVN already holds a folder here, as Git now does.
                    Some(NodeKind::Directory) | None => {
                        debug!(
                            file_path = %file_path,
                            "skipping delete: no file at this path in the SVN working copy"
                        );
                    }
                }
            }
            if !deleted_files.is_empty() {
                debug!(sha = %change.sha, count = deleted_files.len(), "staging deletions");
                svn.rm(svn_wc_dir.path(), &deleted_files)
                    .await
                    .map_err(SyncError::SvnError)?;
            }
            // 3b. Look at every path to be written before the first is changed.
            struct PlannedWrite<'a> {
                action: &'a str,
                path: &'a str,
                content: &'a [u8],
                is_link: bool,
                existing: Option<NodeKind>,
            }
            let mut writes: Vec<PlannedWrite<'_>> = Vec::new();
            for (action, file_path, content) in &file_contents {
                let (false, Some(content)) = (action == "D", content) else {
                    continue;
                };
                let existing = inspect(file_path, action)?;
                if existing == Some(NodeKind::File)
                    && !link_paths.contains(file_path)
                    && mixed_line_endings(content)
                    && native_eol(&svn, svn_wc_dir.path(), file_path).await?
                {
                    return Err(self.record_history_block("svn_eol_style_mixed_endings",
                        &format!("Git commit {} mixes line endings in '{file_path}', which has svn:eol-style native. Use LF throughout. Nothing was written to SVN", change.sha),
                        Some(&change.sha), None, None, None));
                }
                debug!(
                    sha = %change.sha,
                    action = %action,
                    file_path = %file_path,
                    existing = ?existing,
                    "processing file change"
                );
                writes.push(PlannedWrite {
                    action: action.as_str(),
                    path: file_path.as_str(),
                    content: content.as_slice(),
                    is_link: link_paths.contains(file_path),
                    existing,
                });
            }
            // 3c. Where SVN holds another type of node at a path, remove it so
            // that the path is replaced in the same revision. A folder is only
            // removed when this commit emptied it: SVN content Git does not
            // have is never deleted on Git's behalf.
            let mut replaced: Vec<&str> = Vec::new();
            for write in &writes {
                let (file_path, is_link) = (write.path, write.is_link);
                match write.existing {
                    Some(NodeKind::Directory) => {
                        if let Some(other) = confined.first_entry_below(file_path).map_err(wc_io)? {
                            return Err(self.record_history_block(
                                "svn_folder_holds_other_content",
                                &format!(
                                    "Git commit {} replaces the folder '{file_path}' with a {}, and SVN still holds '{other}' in that folder, which the commit does not remove; nothing was written to SVN",
                                    change.sha,
                                    if is_link { "link" } else { "file" },
                                ),
                                Some(&change.sha),
                                None,
                                None,
                                None,
                            ));
                        }
                        replaced.push(file_path);
                    }
                    Some(NodeKind::File) if is_link => replaced.push(file_path),
                    Some(NodeKind::Link) if !is_link => replaced.push(file_path),
                    _ => {}
                }
            }
            if !replaced.is_empty() {
                debug!(sha = %change.sha, count = replaced.len(), "replacing nodes of another type");
                svn.rm(svn_wc_dir.path(), &replaced)
                    .await
                    .map_err(SyncError::SvnError)?;
            }
            // 3d. Write. A link is written as a link holding Git's target.
            for write in &writes {
                let file_path = write.path;
                if write.is_link {
                    confined
                        .write_link(file_path, write.content)
                        .map_err(wc_io)?;
                } else {
                    confined
                        .write_file(file_path, write.content)
                        .map_err(wc_io)?;
                }
                // A path SVN did not have, or had as another type, must be
                // `svn add`ed even though Git says "M".
                if write.action == "A" || write.existing.is_none() || replaced.contains(&file_path)
                {
                    added_files.push(file_path);
                }
            }

            // 4. Stage changes in SVN.

            // Stage ALL changes at once using `svn add --force .` from the
            // WC root. This recursively adds every unversioned file and
            // directory in one atomic operation, avoiding all E150000
            // parent-node issues. The --force flag makes it a no-op for
            // already-versioned items.
            //
            // A failed add is an operational failure, even if some other
            // nodes were staged. Status alone cannot turn that into a
            // durable no-target outcome.
            if !added_files.is_empty() {
                debug!(sha = %change.sha, count = added_files.len(), "staging additions");

                // Collect all parent directories that need adding, sorted
                // shallowest-first. Then add directories top-down, then files.
                // This guarantees every parent is registered in SVN's WC
                // database before any child is added.
                let mut dirs_to_add: Vec<String> = Vec::new();
                for file_path in &added_files {
                    let p = std::path::Path::new(file_path);
                    let mut cur = p.parent();
                    while let Some(dir) = cur {
                        if dir.as_os_str().is_empty() {
                            break;
                        }
                        let ds = dir.to_string_lossy().to_string();
                        if !dirs_to_add.contains(&ds) {
                            dirs_to_add.push(ds);
                        }
                        cur = dir.parent();
                    }
                }
                // Sort by depth (shallowest first = fewest separators)
                dirs_to_add.sort_by_key(|d| d.matches('/').count());

                // Add each directory individually, shallowest first.
                // --force makes it a no-op for already-versioned dirs.
                for dir in &dirs_to_add {
                    svn.add_directory(svn_wc_dir.path(), dir)
                        .await
                        .map_err(SyncError::SvnError)?;
                }

                // Now add the actual files — parents are guaranteed registered.
                for file in &added_files {
                    #[cfg(debug_assertions)]
                    let fault = std::env::var("REPOSYNC_TEST_SVN_STAGE_FAULT")
                        .ok()
                        .is_some_and(|value| {
                            value
                                == format!(
                                    "{}|{}",
                                    change.sha,
                                    self.git_client
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .repo_path()
                                        .display()
                                )
                        });
                    #[cfg(debug_assertions)]
                    if fault {
                        return Err(SyncError::SvnError(
                            crate::errors::SvnError::WorkingCopyError {
                                path: file.to_string(),
                                detail: "injected SVN staging failure".into(),
                            },
                        ));
                    }
                    svn.add(svn_wc_dir.path(), &[*file])
                        .await
                        .map_err(SyncError::SvnError)?;
                }
            }
            // 4a. The executable bit of each file this commit added or whose mode
            // it changed. SVN keeps the working file's mode in step with
            // `svn:executable`, so the mode on disk says what the working copy
            // holds now. A commit that changes only the bit becomes a property
            // change here.
            #[cfg(unix)]
            for (path, executable, mode_changed) in &executable_by_path {
                use std::os::unix::fs::PermissionsExt;
                // A file Git only edited but SVN did not have is new to SVN, and
                // takes Git's bit like any added file.
                if !mode_changed && !added_files.contains(&path.as_str()) {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(svn_wc_dir.path().join(path)) else {
                    continue; // Not written: an override removed it from this commit.
                };
                if !meta.is_file() || (meta.permissions().mode() & 0o111 != 0) == *executable {
                    continue;
                }
                let args: &[&str] = if *executable {
                    &["propset", "svn:executable", "*", path]
                } else {
                    &["propdel", "svn:executable", path]
                };
                svn.run_svn_in_dir_public(svn_wc_dir.path(), args)
                    .await
                    .map_err(SyncError::SvnError)?;
            }
            #[cfg(not(unix))]
            if executable_by_path
                .iter()
                .any(|(_, executable, _)| *executable)
            {
                return Err(self.record_history_block(
                    "unsupported_git_semantics",
                    "the executable bit cannot be carried to SVN on this platform",
                    Some(&change.sha),
                    None,
                    None,
                    None,
                ));
            }
            // 4b. Check `svn status` to verify there are actual pending changes.
            //     If SVN sees no modifications, skip this commit gracefully
            //     instead of failing to parse an empty commit output.
            let svn_status = svn
                .status_entries(svn_wc_dir.path())
                .await
                .map_err(SyncError::SvnError)?;
            let has_changes = svn_status.iter().any(|entry| {
                matches!(
                    entry.item.as_str(),
                    "added" | "modified" | "deleted" | "replaced"
                ) || entry.properties == "modified"
            });
            if !has_changes {
                warn!(
                    sha = %change.sha,
                    svn_url = %svn_url_for_log,
                    svn_status = ?svn_status,
                    file_count = file_contents.len(),
                    added = added_files.len(),
                    deleted = deleted_files.len(),
                    "no pending SVN changes after copying files — skipping commit \
                     (files may already be in sync or paths may be misaligned)"
                );
                let proof = self
                    .verify_no_svn_delta(&svn, &file_contents, &change.sha)
                    .await?;
                if let Some(rid) = self.effective_repo_id() {
                    let (pre_svn_rev, pre_git_sha) =
                        self.cycle_mapping_pre_write_watermarks(rid)?;
                    let projection = self.no_target_projection();
                    let fingerprint = team_cycle_mapping_fingerprint(rid, &projection);
                    self.record_team_cycle_mapping(
                        TeamCycleMappingIntent {
                            repo_id: rid,
                            initiator_id: "team_worker",
                            request_id: &change.sha,
                            target_fingerprint: &fingerprint,
                            direction: TeamCycleMappingDirection::GitToSvn,
                            outcome: TeamCycleMappingOutcome::GitNoSvnDelta,
                            source_svn_rev: None,
                            source_git_sha: Some(&change.sha),
                            pre_write_svn_rev: pre_svn_rev,
                            pre_write_git_sha: &pre_git_sha,
                            projection: &projection,
                            intended_target_proof: Some(&proof),
                        },
                        Some(proof.clone()),
                    )?;
                    self.append_git_replay_handled_commit(batch_continuation, &change.sha)?;
                } else {
                    self.db
                        .set_state("last_git_hash", &change.sha)
                        .map_err(SyncError::DatabaseError)?;
                }
                continue;
            }

            debug!(
                sha = %change.sha,
                svn_status = ?svn_status,
                "SVN working copy has pending changes, committing"
            );

            // 5. Commit to SVN. The working copy contains only the projected
            // changeset; excluded/blocked paths were never written.
            // Run svn update immediately before commit to minimize the window
            // for E155011 "out of date" errors. The WC may be stale if a
            // previous commit in this batch advanced the server HEAD.
            {
                let svn = self
                    .svn_client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                svn.update(svn_wc_dir.path())
                    .await
                    .map_err(SyncError::SvnError)?;
            }

            let intent = self
                .persist_git_to_svn_intent(change, &file_contents, svn_wc_dir.path(), &svn)
                .await?;
            #[cfg(debug_assertions)]
            if let (Some(rid), Some(op)) = (self.effective_repo_id(), intent.as_ref()) {
                if self.svn_commit_fixture_flag("REPOSYNC_SVN_COMMIT_CRASH_BEFORE", rid) {
                    let _ = self.db.hold_git_to_svn_reconciliation(
                        rid,
                        &op.id,
                        "intent recorded; planned SVN write was not issued",
                    );
                    return Err(SyncError::SvnCommitHeld {
                        reason: "intent_recorded_write_not_issued".into(),
                        detail: "fixture: crash after durable intent and before svn commit".into(),
                    });
                }
            }
            let commit_message = match &intent {
                Some(op) => operation_commit_message(&change.message, &change.sha, &op.id),
                None => format!(
                    "{}\n\n{} synced from Git {}",
                    change.message,
                    SYNC_MARKER,
                    &change.sha[..8.min(change.sha.len())]
                ),
            };
            writer_window
                .mark_unjournalled_publication_possible()
                .map_err(SyncError::DatabaseError)?;
            let mut svn_commit_result = svn
                .commit(svn_wc_dir.path(), &commit_message, &svn_username)
                .await;

            // Retry once on E155011 only when no durable intent exists.
            // A journaled write cannot blindly retry after the pre-write snapshot.
            if intent.is_none() {
                if let Err(ref e) = svn_commit_result {
                    let err_str = e.to_string();
                    if err_str.contains("E155011") || err_str.contains("out of date") {
                        warn!(
                            sha = %change.sha,
                            "svn commit got 'out of date' — updating WC and retrying"
                        );
                        let svn = self
                            .svn_client
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .carrying_links();
                        svn.update(svn_wc_dir.path())
                            .await
                            .map_err(SyncError::SvnError)?;
                        svn_commit_result = svn
                            .commit(svn_wc_dir.path(), &commit_message, &svn_username)
                            .await;
                    }
                }
            }

            // Handle "nothing to commit" gracefully — the SVN working copy
            // was already in sync (e.g. files were already synced by a prior
            // cycle, or this is an echo commit the detection didn't catch).
            let svn_rev = match svn_commit_result {
                Ok(rev) => rev,
                Err(crate::errors::SvnError::NothingToCommit) if intent.is_none() => {
                    info!(
                        sha = %change.sha,
                        "svn commit: nothing to commit — files already in sync, advancing watermark"
                    );
                    let proof = self
                        .verify_no_svn_delta(&svn, &file_contents, &change.sha)
                        .await?;
                    if let Some(rid) = self.effective_repo_id() {
                        let (pre_svn_rev, pre_git_sha) =
                            self.cycle_mapping_pre_write_watermarks(rid)?;
                        let projection = self.no_target_projection();
                        let fingerprint = team_cycle_mapping_fingerprint(rid, &projection);
                        self.record_team_cycle_mapping(
                            TeamCycleMappingIntent {
                                repo_id: rid,
                                initiator_id: "team_worker",
                                request_id: &change.sha,
                                target_fingerprint: &fingerprint,
                                direction: TeamCycleMappingDirection::GitToSvn,
                                outcome: TeamCycleMappingOutcome::GitNoSvnDelta,
                                source_svn_rev: None,
                                source_git_sha: Some(&change.sha),
                                pre_write_svn_rev: pre_svn_rev,
                                pre_write_git_sha: &pre_git_sha,
                                projection: &projection,
                                intended_target_proof: Some(&proof),
                            },
                            Some(proof.clone()),
                        )?;
                        self.append_git_replay_handled_commit(batch_continuation, &change.sha)?;
                    } else {
                        self.db
                            .set_state("last_git_hash", &change.sha)
                            .map_err(SyncError::DatabaseError)?;
                    }
                    continue;
                }
                Err(e) => {
                    if let Some(op) = &intent {
                        if let Some(rid) = self.effective_repo_id() {
                            let _ = self.db.hold_git_to_svn_reconciliation(
                                rid,
                                &op.id,
                                &format!("svn commit failed after intent was recorded: {e}"),
                            );
                        }
                    }
                    return Err(SyncError::SvnError(e));
                }
            };

            if let (Some(rid), Some(op)) = (self.effective_repo_id(), &intent) {
                #[cfg(debug_assertions)]
                if self.svn_commit_fixture_flag("REPOSYNC_SVN_COMMIT_LOST_REPLY", rid) {
                    let _ = self.db.hold_git_to_svn_reconciliation(
                        rid,
                        &op.id,
                        "SVN accepted the commit but the reply was lost before local checkpoint",
                    );
                    return Err(SyncError::SvnCommitHeld {
                        reason: "lost_commit_reply".into(),
                        detail: "fixture: accepted SVN commit reply lost before verification"
                            .into(),
                    });
                }
                #[cfg(debug_assertions)]
                if self.svn_commit_fixture_flag("REPOSYNC_SVN_COMMIT_CHECKPOINT_FAIL", rid) {
                    let _ = self.db.hold_git_to_svn_reconciliation(
                        rid,
                        &op.id,
                        "SVN accepted the commit but the local checkpoint write failed",
                    );
                    return Err(SyncError::SvnCommitHeld {
                        reason: "checkpoint_write_failed".into(),
                        detail: "fixture: accepted SVN commit could not be checkpointed".into(),
                    });
                }
                let observed_svn_tree = match crate::svn_commit::observed_svn_tree_like(
                    &svn,
                    svn_rev,
                    &op.intended_svn_tree,
                )
                .await
                {
                    Ok(tree) => tree,
                    Err(error) => {
                        let detail = format!(
                            "SVN accepted the commit but the observed tree could not be re-read: {error}"
                        );
                        let _ = self.db.hold_git_to_svn_reconciliation(rid, &op.id, &detail);
                        return Err(SyncError::SvnCommitHeld {
                            reason: "observed_tree_unavailable".into(),
                            detail,
                        });
                    }
                };
                if observed_svn_tree != op.intended_svn_tree {
                    let detail = format!(
                        "SVN revision {svn_rev} tree does not match the intended Git-to-SVN tree"
                    );
                    let _ = self.db.hold_git_to_svn_reconciliation(rid, &op.id, &detail);
                    return Err(SyncError::SvnCommitHeld {
                        reason: "observed_tree_mismatch".into(),
                        detail,
                    });
                }
                match self
                    .db
                    .confirm_git_to_svn_commit(rid, &op.id, svn_rev, &observed_svn_tree)
                {
                    Ok(_) => {
                        self.append_git_replay_handled_commit(batch_continuation, &change.sha)?;
                    }
                    Err(error) => {
                        let _ = self.db.hold_git_to_svn_reconciliation(
                            rid,
                            &op.id,
                            &format!("SVN accepted the commit but the local checkpoint write failed: {error}"),
                        );
                        return Err(SyncError::SvnCommitHeld {
                            reason: "checkpoint_write_failed".into(),
                            detail: error.to_string(),
                        });
                    }
                }
            } else {
                // Legacy path without a pair identity: retain the previous writers.
                let record = crate::models::SyncRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    repo_id: self.effective_repo_id().map(|s| s.to_string()),
                    svn_revision: Some(svn_rev),
                    git_hash: Some(change.sha.clone()),
                    direction: crate::models::SyncDirection::GitToSvn,
                    author: change.author_name.clone(),
                    message: change.message.clone(),
                    timestamp: Utc::now(),
                    synced_at: Utc::now(),
                    status: crate::models::SyncRecordStatus::Applied,
                };
                self.db
                    .insert_sync_record(&record)
                    .map_err(SyncError::DatabaseError)?;

                // Update the Git watermark (dual-write: kv_state + repo table).
                // IMPORTANT: Only advance the git SHA here, NOT the SVN rev.
                if let Some(rid) = self.effective_repo_id() {
                    self.db
                        .advance_all_watermarks(rid, &change.sha)
                        .map_err(SyncError::DatabaseError)?;
                    self.db
                        .increment_repo_sync_count(rid)
                        .map_err(SyncError::DatabaseError)?;
                } else {
                    self.db
                        .set_state("last_git_hash", &change.sha)
                        .map_err(SyncError::DatabaseError)?;
                }
            }

            count += 1;

            // Audit log for successful sync
            let _ = self.db.insert_audit_log_with_repo(AuditLogInput {
                action: "sync_cycle",
                direction: Some("git_to_svn"),
                svn_rev: Some(svn_rev),
                git_sha: Some(&change.sha),
                author: Some(&change.author_name),
                details: Some(&format!(
                    "synced Git {} -> SVN r{}",
                    &change.sha[..8.min(change.sha.len())],
                    svn_rev
                )),
                success: true,
                repo_id: self.repo_id.as_deref(),
            });

            info!(
                sha = %change.sha,
                svn_rev,
                "synced Git {} -> SVN r{}",
                &change.sha[..8.min(change.sha.len())],
                svn_rev
            );
        }

        Ok(count)
    }

    // -----------------------------------------------------------------------
    // Change fetching
    // -----------------------------------------------------------------------

    async fn settle_parent_svn_echoes(
        &self,
        git_checkpoint: &str,
        writer_window: &crate::db::ordinary_writer_windows::OrdinaryWriterWindow<'_>,
    ) -> Result<(), SyncError> {
        let Some(repo_id) = self.effective_repo_id() else {
            return Ok(());
        };
        // Keep other ordinary/Personal roots on their existing cursor protocol.
        let eligible: bool = self.db.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM repositories WHERE parent_id=?1 AND id<>?1 AND sync_mode='team' AND enabled=1)",
            [repo_id], |row| row.get(0),
        ).map_err(crate::errors::DatabaseError::from).map_err(SyncError::DatabaseError)?;
        if !eligible {
            return Ok(());
        }
        let (last_rev, column_git) = self
            .db
            .get_repo_watermark(repo_id)
            .map_err(SyncError::DatabaseError)?;
        if last_rev <= 0 || column_git != git_checkpoint {
            return Ok(());
        }
        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let head = svn.info().await.map_err(SyncError::SvnError)?.latest_rev;
        if head <= last_rev {
            return Ok(());
        }
        let entries = svn
            .strict_log_range(last_rev + 1, head)
            .await
            .map_err(SyncError::SvnError)?;
        let mut receipts = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.revision <= last_rev || entry.revision > head {
                return Ok(());
            }
            let matches = {
                let conn = self.db.conn();
                let mut query = conn.prepare(
                    "SELECT git_sha FROM sync_records WHERE repo_id=?1 AND svn_rev=?2 AND direction='git_to_svn' AND status='applied'",
                ).map_err(crate::errors::DatabaseError::from).map_err(SyncError::DatabaseError)?;
                let matches = query
                    .query_map(rusqlite::params![repo_id, entry.revision], |row| {
                        row.get::<_, String>(0)
                    })
                    .map_err(crate::errors::DatabaseError::from)
                    .map_err(SyncError::DatabaseError)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(crate::errors::DatabaseError::from)
                    .map_err(SyncError::DatabaseError)?;
                matches
            };
            let [sha] = matches.as_slice() else {
                return Ok(());
            };
            if sha != git_checkpoint
                && !self
                    .git_client
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_ancestor(sha, git_checkpoint)
                    .map_err(SyncError::GitError)?
            {
                return Ok(());
            }
            receipts.push((entry.revision, sha.clone()));
        }
        receipts.sort_by_key(|(revision, _)| *revision);
        writer_window
            .settle_emitted_svn_echoes(repo_id, last_rev, git_checkpoint, &receipts)
            .map_err(SyncError::DatabaseError)
    }

    async fn fetch_svn_changes(
        &self,
        admission: &TeamHistoryAdmission,
    ) -> Result<(Vec<SvnChangeSet>, Vec<OutsidePathRun>), SyncError> {
        let last_rev = if let Some(rid) = self.effective_repo_id() {
            // Team mode: scoped import baseline is the only SVN checkpoint
            // authority. Global `last_svn_rev`, git-log auto-detect, and
            // revision zero are never adopted (#63).
            if self
                .db
                .get_repository(rid)
                .map_err(SyncError::DatabaseError)?
                .is_some()
            {
                match resolve_repo_import_baseline(&self.db, rid)
                    .map_err(SyncError::DatabaseError)?
                {
                    RepoImportBaseline::Verified { svn_rev, .. } => svn_rev,
                    RepoImportBaseline::Pending => {
                        return Err(SyncError::HistoryBlocked {
                            reason: "import_baseline_pending".into(),
                            detail: "repository has no verified scoped SVN checkpoint; complete import before syncing"
                                .into(),
                        });
                    }
                    RepoImportBaseline::ReconciliationRequired { reason, detail } => {
                        return Err(SyncError::HistoryBlocked { reason, detail });
                    }
                }
            } else {
                // Legacy pair-creation transition before a repository row
                // exists: honor scoped KV only; never borrow global state.
                match self
                    .db
                    .get_state(&self.svn_rev_key())
                    .map_err(SyncError::DatabaseError)?
                    .and_then(|value| value.parse::<i64>().ok())
                {
                    Some(rev) if rev > 0 => rev,
                    _ => {
                        return Err(SyncError::HistoryBlocked {
                            reason: "import_baseline_pending".into(),
                            detail: "repository has no verified scoped SVN checkpoint; complete import before syncing"
                                .into(),
                        });
                    }
                }
            }
        } else {
            // Personal/single-repo callers keep the legacy fallback chain.
            let mut last_rev = match self
                .db
                .get_state(&self.svn_rev_key())
                .map_err(SyncError::DatabaseError)?
            {
                Some(s) => s.parse::<i64>().unwrap_or(0),
                None => self
                    .db
                    .get_last_svn_revision()
                    .map_err(SyncError::DatabaseError)?
                    .unwrap_or(0),
            };

            // On a fresh DB connecting to a repo with existing commits, auto-detect
            // the highest SVN revision already synced by scanning git log for
            // sync markers like "[reposync] synced from SVN rNNN".
            if last_rev == 0 {
                let detected = self.detect_last_svn_rev_from_git();
                if detected > 0 {
                    info!(
                        detected_rev = detected,
                        "Auto-detected last synced revision from existing git history"
                    );
                    let _ = crate::db::watermark_recovery::persist_git_log_auto_detect_watermark(
                        &self.db,
                        self.effective_repo_id(),
                        detected,
                    );
                    last_rev = detected;
                }
            }
            last_rev
        };

        info!(since_rev = last_rev, "fetching SVN changes");

        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let svn_info = svn.info().await.map_err(SyncError::SvnError)?;
        if let Some(rid) = self.effective_repo_id() {
            if self
                .db
                .get_repository(rid)
                .map_err(SyncError::DatabaseError)?
                .is_some()
            {
                crate::db::lineage_checkpoints::verify_or_pin_live_svn_identity(
                    &self.db, rid, &svn, &svn_info,
                )
                .await?;
            }
        }
        let head_rev = svn_info.latest_rev;

        if head_rev <= last_rev {
            debug!("SVN is up to date");
            return Ok((Vec::new(), Vec::new()));
        }

        // Never record the unread tail as outside-path work, or publish
        // pending Git changes against an incomplete SVN conflict horizon.
        let (entries, head_rev) = match svn.log(last_rev + 1, head_rev).await {
            Ok(entries) => (entries, head_rev),
            Err(crate::errors::SvnError::IncompleteLogEntry {
                complete_prefix, ..
            }) if !complete_prefix.is_empty() && admission.remote_tip == admission.checkpoint => {
                let through = complete_prefix.last().unwrap().revision;
                (complete_prefix, through)
            }
            Err(error) => return Err(SyncError::SvnError(error)),
        };

        // Verbose SVN logs use repository-relative paths even when the client
        // targets trunk or a custom branch. Project exactly once from canonical
        // SVN identity; diff/export and every downstream consumer use that root.
        let identity =
            checked_svn_path_identity(&svn_info.root_url, &svn_info.url).ok_or_else(|| {
                SyncError::SvnError(crate::errors::SvnError::LineageRefused {
                    reason: "svn_target_outside_repository_root".into(),
                    detail: "canonical SVN target is not within its reported repository root"
                        .into(),
                })
            })?;

        // The log lists only revisions that changed this path. Every other
        // revision up to the head (a tag, a commit to another branch or project)
        // belongs to a run that is recorded once in the audit log. The pair's SVN
        // checkpoint stays on the last revision that changed its path: pair
        // refresh and late pairing compare it with the path's own history.
        let already_passed = match self.effective_repo_id() {
            Some(rid) => Some(self.outside_path_revisions_passed(rid)?.max(last_rev)),
            None => None, // Personal mode keeps its own bookkeeping.
        };
        let mut outside_runs: Vec<OutsidePathRun> = Vec::new();
        let mut note_outside = |first: i64, last: i64| {
            if let Some(passed) = already_passed {
                let first = first.max(passed + 1);
                if first <= last {
                    outside_runs.push(OutsidePathRun { first, last });
                }
            }
        };
        let mut next_expected = last_rev + 1;
        let mut change_sets: Vec<SvnChangeSet> = Vec::new();
        for e in entries {
            if e.revision > next_expected {
                note_outside(next_expected, e.revision - 1);
            }
            next_expected = next_expected.max(e.revision + 1);
            if self.should_skip_incoming_svn_revision(e.revision, &e.message)? {
                continue;
            }
            change_sets.push(SvnChangeSet {
                revision: e.revision,
                author: e.author,
                date: e.date,
                message: e.message,
                changed_files: e
                    .changed_paths
                    .iter()
                    .filter_map(|p| {
                        let mapped_path = svn_log_path_to_branch_relative(&p.path, &identity)?;
                        if mapped_path.is_empty() {
                            return None; // The selected root itself has no Git file path.
                        }
                        let rename_from = p
                            .copy_from_path
                            .as_deref()
                            .and_then(|path| svn_log_path_to_branch_relative(path, &identity))
                            .filter(|path| !path.is_empty());
                        let action = if rename_from.is_some() {
                            "R".to_string()
                        } else {
                            p.action.clone()
                        };
                        Some(ChangedFile {
                            path: mapped_path,
                            action,
                            content: None,
                            is_binary: false,
                            rename_from,
                        })
                    })
                    .collect(),
                diff_content: None,
            });
        }
        if next_expected <= head_rev {
            note_outside(next_expected, head_rev);
        }

        debug!(
            count = change_sets.len(),
            outside_runs = outside_runs.len(),
            "fetched SVN change sets"
        );
        Ok((change_sets, outside_runs))
    }

    /// The newest SVN revision this pair has recorded as leaving nothing to write
    /// to Git, read from its `svn_to_git_no_target` audit rows.
    fn outside_path_revisions_passed(&self, repo_id: &str) -> Result<i64, SyncError> {
        self.db
            .conn()
            .query_row(
                "SELECT COALESCE(MAX(svn_rev), 0) FROM audit_log
                 WHERE repo_id = ?1 AND action = 'svn_to_git_no_target' AND success = 1",
                [repo_id],
                |row| row.get(0),
            )
            .map_err(crate::errors::DatabaseError::from)
            .map_err(SyncError::DatabaseError)
    }

    fn load_git_replay_continuation(&self) -> Result<Option<GitReplayContinuation>, SyncError> {
        let Some(rid) = self.effective_repo_id() else {
            return Ok(None);
        };
        let key = GitReplayContinuation::state_key(rid);
        let raw = self.db.get_state(&key).map_err(SyncError::DatabaseError)?;
        raw.as_deref()
            .map(|value| {
                serde_json::from_str(value).map_err(|error| SyncError::HistoryBlocked {
                    reason: "invalid_git_replay_continuation".into(),
                    detail: format!("stored continuation state is unreadable: {error}"),
                })
            })
            .transpose()
    }

    fn persist_git_replay_continuation(
        &self,
        continuation: &GitReplayContinuation,
    ) -> Result<(), SyncError> {
        let Some(rid) = self.effective_repo_id() else {
            return Err(SyncError::HistoryBlocked {
                reason: "missing_repo_identity".into(),
                detail: "git replay continuation requires a repository identity".into(),
            });
        };
        let key = GitReplayContinuation::state_key(rid);
        let value =
            serde_json::to_string(continuation).map_err(|error| SyncError::HistoryBlocked {
                reason: "invalid_git_replay_continuation".into(),
                detail: format!("continuation state could not be encoded: {error}"),
            })?;
        self.db
            .set_state(&key, &value)
            .map_err(SyncError::DatabaseError)
    }

    fn clear_git_replay_continuation(&self) -> Result<(), SyncError> {
        if let Some(rid) = self.effective_repo_id() {
            let key = GitReplayContinuation::state_key(rid);
            self.db
                .conn()
                .execute("DELETE FROM kv_state WHERE key = ?1", [&key])
                .map_err(|error| {
                    SyncError::DatabaseError(crate::errors::DatabaseError::from(error))
                })?;
        }
        Ok(())
    }

    fn persist_pre_batch_git_replay_continuation(
        &self,
        ctx: &GitReplayBatchContinuation,
    ) -> Result<(), SyncError> {
        let batch_set: HashSet<&str> = ctx.batch_shas.iter().map(String::as_str).collect();
        let pre_batch = GitReplayContinuation {
            handled_shas: ctx
                .target
                .handled_shas
                .iter()
                .filter(|sha| !batch_set.contains(sha.as_str()))
                .cloned()
                .collect(),
            ..ctx.target.clone()
        };
        self.persist_git_replay_continuation(&pre_batch)
    }

    fn append_git_replay_handled_commit(
        &self,
        ctx: Option<&GitReplayBatchContinuation>,
        sha: &str,
    ) -> Result<(), SyncError> {
        let Some(ctx) = ctx else {
            return Ok(());
        };
        if !ctx.target.merge_dag || !ctx.batch_shas.iter().any(|batch_sha| batch_sha == sha) {
            return Ok(());
        }
        let stored = self
            .load_git_replay_continuation()?
            .unwrap_or_else(|| ctx.target.clone());
        if stored.handled_shas.iter().any(|handled| handled == sha) {
            return Ok(());
        }
        let updated = GitReplayContinuation {
            handled_shas: stored
                .handled_shas
                .into_iter()
                .chain(std::iter::once(sha.to_string()))
                .collect(),
            ..stored
        };
        self.persist_git_replay_continuation(&updated)
    }

    async fn svn_changes_block_git_continuation(
        &self,
        svn_changes: &[SvnChangeSet],
    ) -> Result<bool, SyncError> {
        if svn_changes.is_empty() {
            return Ok(false);
        }
        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        for change in svn_changes {
            if change.changed_files.is_empty() {
                continue;
            }
            let content = svn
                .diff_content_only(change.revision)
                .await
                .map_err(SyncError::SvnError)?;
            if !content.trim().is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn ensure_conflict_coverage_before_detection(
        &self,
        has_more: bool,
        pending_total: usize,
        coverage_len: usize,
    ) -> Result<(), SyncError> {
        if has_more && coverage_len != pending_total {
            return Err(SyncError::HistoryBlocked {
                reason: "incomplete_conflict_coverage".into(),
                detail: format!(
                    "conflict detection refused on partial batch state: coverage={coverage_len} pending_total={pending_total}"
                ),
            });
        }
        Ok(())
    }

    fn pending_selection_is_merge_dag(
        git: &GitClient,
        since_sha: &str,
        tip_sha: &str,
    ) -> Result<bool, SyncError> {
        let repo = git2::Repository::open(git.repo_path())
            .map_err(|error| SyncError::GitError(crate::errors::GitError::Git2Error(error)))?;
        pending_frontier_is_merge_dag(&repo, since_sha, tip_sha).map_err(SyncError::GitError)
    }

    fn next_git_replay_continuation(
        &self,
        admission: &TeamHistoryAdmission,
        stored: Option<&GitReplayContinuation>,
        selection: &PendingCommitSelection,
        merge_dag: bool,
    ) -> (Option<GitReplayContinuation>, bool) {
        if selection.has_more {
            let mut handled = stored
                .map(|state| state.handled_shas.clone())
                .unwrap_or_default();
            if merge_dag {
                handled.extend(selection.commits.iter().map(|commit| commit.sha.clone()));
            }
            let continuation = GitReplayContinuation {
                p_origin: stored
                    .map(|state| state.p_origin.clone())
                    .unwrap_or_else(|| admission.checkpoint.clone()),
                r_admitted: admission.remote_tip.clone(),
                handled_shas: handled,
                merge_dag,
            };
            (Some(continuation), false)
        } else {
            (None, stored.is_some())
        }
    }

    async fn fetch_git_changes(
        &self,
        admission: &TeamHistoryAdmission,
        svn_changes: &[SvnChangeSet],
    ) -> Result<GitFetchResult, SyncError> {
        info!(since_sha = %admission.checkpoint, remote_sha = %admission.remote_tip, "fetching admitted Git changes");

        // Select P..R from the pinned inspection objects before reset so a
        // visited-order HEAD walk cannot skip older pending work.
        let batch_cap = self.replay_batch_cap();
        let stored = self.load_git_replay_continuation()?;
        if let Some(continuation) = &stored {
            if continuation.r_admitted != admission.remote_tip {
                return Err(SyncError::HistoryBlocked {
                    reason: "continuation_remote_drift".into(),
                    detail: "admitted remote tip changed during incomplete Git replay continuation"
                        .into(),
                });
            }
        }

        let selection_origin = stored
            .as_ref()
            .map(|state| state.p_origin.as_str())
            .unwrap_or(admission.checkpoint.as_str());
        let (selection, merge_dag): (PendingCommitSelection, bool) = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            let selection = if let Some(continuation) = &stored {
                if continuation.merge_dag {
                    git.pending_commits_continuation_batch(
                        &continuation.p_origin,
                        &admission.remote_tip,
                        &continuation.handled_shas,
                        batch_cap,
                    )
                } else {
                    git.pending_commits_between(
                        &admission.checkpoint,
                        &admission.remote_tip,
                        batch_cap,
                    )
                }
            } else {
                git.pending_commits_between(&admission.checkpoint, &admission.remote_tip, batch_cap)
            }
            .map_err(|error| match error {
                crate::errors::GitError::UnsupportedHistory { reason, detail } => self
                    .record_history_block(
                        &reason,
                        &detail,
                        Some(selection_origin),
                        None,
                        Some(&admission.remote_tip),
                        None,
                    ),
                other => SyncError::GitError(other),
            })?;
            let merge_dag = if let Some(state) = stored.as_ref() {
                state.merge_dag
            } else if selection.has_more {
                Self::pending_selection_is_merge_dag(&git, selection_origin, &admission.remote_tip)?
            } else {
                false
            };
            (selection, merge_dag)
        };
        let pending_total = if stored.is_some() {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            git.pending_commits_between(selection_origin, &admission.remote_tip, batch_cap)
                .map_err(SyncError::GitError)?
                .total
        } else {
            selection.total
        };
        let (continuation_to_persist, clear_continuation) =
            self.next_git_replay_continuation(admission, stored.as_ref(), &selection, merge_dag);

        if selection.has_more && self.svn_changes_block_git_continuation(svn_changes).await? {
            return Ok(GitFetchResult {
                replay_batch: Vec::new(),
                conflict_coverage: Vec::new(),
                conflict_coverage_skipped: 0,
                coverage_tip: admission.remote_tip.clone(),
                has_more: true,
                reset_target: admission.checkpoint.clone(),
                pending_total,
                deferred_mixed_pending: true,
                continuation_to_persist: None,
                clear_continuation: false,
            });
        }

        let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
        let conflict_commits = git
            .pending_commits_for_conflict_coverage(
                selection_origin,
                &admission.remote_tip,
                batch_cap,
            )
            .map_err(SyncError::GitError)?;
        #[cfg(debug_assertions)]
        let conflict_commits = if selection.has_more
            && self.incomplete_conflict_coverage_test_fault_enabled()
            && conflict_commits.len() == pending_total
            && conflict_commits.len() > 1
        {
            conflict_commits[..conflict_commits.len() - 1].to_vec()
        } else {
            conflict_commits
        };
        self.ensure_conflict_coverage_before_detection(
            selection.has_more,
            pending_total,
            conflict_commits.len(),
        )?;

        let reset_target = if selection.has_more {
            selection.batch_tip.clone()
        } else {
            admission.remote_tip.clone()
        };

        let replay_batch = self.git_change_sets_from_commits(&git, &selection.commits)?;
        let conflict_coverage = self.git_change_sets_from_commits(&git, &conflict_commits)?;
        let conflict_coverage_skipped = conflict_commits.len() - conflict_coverage.len();

        debug!(
            replay = replay_batch.len(),
            conflict_coverage = conflict_coverage.len(),
            conflict_coverage_skipped,
            has_more = selection.has_more,
            reset_target = %reset_target,
            "fetched Git change sets"
        );
        Ok(GitFetchResult {
            replay_batch,
            conflict_coverage,
            conflict_coverage_skipped,
            coverage_tip: admission.remote_tip.clone(),
            has_more: selection.has_more,
            reset_target,
            pending_total,
            deferred_mixed_pending: false,
            continuation_to_persist,
            clear_continuation,
        })
    }

    /// Corroborate a narrow unreceipted publication without asserting provenance.
    async fn refuse_ambiguous_svn_publication(
        &self,
        admission: &TeamHistoryAdmission,
        svn_changes: &[SvnChangeSet],
        git_fetch: &GitFetchResult,
    ) -> Result<(), SyncError> {
        use crate::db::lineage_checkpoints::{
            load_canonical_lineage, load_directional_checkpoint, svn_source_key,
            CheckpointDirection, MappingOutcome,
        };
        let (Some(repo_id), [svn_change], [git_change]) = (
            self.effective_repo_id(),
            svn_changes,
            git_fetch.conflict_coverage.as_slice(),
        ) else {
            return Ok(());
        };
        if !self.allowed_paths.is_empty()
            || !self.blocked_patterns.is_empty()
            || git_fetch.has_more
            || git_fetch.pending_total != 1
            || git_change.sha != admission.remote_tip
        {
            return Ok(());
        }
        let ([svn_file], [git_file]) = (
            svn_change.changed_files.as_slice(),
            git_change.changed_files.as_slice(),
        ) else {
            return Ok(());
        };
        if svn_file.action != "A"
            || git_file.action != "A"
            || svn_file.rename_from.is_some()
            || git_file.rename_from.is_some()
            || svn_file.path != git_file.path
        {
            return Ok(());
        }
        let expected = svn_to_git_commit_message(&svn_change.message, svn_change.revision);
        let message = git_change.message.as_str();
        if message != expected.as_str() && message.strip_suffix('\n') != Some(expected.as_str()) {
            return Ok(());
        }

        let Some(lineage) =
            load_canonical_lineage(&self.db, repo_id).map_err(SyncError::DatabaseError)?
        else {
            return Ok(());
        };
        let (prior, checkpoint_sha) = self
            .db
            .get_repo_watermark(repo_id)
            .map_err(SyncError::DatabaseError)?;
        if prior <= 0
            || prior.checked_add(1) != Some(svn_change.revision)
            || checkpoint_sha != admission.checkpoint
            || !self
                .db
                .has_repo_emitted_git_commit(repo_id, &checkpoint_sha)
                .map_err(SyncError::DatabaseError)?
        {
            return Ok(());
        }
        let branch = self.config.github.default_branch.as_str();
        if !matches!(lineage.git_ref.as_deref(), Some(value)
            if value == branch || value == admission.local_ref.as_str())
        {
            return Ok(());
        }
        let Some(retained) = self
            .db
            .latest_git_push_operation(repo_id)
            .map_err(SyncError::DatabaseError)?
        else {
            return Ok(());
        };
        if retained.state != GitPushOperationState::Completed
            || retained.repo_id != repo_id
            || retained.initiator_id != "team_worker"
            || retained.source_svn_rev != prior
            || retained.pre_push_git_remote != "origin"
            || retained.pre_push_git_branch != branch
            || retained.target_fingerprint != git_push_target_fingerprint(repo_id, "origin", branch)
            || retained.intended_local_git_sha != checkpoint_sha
            || retained.last_confirmed_git_sha.as_deref() != Some(checkpoint_sha.as_str())
        {
            return Ok(());
        }

        let checkpoint = load_directional_checkpoint(
            &self.db.conn(),
            &lineage.scope_uuid,
            lineage.generation,
            CheckpointDirection::SvnToGit,
        )
        .map_err(SyncError::DatabaseError)?;
        if !checkpoint.is_some_and(|checkpoint| {
            checkpoint.handled_source_key == svn_source_key(prior)
                && checkpoint.outcome == MappingOutcome::AppliedAndVerified
                && checkpoint.target_git_sha.as_deref() == Some(checkpoint_sha.as_str())
        }) {
            return Ok(());
        }

        let path = git_file.path.as_str();
        let git_bytes = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            let repo = git.repo();
            let (prior_parent, prior_tree) = git.commit_parent_and_tree(&checkpoint_sha)?;
            if prior_parent.as_deref() != Some(retained.pre_push_git_sha.as_str())
                || retained.intended_local_git_parent != prior_parent
                || retained.intended_local_git_tree != prior_tree
                || retained.last_confirmed_git_tree.as_deref() != Some(prior_tree.as_str())
            {
                return Ok(());
            }
            let oid =
                git2::Oid::from_str(&git_change.sha).map_err(crate::errors::GitError::from)?;
            let commit = repo
                .find_commit(oid)
                .map_err(crate::errors::GitError::from)?;
            if commit.parent_count() != 1
                || commit
                    .parent_id(0)
                    .map_err(crate::errors::GitError::from)?
                    .to_string()
                    != admission.checkpoint
                || commit.committer().name() != Some("reposync")
                || commit.committer().email() != Some("sync@reposync.local")
                || git.changed_entry_modes(&git_change.sha, path)? != (None, Some(0o100644))
            {
                return Ok(());
            }
            let Some(bytes) = git.get_file_content_at_commit(&git_change.sha, path)? else {
                return Ok(());
            };
            bytes
        };

        // Re-observe the pinned SVN UUID/path at the exact revision, rather
        // than interpreting the remote Git object's public text as authority.
        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        for revision in [prior, svn_change.revision] {
            let source = svn.info_at_rev(revision).await?;
            let Some(identity) = checked_svn_path_identity(&source.root_url, &source.url) else {
                return Ok(());
            };
            if source.uuid != lineage.svn_uuid
                || identity.root_url != lineage.svn_root_url
                || identity.branch_path != lineage.svn_branch_path
                || crate::path_projection::normalize_svn_url(&source.url) != lineage.svn_url
            {
                return Ok(());
            }
        }
        // The old journal does not carry a UUID. Pair both independently
        // pinned SVN snapshots with the retained journal's own prior log entry.
        let prior_log = svn.log(prior, prior).await?;
        if !matches!(prior_log.as_slice(), [entry]
            if entry.revision == prior
                && entry.author == retained.source_svn_author
                && entry.message == retained.source_svn_message)
        {
            return Ok(());
        }
        let props = svn
            .file_properties_at_rev(path, svn_change.revision)
            .await?;
        if props.contains("<property ") || props.contains("<property>") {
            return Ok(());
        }
        let svn_text = svn.cat(path, svn_change.revision).await?;
        // The text API can decode lossy; never corroborate on replacement bytes.
        if svn_text.contains('\u{fffd}') || svn_text.as_bytes() != git_bytes.as_slice() {
            return Ok(());
        }

        // Re-prove each cycle. No public signature is authority to mint a
        // receipt or to create an irreversible block that cannot be corrected.
        Err(self.record_history_block(
            "unreceipted_svn_publication",
            "a published Git child matches the verified SVN change but has no scoped receipt; reconcile repository state before sync",
            Some(&admission.checkpoint),
            None,
            Some(&admission.remote_tip),
            Some(&admission.local_tip),
        ))
    }

    /// What SVN receives for the regular file `path` of Git commit `sha`, whose
    /// blob is `content`. This is the one place that decides it. It runs when
    /// the commit is replayed, after the checkout has moved to the batch, which
    /// is safe because the checkout never smudges and is what lets a skip
    /// release a hold (see `checkout_admitted_git_batch`). Every hold names the
    /// commit, and the next cycle raises the same one.
    ///
    /// | The blob | Outcome |
    /// |---|---|
    /// | Git LFS could not read it as a pointer at all, or the path has no `filter` attribute in that commit | its own bytes (pointer text on a path with no rule is literal text) |
    /// | begins like a pointer and the checkout has local attribute overrides, or the path's filter is not Git LFS alone | `unsupported_git_semantics` |
    /// | under a Git LFS rule, the exact text Git LFS writes | the object, fetched and proven by [`Self::lfs_object_for_svn`] |
    /// | under a Git LFS rule, another form Git LFS itself reads as a pointer (pre-release `version` line, no final newline, carriage returns, blank lines, a size with leading zeros, extension lines) | `lfs_pointer_not_canonical` |
    /// | under a Git LFS rule, begins like a pointer and Git LFS does not read it as one | `unsupported_git_semantics` |
    /// | under a Git LFS rule, anything else (a file stored whole) | its own bytes |
    ///
    /// Whether a blob is a pointer is Git LFS's own answer
    /// ([`crate::lfs::git_lfs_reads_as_pointer`]), not a copy of its parser.
    /// Pointer text is never written to SVN for a blob Git LFS would replace.
    /// Nothing is downloaded here.
    fn classify_git_blob_for_svn(
        &self,
        git: &GitClient,
        sha: &str,
        path: &str,
        content: &[u8],
    ) -> Result<GitBlobForSvn, SyncError> {
        if !crate::lfs::may_be_lfs_pointer(content) {
            return Ok(GitBlobForSvn::Literal);
        }
        let begins_like_pointer = crate::lfs::begins_like_lfs_pointer(content);
        let hold = |reason: &str, detail: &str| {
            self.record_history_block(reason, detail, Some(sha), None, None, None)
        };
        // Higher-priority local overrides make the attribute evidence below
        // ambiguous; ordinary literal pointer text remains supported when its
        // source has no filter.
        if begins_like_pointer
            && !matches!(std::fs::symlink_metadata(git.repo().path().join("info/attributes")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(hold(
                "unsupported_git_semantics",
                "LFS pointer filter is ambiguous because local attribute overrides exist",
            ));
        }
        let attributes = commit_attributes_output(git, sha, path).ok_or_else(|| {
            hold(
                "unsupported_git_semantics",
                "LFS pointer source attributes could not be verified; no SVN publication is permitted",
            )
        })?;
        let fields: Vec<_> = attributes.stdout.split(|byte| *byte == 0).collect();
        if attributes.stdout.len() > 65_536
            || fields.len() % 3 != 1
            || !fields.last().is_some_and(|field| field.is_empty())
            || fields[..fields.len() - 1]
                .as_chunks::<3>()
                .0
                .iter()
                .any(|record| record[0] != path.as_bytes() || record[1].is_empty())
        {
            return Err(hold(
                "unsupported_git_semantics",
                "LFS pointer source attribute response is incomplete or malformed",
            ));
        }
        // A single-attribute query prints both absence and a driver literally
        // named "unspecified" identically. --all omits an absent attribute,
        // proving that no filter applies without trusting those sentinel
        // words. Explicit definitions (including ambiguous "unset") remain
        // held until qualified typed handling exists.
        let filters: Vec<&[u8]> = fields[..fields.len() - 1]
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|record| record[1] == b"filter")
            .map(|record| record[2])
            .collect();
        if filters.is_empty() {
            return Ok(GitBlobForSvn::Literal);
        }
        let not_a_complete_pointer = || {
            hold(
                "unsupported_git_semantics",
                &format!("'{path}' in Git commit {sha} begins like a Git LFS pointer and its filter is not Git LFS alone, or it is not a complete pointer; only complete Git LFS pointers are replaced by their object, and pointer text cannot be written to SVN"),
            )
        };
        if filters != [b"lfs".as_slice()] {
            // Another filter's driver decides what its blobs mean, not Git LFS.
            return if begins_like_pointer {
                Err(not_a_complete_pointer())
            } else {
                Ok(GitBlobForSvn::Literal)
            };
        }
        if let Some(pointer) = crate::lfs::canonical_lfs_pointer(content) {
            return Ok(GitBlobForSvn::LfsObject(pointer));
        }
        // Not the text Git LFS writes. Git LFS decides whether it would still
        // replace this blob by an object.
        #[cfg(debug_assertions)]
        let search_path = self.lfs_probe_search_path.lock().unwrap().clone();
        #[cfg(not(debug_assertions))]
        let search_path: Option<std::ffi::OsString> = None;
        let reads_as_pointer =
            crate::lfs::git_lfs_reads_as_pointer(git.repo_path(), content, search_path.as_deref());
        match reads_as_pointer {
            Ok(true) => Err(hold(
                "lfs_pointer_not_canonical",
                &format!("Git commit {sha} holds '{path}' under a Git LFS rule as text that Git LFS reads as a pointer, and the text is not in the form Git LFS writes: the line `version https://git-lfs.github.com/spec/v1`, an `oid sha256:` line with 64 lower-case hexadecimal digits and a `size` line, each ended by one line feed, and nothing else. RepoSync replaces only pointers in that form by their object, and pointer text is never written to SVN. Nothing was downloaded or written to SVN, and no mapping was recorded. Skipping this commit lets the pair continue: the file then stays in Git as this commit has it and SVN does not have it. RepoSync does not rewrite the file, and SVN revisions carried to Git leave it as it is. A later Git commit that stores the file as an ordinary Git LFS pointer or as a plain file is carried"),
            )),
            Ok(false) if begins_like_pointer => Err(not_a_complete_pointer()),
            Ok(false) => Ok(GitBlobForSvn::Literal),
            // Without Git LFS nothing can be asked. Text that begins like a
            // pointer is held as it always was; for the rest the answer is needed.
            Err(_) if begins_like_pointer => Err(not_a_complete_pointer()),
            Err(reason) => Err(self.lfs_unavailable_hold(
                &format!("Git commit {sha} holds '{path}' under a Git LFS rule, and Git LFS is needed to tell whether it is a pointer"),
                "SVN",
                &reason,
                Some(sha),
            )),
        }
    }

    /// The object of the complete Git LFS pointer `content`, which Git commit
    /// `sha` holds at `path` under a Git LFS rule, proven against the pointer.
    ///
    /// The size the pointer declares is checked first: above the cap nothing is
    /// asked of the remote. Then the object is read from the checkout's local
    /// LFS store or downloaded into it, and its length and SHA-256 must be the
    /// pointer's. Nothing but that store is written.
    fn lfs_object_for_svn(
        &self,
        git: &GitClient,
        sha: &str,
        path: &str,
        content: &[u8],
        pointer: &crate::lfs::LfsPointer,
    ) -> Result<Vec<u8>, SyncError> {
        let object = format!(
            "Git commit {sha} holds '{path}' as a Git LFS pointer for object {} ({} bytes)",
            pointer.oid, pointer.size
        );
        let max = self.lfs_object_max_bytes();
        if pointer.size > max {
            return Err(self.lfs_object_hold(
                &object,
                crate::lfs::LfsHydrateError::TooLarge {
                    size: pointer.size,
                    max,
                },
                sha,
            ));
        }
        self.ensure_bridge_lfs(git.repo_path())
            .map_err(|reason| self.lfs_unavailable_hold(&object, "SVN", &reason, Some(sha)))?;
        crate::lfs::hydrate_verified_lfs_pointer(
            git.repo_path(),
            content,
            git.stored_http_auth_token().as_deref(),
            max,
        )
        .map_err(|refusal| self.lfs_object_hold(&object, refusal, sha))
    }

    /// The hold for a Git LFS object that cannot be given to SVN.
    fn lfs_object_hold(
        &self,
        object: &str,
        refusal: crate::lfs::LfsHydrateError,
        sha: &str,
    ) -> SyncError {
        match refusal {
            crate::lfs::LfsHydrateError::TooLarge { size, max } => self.record_history_block(
                "lfs_object_too_large",
                &format!("{object}. That is {size} bytes, above the {max} bytes RepoSync carries for one Git LFS object. Nothing was downloaded or written to SVN, and no mapping was recorded. Skipping this commit lets the pair continue"),
                Some(sha),
                None,
                None,
                None,
            ),
            crate::lfs::LfsHydrateError::Missing(reason)
            | crate::lfs::LfsHydrateError::Mismatch(reason) => self.record_history_block(
                "lfs_object_missing",
                &format!("{object}, and that object could not be read from the Git remote or is not the object the pointer names: {}. Nothing was written to SVN and no mapping was recorded. Upload the object (`git lfs push --all origin` from a clone that has it); the pair retries on its next cycle. If the object is lost, skipping this commit lets the pair continue", crate::errors::redact_vcs_error_detail(&reason)),
                Some(sha),
                None,
                None,
                None,
            ),
        }
    }

    fn checkout_admitted_git_batch(
        &self,
        admission: &TeamHistoryAdmission,
        reset_target: &str,
    ) -> Result<(), SyncError> {
        let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
        let local = git.head_sha()?;
        let reject = |reason, detail| {
            self.record_history_block(
                reason,
                detail,
                Some(&admission.checkpoint),
                None,
                Some(&admission.remote_tip),
                Some(&local),
            )
        };
        let verify_admitted_checkout = || {
            if admission.local_ref != format!("refs/heads/{}", self.config.github.default_branch)
                || bridge_symbolic_head(&git)?.as_deref() != Some(admission.local_ref.as_str())
                || git.head_sha()? != admission.local_tip
            {
                Err(reject(
                    "checkout_drift",
                    "managed bridge branch or tip changed since Git admission",
                ))
            } else {
                Ok(())
            }
        };
        verify_admitted_checkout()?;
        // The commands below read the checkout or reset it. None of them
        // downloads anything: the reset runs with the Git LFS smudge filter
        // off. They still get the pair's auth, which also keeps local hooks
        // from running on the reset.
        let http_auth = git.stored_http_auth();
        let run = |args: &[&str]| {
            crate::git::subprocess_auth::git_cli_output(git.repo_path(), args, http_auth.as_ref())
                .ok()
                .filter(|out| out.status.success())
                .map(|out| out.stdout)
        };
        // The cycle may have performed SVN I/O since inspecting the bridge.
        // The status runs the Git LFS clean filter, which must write no hooks.
        let status = run(&[
            crate::lfs::NO_HOOKS_GIT_OPTIONS[0],
            crate::lfs::NO_HOOKS_GIT_OPTIONS[1],
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
        ])
        .ok_or_else(|| {
            reject(
                "local_status_error",
                "bridge index/worktree could not be inspected",
            )
        })?;
        if !status.is_empty() && !crate::lfs::status_is_only_stored_bytes(git.repo_path(), &status)
        {
            return Err(reject(
                "local_dirty",
                "bridge index or worktree has unpublished changes",
            ));
        }
        let ignored = run(&[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ])
        .ok_or_else(|| {
            reject(
                "local_status_error",
                "ignored bridge paths could not be inspected",
            )
        })?;
        let target =
            run(&["ls-tree", "-r", "--name-only", "-z", reset_target]).ok_or_else(|| {
                reject(
                    "inspection_command_failed",
                    "incoming batch tree could not be inspected",
                )
            })?;
        if crate::history_inspect::ignored_checkout_path_collision(&ignored, &target) {
            return Err(reject(
                "ignored_path_collision",
                "incoming tracked paths overlap ignored bridge data",
            ));
        }

        // Use the preflighted object and exact symbolic branch; never refetch
        // or reset to a moving ref at the mutation boundary.
        verify_admitted_checkout()?;
        // Reset only through the selected replay batch, never past unhandled work.
        //
        // The reset never runs the Git LFS filter (the checkout's invariant is
        // stated at `crate::lfs::NO_LFS_SMUDGE_GIT_OPTIONS`): a file under an
        // LFS rule is written as its blob's bytes. Whatever the batch's tip
        // holds (a pointer of any form, one above the size cap, one whose
        // object is missing, one of a commit the operator skipped), nothing
        // is downloaded and no object can stop the reset half way.
        //
        // That is also why no commit of the batch is examined or held here,
        // before the checkout moves. A commit that cannot be carried is held
        // when it is replayed (`classify_git_blob_for_svn`), with the checkout
        // already on the batch: skipping a commit moves the pair's cursor past
        // it, and a checkout left behind the cursor is refused on the next
        // cycle as `unpublished_local_history`. A hold raised before the
        // checkout moved could therefore never be released by a skip.
        let reset = crate::git::subprocess_auth::git_cli_output(
            git.repo_path(),
            &crate::lfs::git_args_without_lfs_smudge(&["reset", "--hard", reset_target]),
            http_auth.as_ref(),
        )
        .map_err(crate::errors::GitError::IoError)?;
        if !reset.status.success() {
            // Git's own words say why (another filter that failed, a locked index).
            // The token is never in the command line or the origin URL, but
            // the text can still quote a URL or a header from elsewhere, so
            // it goes through the shared redaction before it is reported.
            let stderr = String::from_utf8_lossy(&reset.stderr);
            let cause = crate::errors::redact_vcs_error_detail(
                &stderr
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .take(8)
                    .collect::<Vec<_>>()
                    .join("; "),
            );
            return Err(SyncError::GitError(crate::errors::GitError::Git2Error(
                git2::Error::from_str(&format!("git reset to replay target failed: {cause}")),
            )));
        }
        if bridge_symbolic_head(&git)?.as_deref() != Some(admission.local_ref.as_str())
            || git.head_sha()? != reset_target
        {
            return Err(reject(
                "post_reset_tip_mismatch",
                "managed bridge branch or tip does not match the replay checkout target",
            ));
        }
        Ok(())
    }

    fn git_change_sets_from_commits(
        &self,
        git: &GitClient,
        commits: &[crate::git::client::GitCommitInfo],
    ) -> Result<Vec<GitChangeSet>, SyncError> {
        let mut change_sets: Vec<GitChangeSet> = Vec::new();
        for c in commits {
            if self.should_skip_incoming_git_commit(&c.sha, &c.message)? {
                continue;
            }
            if let Some(rid) = self.effective_repo_id() {
                if crate::skip_commit::is_commit_excluded(&self.db, rid, &c.sha)
                    .map_err(SyncError::DatabaseError)?
                {
                    debug!(repo_id = rid, git_sha = %c.sha, "skipping excluded Git commit");
                    continue;
                }
            }
            let files = git.get_changed_files(&c.sha).map_err(SyncError::GitError)?;
            let changed_files: Vec<ChangedFile> = files
                .into_iter()
                .map(|change| ChangedFile {
                    path: change.path,
                    action: change.action,
                    content: None,
                    is_binary: false,
                    rename_from: change.rename_from,
                })
                .collect();
            change_sets.push(GitChangeSet {
                sha: c.sha.clone(),
                author_name: c.author_name.clone(),
                author_email: c.author_email.clone(),
                message: c.message.clone(),
                changed_files,
            });
        }
        Ok(change_sets)
    }

    // -----------------------------------------------------------------------
    // Conflict detection
    // -----------------------------------------------------------------------

    fn svn_action_to_change_kind(action: &str, rename_from: Option<&str>) -> ChangeKind {
        if let Some(from) = rename_from {
            return ChangeKind::Renamed {
                from: from.to_string(),
            };
        }
        match action {
            "A" => ChangeKind::Added,
            "D" => ChangeKind::Deleted,
            "M" => ChangeKind::Modified,
            _ => ChangeKind::Modified,
        }
    }

    fn git_file_changes_for_conflict_detection(
        raw_inputs: &[GitToSvnInputChange],
        projected_included: &[crate::path_projection::ProjectedGitToSvnChange],
        allowed: &[String],
        blocked: &[String],
    ) -> Vec<FileChange> {
        use std::collections::HashSet;

        use crate::path_projection::project_rename_endpoints;

        // Pair rename endpoints exactly as Git→SVN apply does (per-endpoint projection),
        // not from raw Git rename paths alone.
        let mut projected_renames: HashSet<(String, String)> = HashSet::new();
        for change in raw_inputs {
            if change.action != "R" {
                continue;
            }
            let Some(rename_from) = change.rename_from.as_ref() else {
                continue;
            };
            let (endpoints, _) =
                project_rename_endpoints(rename_from, &change.path, None, allowed, blocked);
            let delete_from = endpoints
                .iter()
                .find(|c| c.action == "D")
                .map(|c| c.path.clone());
            let add_to = endpoints
                .iter()
                .find(|c| c.action == "A")
                .map(|c| c.path.clone());
            if let (Some(from), Some(to)) = (delete_from, add_to) {
                projected_renames.insert((from, to));
            }
        }

        let mut git_file_changes = Vec::new();
        for change in projected_included {
            let path = change.path.trim_start_matches('/').to_string();
            if change.action == "D"
                && projected_renames
                    .iter()
                    .any(|(from, _)| from.as_str() == path.as_str())
            {
                continue;
            }
            if change.action == "A" {
                if let Some((from, to)) = projected_renames
                    .iter()
                    .find(|(_, to)| to.as_str() == path.as_str())
                    .map(|(from, to)| (from.clone(), to.clone()))
                {
                    git_file_changes.push(FileChange {
                        path: to,
                        change_kind: ChangeKind::Renamed { from },
                        content: change
                            .content
                            .as_ref()
                            .map(|bytes| String::from_utf8_lossy(bytes).to_string()),
                        is_binary: false,
                    });
                    continue;
                }
            }
            let change_kind = match change.action.as_str() {
                "A" => ChangeKind::Added,
                "D" => ChangeKind::Deleted,
                "M" => ChangeKind::Modified,
                _ => ChangeKind::Modified,
            };
            git_file_changes.push(FileChange {
                path,
                change_kind,
                content: change
                    .content
                    .as_ref()
                    .map(|bytes| String::from_utf8_lossy(bytes).to_string()),
                is_binary: false,
            });
        }
        git_file_changes
    }

    /// Record which SVN revision and Git commit each held conflict comes
    /// from, and the base, SVN and Git text, so it can be reviewed.
    ///
    /// Called only for conflicts that will be held, after the auto-merge
    /// decision. Attribution is the newest pending SVN revision and Git
    /// commit touching the path. The SVN text is the file at the newest
    /// pending SVN revision and the Git text is the file at the pending Git
    /// tip, so a side where the file no longer exists stores none. The base
    /// is the file at the watermark Git commit, the state both sides last
    /// agreed on. It is stored only when the SVN copy of that state, the
    /// revision a Git→SVN replay created for that commit or else the
    /// watermark revision, holds identical text.
    ///
    /// Text stays `None` when it is binary, not valid UTF-8, larger than
    /// [`CONFLICT_EVIDENCE_MAX_BYTES`] (checked before reading), a symbolic
    /// link (not a regular Git file, or an SVN `svn:special` file), a Git
    /// LFS pointer or unreadable. It is
    /// never stored lossily. Reads are best-effort and never change whether
    /// a conflict is held.
    async fn attach_conflict_evidence(
        &self,
        conflicts: &mut [Conflict],
        svn_changes: &[SvnChangeSet],
        git_fetch: &GitFetchResult,
    ) {
        fn touches(file: &ChangedFile, path: &str) -> bool {
            file.path == path || file.rename_from.as_deref() == Some(path)
        }
        let svn_tip = svn_changes.iter().map(|cs| cs.revision).max();
        let watermark = self
            .effective_repo_id()
            .and_then(|rid| self.db.get_repo_watermark(rid).ok())
            .filter(|(revision, sha)| *revision > 0 && !sha.is_empty());
        // After a Git→SVN replay the watermark pairs the last imported SVN
        // revision with the replayed Git commit; the SVN copy of that commit
        // is the revision the replay created.
        let base_svn_revisions: Vec<i64> = match (&watermark, self.effective_repo_id()) {
            (Some((revision, sha)), Some(rid)) => {
                let replayed: Option<i64> = self
                    .db
                    .conn()
                    .query_row(
                        "SELECT MAX(svn_rev) FROM sync_records
                         WHERE repo_id = ?1 AND git_sha = ?2 AND direction = 'git_to_svn'
                           AND status = 'applied'",
                        rusqlite::params![rid, sha],
                        |row| row.get(0),
                    )
                    .ok()
                    .flatten();
                replayed
                    .filter(|replayed| replayed != revision)
                    .into_iter()
                    .chain(std::iter::once(*revision))
                    .collect()
            }
            _ => Vec::new(),
        };
        for conflict in conflicts.iter_mut() {
            let path = conflict.file_path.clone();
            conflict.svn_rev = svn_changes
                .iter()
                .filter(|cs| cs.changed_files.iter().any(|f| touches(f, &path)))
                .map(|cs| cs.revision)
                .max();
            if let Some(revision) = svn_tip {
                conflict.svn_content = self.svn_conflict_text(&path, revision).await;
            }
            conflict.git_sha = git_fetch
                .conflict_coverage
                .iter()
                .rev()
                .find(|cs| cs.changed_files.iter().any(|f| touches(f, &path)))
                .map(|cs| cs.sha.clone());
            conflict.git_content = self.git_conflict_text(&git_fetch.coverage_tip, &path);
            conflict.base_content = None;
            if let Some((_, sha)) = &watermark {
                if let Some(git_base) = self.git_conflict_text(sha, &path) {
                    for revision in &base_svn_revisions {
                        let svn_base = self.svn_conflict_text(&path, *revision).await;
                        if svn_base.as_deref() == Some(git_base.as_str()) {
                            conflict.base_content = Some(git_base);
                            break;
                        }
                    }
                }
            }
        }
    }

    async fn svn_conflict_text(&self, path: &str, revision: i64) -> Option<String> {
        fn report(path: &str, revision: i64, error: &crate::errors::SvnError) {
            let absent = matches!(error, crate::errors::SvnError::CommandFailed { stderr, .. }
                if ["E160013", "E200009", "W160013", "E195012"]
                    .iter()
                    .any(|code| stderr.contains(code)));
            if absent {
                debug!(path, revision, "file absent on the SVN side");
            } else {
                warn!(path, revision, %error, "could not read SVN conflict content");
            }
        }
        let svn = self
            .svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        // Check the size first so a large file is never read into memory.
        match svn.file_size_at_rev(path, revision).await {
            Ok(Some(size)) if size <= CONFLICT_EVIDENCE_MAX_BYTES as u64 => {}
            Ok(_) => return None,
            Err(error) => {
                report(path, revision, &error);
                return None;
            }
        }
        // A special file (symbolic link) is stored as link text, not content.
        match svn.file_properties_at_rev(path, revision).await {
            Ok(props) if props.contains("name=\"svn:special\"") => return None,
            Ok(_) => {}
            Err(error) => {
                report(path, revision, &error);
                return None;
            }
        }
        match svn.cat(path, revision).await {
            // The text API decodes lossily; never store replacement bytes.
            Ok(text) if text.contains('\u{fffd}') => None,
            Ok(text) => conflict_text(text.into_bytes()),
            Err(error) => {
                report(path, revision, &error);
                None
            }
        }
    }

    fn git_conflict_text(&self, sha: &str, path: &str) -> Option<String> {
        if sha.is_empty() {
            return None;
        }
        let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
        match git.file_size_at_commit(sha, path) {
            Ok(Some(size)) if size <= CONFLICT_EVIDENCE_MAX_BYTES => {}
            Ok(_) => return None,
            Err(error) => {
                warn!(path, sha, %error, "could not read Git conflict file size");
                return None;
            }
        }
        match git.get_file_content_at_commit(sha, path) {
            // An LFS pointer is not the file the SVN side holds.
            Ok(Some(bytes)) if bytes.starts_with(b"version https://git-lfs.github.com/spec/") => {
                None
            }
            Ok(bytes) => bytes.and_then(conflict_text),
            Err(error) => {
                warn!(path, sha, %error, "could not read Git conflict content");
                None
            }
        }
    }

    fn detect_conflicts_internal(
        &self,
        svn_changes: &[SvnChangeSet],
        git_changes: &[GitChangeSet],
    ) -> Result<Vec<Conflict>, SyncError> {
        // fetch_svn_changes already projected both rename endpoints into the
        // Git root. A second strip would alias literal trunk/ paths or siblings.
        let svn_file_changes: Vec<FileChange> = svn_changes
            .iter()
            .flat_map(|cs| {
                cs.changed_files.iter().map(|f| FileChange {
                    path: f.path.clone(),
                    change_kind: Self::svn_action_to_change_kind(
                        f.action.as_str(),
                        f.rename_from.as_deref(),
                    ),
                    content: f.content.clone(),
                    is_binary: f.is_binary,
                })
            })
            .collect();

        let mut git_file_changes: Vec<FileChange> = Vec::new();
        for cs in git_changes {
            let raw_inputs: Vec<GitToSvnInputChange> = cs
                .changed_files
                .iter()
                .map(|f| GitToSvnInputChange {
                    action: f.action.clone(),
                    path: f.path.clone(),
                    content: None,
                    rename_from: f.rename_from.clone(),
                })
                .collect();
            let projected = project_git_to_svn_changeset(
                raw_inputs.clone(),
                &self.allowed_paths,
                &self.blocked_patterns,
            )
            .map_err(|err| {
                SyncError::GitError(crate::errors::GitError::ApplyFailed(err.to_string()))
            })?;
            git_file_changes.extend(Self::git_file_changes_for_conflict_detection(
                &raw_inputs,
                &projected.included,
                &self.allowed_paths,
                &self.blocked_patterns,
            ));
        }

        Ok(ConflictDetector::detect(
            &svn_file_changes,
            &git_file_changes,
        ))
    }

    // -----------------------------------------------------------------------
    // Credential hot-reload
    // -----------------------------------------------------------------------

    /// Fixture-only accessor for credential isolation proofs.
    #[doc(hidden)]
    pub fn fixture_svn_password_marker(&self) -> String {
        self.svn_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .fixture_password_marker()
            .to_string()
    }

    /// Fixture-only accessor for credential isolation proofs: the Git token
    /// this engine hands to Git subprocesses, or an empty string.
    #[doc(hidden)]
    pub fn fixture_git_http_token_marker(&self) -> String {
        self.git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stored_http_auth_token()
            .unwrap_or_default()
    }

    /// Re-read SVN password and Git token from the DB so that credentials
    /// saved via the repo detail page take effect without a daemon restart.
    /// Uses the same scoped resolver as the scheduler: repo → parent chain →
    /// global, with explicit per-repo revocation blocking broader fallback.
    ///
    /// Read, apply, and revocation failures refuse subsequent authenticated
    /// transport for this cycle. In-memory secrets may remain for recovery
    /// but are not treated as current authority.
    fn reload_credentials(&self) -> Result<(), SyncError> {
        use crate::db::queries::CredentialChainState;

        #[cfg(debug_assertions)]
        if let Some(fault) = self.credential_reload_fault.lock().unwrap().take() {
            return Err(match fault {
                CredentialReloadTestFault::ReadFailure => {
                    SyncError::DatabaseError(crate::errors::DatabaseError::Other(
                        "credential chain read failed; refusing transport with untrusted secrets"
                            .into(),
                    ))
                }
                CredentialReloadTestFault::ApplyFailure => {
                    SyncError::DatabaseError(crate::errors::DatabaseError::Other(
                        "credential chain apply failed; refusing transport with untrusted secrets"
                            .into(),
                    ))
                }
            });
        }

        let svn_state = match self.repo_id.as_deref() {
            Some(rid) => self
                .db
                .try_resolve_credential_chain_state(rid, "secret_svn_password")
                .map_err(SyncError::DatabaseError)?,
            None => match self.db.get_state("secret_svn_password") {
                Ok(Some(pw)) if !pw.is_empty() => CredentialChainState::resolved(pw),
                Ok(Some(_)) | Ok(None) => CredentialChainState::not_found(),
                Err(error) => return Err(SyncError::DatabaseError(error)),
            },
        };
        if svn_state.is_read_failure() {
            return Err(SyncError::DatabaseError(
                crate::errors::DatabaseError::Other(
                    "credential chain read failed; refusing transport with untrusted secrets"
                        .into(),
                ),
            ));
        }
        {
            let mut svn = self.svn_client.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(pw) = svn_state.value {
                svn.set_password(pw);
                debug!("reloaded SVN password from database");
            } else if svn_state.explicitly_revoked {
                svn.set_password("");
                debug!("cleared SVN password after explicit revocation");
            }
        }

        let git_state = match self.repo_id.as_deref() {
            Some(rid) => self
                .db
                .try_resolve_credential_chain_state(rid, "secret_git_token")
                .map_err(SyncError::DatabaseError)?,
            None => match self.db.get_state("secret_git_token") {
                Ok(Some(tok)) if !tok.is_empty() => CredentialChainState::resolved(tok),
                Ok(Some(_)) | Ok(None) => CredentialChainState::not_found(),
                Err(error) => return Err(SyncError::DatabaseError(error)),
            },
        };
        if git_state.is_read_failure() {
            return Err(SyncError::DatabaseError(
                crate::errors::DatabaseError::Other(
                    "credential chain read failed; refusing transport with untrusted secrets"
                        .into(),
                ),
            ));
        }
        {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            let apply = if self.git_credential_apply_clean.load(Ordering::Acquire) {
                crate::git::apply_git_credential_chain_state(&git, "origin", &git_state)
            } else {
                crate::git::apply_git_credential_chain_state_for_sync(&git, "origin", &git_state)
            };
            match apply {
                Ok(()) if git_state.value.is_some() => {
                    debug!("reloaded Git token from database");
                }
                Ok(()) if git_state.explicitly_revoked => {
                    debug!("cleared git credentials after explicit revocation");
                }
                Ok(()) => {}
                Err(e) => {
                    return Err(SyncError::DatabaseError(
                        crate::errors::DatabaseError::Other(format!(
                            "credential chain apply failed; refusing transport: {e}"
                        )),
                    ));
                }
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Watermark auto-detection
    // -----------------------------------------------------------------------

    /// Scan the git log for sync markers to find the highest SVN revision
    /// already present. This prevents duplicate commits on clean installs
    /// connecting to a repo that already has synced history.
    fn detect_last_svn_rev_from_git(&self) -> i64 {
        let repo_path = {
            let git = self.git_client.lock().unwrap_or_else(|p| p.into_inner());
            git.repo_path().to_path_buf()
        };

        let output = match std::process::Command::new("git")
            .args(["log", "--oneline", "-200", "--format=%s"])
            .current_dir(&repo_path)
            .output()
        {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
            _ => return 0,
        };

        static RE: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
        let re = RE.get_or_init(|| {
            regex_lite::Regex::new(r"(?i)(?:synced from |from )SVN r(\d+)").unwrap()
        });
        let mut max_rev: i64 = 0;
        for line in output.lines() {
            if let Some(caps) = re.captures(line) {
                if let Ok(rev) = caps[1].parse::<i64>() {
                    max_rev = max_rev.max(rev);
                }
            }
        }
        max_rev
    }

    // -----------------------------------------------------------------------
    // Echo detection (team: receipt-backed; personal: marker hint only)
    // -----------------------------------------------------------------------

    fn should_skip_incoming_svn_revision(
        &self,
        svn_rev: i64,
        message: &str,
    ) -> Result<bool, SyncError> {
        if let Some(repo_id) = self.effective_repo_id() {
            let projection = self.no_target_projection();
            let ctx = TeamEchoContext {
                db: &self.db,
                repo_id,
                no_target_projection: &projection,
            };
            return match classify_incoming_svn_revision(&ctx, svn_rev, message)? {
                EchoDisposition::SkipEcho => Ok(true),
                EchoDisposition::DeferPendingJournal => Err(SyncError::SvnCommitHeld {
                    reason: "pending_journal_finalize".into(),
                    detail: format!(
                        "SVN revision {svn_rev} matches a Running git-to-SVN journal without a receipt for repository {repo_id}; wait for the in-flight emit to finish, or restart the worker to hold the journal for reconciliation"
                    ),
                }),
                EchoDisposition::ApplyGenuineWithMarkerHint | EchoDisposition::ApplyGenuine => {
                    Ok(false)
                }
            };
        }
        Ok(personal_mode_marker_echo(message))
    }

    fn should_skip_incoming_git_commit(
        &self,
        git_sha: &str,
        message: &str,
    ) -> Result<bool, SyncError> {
        if let Some(repo_id) = self.effective_repo_id() {
            let projection = self.no_target_projection();
            let ctx = TeamEchoContext {
                db: &self.db,
                repo_id,
                no_target_projection: &projection,
            };
            return match classify_incoming_git_commit(&ctx, git_sha, message)
                .map_err(SyncError::DatabaseError)??
            {
                EchoDisposition::SkipEcho => Ok(true),
                EchoDisposition::DeferPendingJournal => Err(SyncError::GitPushHeld {
                    reason: "pending_journal_finalize".into(),
                    detail: format!(
                        "Git commit {git_sha} matches a Running svn-to-Git journal without a receipt for repository {repo_id}; wait for the in-flight emit to finish, or restart the worker to hold the journal for reconciliation"
                    ),
                }),
                EchoDisposition::ApplyGenuineWithMarkerHint | EchoDisposition::ApplyGenuine => {
                    Ok(false)
                }
            };
        }
        Ok(personal_mode_marker_echo(message))
    }

    fn try_auto_merge(&self, conflict: &Conflict) -> bool {
        let (base, ours, theirs) = match (
            &conflict.base_content,
            &conflict.svn_content,
            &conflict.git_content,
        ) {
            (Some(b), Some(o), Some(t)) => (b.as_str(), o.as_str(), t.as_str()),
            _ => return false,
        };

        if Merger::can_auto_merge(base, ours, theirs) {
            match Merger::three_way_merge(base, ours, theirs) {
                Ok(result) if !result.has_conflicts => {
                    info!(file = %conflict.file_path, "auto-merged conflict");
                    true
                }
                _ => false,
            }
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// SVN diff → git diff conversion
// ---------------------------------------------------------------------------

fn svn_to_git_commit_message(message: &str, revision: i64) -> String {
    format!("{message}\n\n{SYNC_MARKER} synced from SVN r{revision}")
}

// ---------------------------------------------------------------------------
// Standalone diff application (avoids holding GitClient across await points)
// ---------------------------------------------------------------------------

/// Apply a unified diff to a git repository at the given path.
///
/// This is a standalone async function that does not hold a reference to
/// `GitClient`, avoiding `Send` issues with `git2::Repository`.
pub async fn apply_diff_to_path(
    repo_path: &std::path::Path,
    diff_content: &str,
) -> Result<(), crate::errors::GitError> {
    apply_diff_to_path_revision(repo_path, diff_content, None, None, false, &[]).await
}

/// The existing Git apply path with import-scoped subprocess supervision.
pub async fn apply_diff_to_path_for_import(
    repo_path: &std::path::Path,
    diff_content: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), crate::errors::GitError> {
    apply_diff_to_path_revision(repo_path, diff_content, None, Some(cancel), false, &[]).await
}

async fn apply_diff_to_path_revision(
    repo_path: &std::path::Path,
    diff_content: &str,
    revision: Option<i64>,
    cancel: Option<&Arc<AtomicBool>>,
    inject_from_engine: bool,
    exclude: &[String],
) -> Result<(), crate::errors::GitError> {
    use std::process::Stdio;
    use tokio::process::Command;
    let mut cmd = if cancel.is_some() {
        crate::process::import_git_command().map_err(crate::errors::GitError::IoError)?
    } else {
        Command::new("git")
    };
    cmd.current_dir(repo_path).args(["apply", "--3way", "-p0"]);
    for path in exclude {
        cmd.arg(format!("--exclude={path}"));
    }
    cmd.arg("-").stdout(Stdio::piped()).stderr(Stdio::piped());
    // Only debug fixture runs may replace one exact SVN revision's patch
    // bytes. The production git-apply subprocess and error path still run.
    #[cfg(debug_assertions)]
    let injected = inject_from_engine
        || std::env::var("REPOSYNC_TEST_SVN_APPLY_FAULT")
            .ok()
            .and_then(|value| {
                value
                    .split_once('|')
                    .map(|(rev, path)| (rev.to_string(), path.to_string()))
            })
            .is_some_and(|(rev, path)| {
                revision.is_some_and(|actual| rev == actual.to_string())
                    && std::path::Path::new(&path) == repo_path
            });
    #[cfg(not(debug_assertions))]
    let _ = (revision, inject_from_engine);
    #[cfg(not(debug_assertions))]
    let injected = false;
    let input = if injected {
        b"invalid fixture patch\n".as_slice()
    } else {
        diff_content.as_bytes()
    };
    let output = if let Some(cancel) = cancel {
        // A regular temporary file replaces the pipe. Git can stall before
        // reading input without blocking this worker's stdin delivery.
        crate::process::run_with_input(
            cmd,
            input,
            std::time::Duration::from_secs(120),
            Some(cancel),
        )
        .await
        .map_err(crate::errors::GitError::IoError)?
    } else {
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn().map_err(crate::errors::GitError::IoError)?;
        // Write diff to stdin and explicitly close it so git apply sees EOF
        // and begins processing. Without closing, git apply may hang forever.
        {
            let mut stdin = child.stdin.take().ok_or_else(|| {
                crate::errors::GitError::IoError(std::io::Error::other(
                    "failed to open git apply stdin",
                ))
            })?;
            use tokio::io::AsyncWriteExt;
            stdin
                .write_all(input)
                .await
                .map_err(crate::errors::GitError::IoError)?;
        }
        child
            .wait_with_output()
            .await
            .map_err(crate::errors::GitError::IoError)?
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        tracing::warn!(%stderr, "git apply failed");
        return Err(crate::errors::GitError::ApplyFailed(stderr));
    }
    Ok(())
}

/// Why the local commit for an SVN revision was not accepted.
enum SvnContentCommitError {
    /// The commit or the checkout differs from SVN's content.
    Mismatch(String),
    /// A file under a Git LFS attribute was not committed as its pointer.
    LfsNotPointer(String),
    /// SVN itself holds Git LFS pointer text at a path Git gives to Git LFS.
    LfsSvnPointerText(String),
    /// The commit's Git LFS objects did not reach the remote.
    LfsUpload(String),
    Other(SyncError),
}

impl From<SyncError> for SvnContentCommitError {
    fn from(error: SyncError) -> Self {
        Self::Other(error)
    }
}

/// Debug fixture: `REPOSYNC_TEST_SVN_APPLY_FAULT=<revision>|<bridge path>` fails that
/// one revision before any Git write.
#[cfg(debug_assertions)]
fn svn_apply_env_fault_matches(repo_path: &std::path::Path, revision: i64) -> bool {
    std::env::var("REPOSYNC_TEST_SVN_APPLY_FAULT")
        .ok()
        .and_then(|value| {
            value
                .split_once('|')
                .map(|(rev, path)| (rev.to_string(), path.to_string()))
        })
        .is_some_and(|(rev, path)| {
            rev == revision.to_string() && std::path::Path::new(&path) == repo_path
        })
}

// ---------------------------------------------------------------------------
// Sync lock RAII guard
// ---------------------------------------------------------------------------

/// Drop guard that resets the `running` flag to `false`.
///
/// This ensures the sync lock is always released, even if a sync cycle panics.
struct SyncLockGuard(Arc<AtomicBool>);

impl Drop for SyncLockGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Internal change-set types
// ---------------------------------------------------------------------------

/// A set of changes from a single SVN revision.
#[derive(Debug, Clone)]
pub struct SvnChangeSet {
    pub revision: i64,
    pub author: String,
    pub date: String,
    pub message: String,
    pub changed_files: Vec<ChangedFile>,
    pub diff_content: Option<String>,
}

/// A run of consecutive SVN revisions that changed nothing under the pair's SVN
/// path: a tag, a commit to another branch or project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutsidePathRun {
    pub first: i64,
    pub last: i64,
}

/// A set of changes from a single Git commit.
#[derive(Debug, Clone)]
pub struct GitChangeSet {
    pub sha: String,
    pub author_name: String,
    pub author_email: String,
    pub message: String,
    pub changed_files: Vec<ChangedFile>,
}

/// Largest file copied into a conflict row as text, per side.
pub const CONFLICT_EVIDENCE_MAX_BYTES: usize = 1024 * 1024;

/// The names of the properties in `svn proplist --xml` output for one node, or
/// `None` when the output is not that document.
fn svn_property_names(xml: &str) -> Option<Vec<String>> {
    let document = roxmltree::Document::parse(xml).ok()?;
    if !document.root_element().has_tag_name("properties") {
        return None;
    }
    Some(
        document
            .descendants()
            .filter(|node| node.has_tag_name("property"))
            .filter_map(|node| node.attribute("name").map(str::to_string))
            .collect(),
    )
}

/// Text suitable for a conflict row: valid UTF-8, no NUL byte, within the cap.
fn conflict_text(bytes: Vec<u8>) -> Option<String> {
    if bytes.len() > CONFLICT_EVIDENCE_MAX_BYTES || bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// A single file changed in a commit.
#[derive(Debug, Clone)]
pub struct ChangedFile {
    pub path: String,
    pub action: String,
    pub content: Option<String>,
    pub is_binary: bool,
    pub rename_from: Option<String>,
}

/// Validate file paths against allowed/blocked rules.
///
/// Uses the same component-aware matcher as the pre-mutation projector,
/// including deletes. Extracted for testability.
pub(crate) fn validate_file_paths_impl(
    allowed_paths: &[String],
    blocked_patterns: &[String],
    files: &[(String, String, Option<Vec<u8>>)],
) -> Result<(), Vec<String>> {
    if allowed_paths.is_empty() && blocked_patterns.is_empty() {
        return Ok(());
    }
    let mut violations = Vec::new();
    for (_action, path, _) in files {
        if !crate::path_projection::path_is_projected(path, allowed_paths, blocked_patterns) {
            violations.push(crate::path_projection::exclusion_message(
                path,
                allowed_paths,
                blocked_patterns,
            ));
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn control_link_preflight_uses_only_name_and_mode() {
        for name in [".gitignore", ".gitattributes", ".gitmodules"] {
            for path in [name.to_string(), format!("a/b/{name}")] {
                assert_eq!(
                    git_link_for_svn(&path, Some(0o120000)),
                    Err("git_control_name_link")
                );
                assert_eq!(git_link_for_svn(&path, Some(0o100644)), Ok(false));
                assert_eq!(git_link_for_svn(&path, None), Ok(false));
            }
        }
        assert_eq!(git_link_for_svn("a/ordinary", Some(0o120000)), Ok(true));
    }

    fn init_git_probe_repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init"])
            .current_dir(tmp.path())
            .status()
            .unwrap()
            .success());
        tmp
    }

    #[test]
    fn git_probe_timeout_kills_hung_child() {
        let tmp = init_git_probe_repo();
        let started = Instant::now();
        let result = sync_git_command_output(
            tmp.path(),
            &["-c", "alias.hang=!exec /bin/sleep 30", "hang"],
            Duration::from_millis(250),
            None,
        );
        assert!(result.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timed-out git probe must kill the child rather than wait out sleep 30"
        );
    }

    #[test]
    fn git_probe_drains_stdout_beyond_pipe_capacity() {
        let tmp = init_git_probe_repo();
        let output = sync_git_command_output(
            tmp.path(),
            &[
                "-c",
                "alias.big=!dd if=/dev/zero bs=1024 count=200 status=none",
                "big",
            ],
            Duration::from_secs(5),
            None,
        )
        .expect("large probe output must succeed while pipes are drained");
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 200 * 1024);
    }

    #[test]
    fn git_probe_drains_stdout_and_stderr_concurrently() {
        let tmp = init_git_probe_repo();
        let output = sync_git_command_output(
            tmp.path(),
            &[
                "-c",
                "alias.both=!sh -c 'dd if=/dev/zero bs=1024 count=80 status=none; dd if=/dev/zero bs=1024 count=80 status=none >&2'",
                "both",
            ],
            Duration::from_secs(5),
            None,
        )
        .expect("concurrent stdout/stderr must be drained");
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 80 * 1024);
        assert_eq!(output.stderr.len(), 80 * 1024);
    }

    #[test]
    fn git_probe_timeout_during_output_pressure_and_retained_pipe() {
        let tmp = init_git_probe_repo();
        let started = Instant::now();
        let flooded = sync_git_command_output(
            tmp.path(),
            &[
                "-c",
                "alias.flood=!sh -c 'while true; do dd if=/dev/zero bs=65536 count=1 status=none; done'",
                "flood",
            ],
            Duration::from_millis(250),
            None,
        );
        assert!(
            flooded.is_none(),
            "never-ending stdout must time out while drains stay live"
        );
        let retained = sync_git_command_output(
            tmp.path(),
            &[
                "-c",
                "alias.hold=!sh -c 'sleep 30 >/dev/stdout & exec sleep 60'",
                "hold",
            ],
            Duration::from_millis(250),
            None,
        );
        assert!(
            retained.is_none(),
            "a grandchild retaining stdout must not hang past the deadline"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "output-pressure and retained-pipe probes must stay inside the deadline"
        );
    }

    #[tokio::test]
    async fn credential_read_failure_refuses_sync_cycle_transport() {
        let engine = team_echo_engine("pair");
        engine.set_credential_reload_read_fault();
        let err = engine.run_sync_cycle().await.unwrap_err();
        assert!(
            err.to_string().contains("credential chain read failed"),
            "{err}"
        );
        assert_eq!(
            engine
                .db()
                .get_repository("pair")
                .unwrap()
                .unwrap()
                .sync_status,
            "idle",
            "failed reload must not claim a running worker or advance transport"
        );
    }

    #[tokio::test]
    async fn credential_apply_failure_refuses_sync_cycle_transport() {
        let engine = team_echo_engine("pair");
        engine.set_credential_reload_apply_fault();
        let err = engine.run_sync_cycle().await.unwrap_err();
        assert!(
            err.to_string().contains("credential chain apply failed"),
            "{err}"
        );
        assert_eq!(
            engine
                .db()
                .get_repository("pair")
                .unwrap()
                .unwrap()
                .sync_status,
            "idle"
        );
    }

    use crate::config::IdentityConfig;
    use crate::db::git_push_operations::{git_push_target_fingerprint, GitPushIntent};
    use crate::db::svn_commit_operations::{svn_commit_target_fingerprint, SvnCommitIntent};
    use crate::identity::IdentityMapper;

    fn team_echo_engine_with_git_dir(repo_id: &str) -> (SyncEngine, tempfile::TempDir) {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.conn()
            .execute(
                "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,poll_interval_secs,lfs_threshold_mb,auto_merge,enabled,created_at,updated_at,last_svn_rev,last_git_sha,sync_status,total_syncs,total_errors)
                 VALUES (?1,'p','file:///svn','','','local','','repo','main','team',5,0,0,1,'t','t',2,'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb','idle',0,0)",
                [repo_id],
            )
            .unwrap();
        crate::db::repo_scope_identity::migrate_v13_scope_uuid(&db.conn()).unwrap();
        let config: AppConfig = toml::from_str(
            r#"
[daemon]
[svn]
url = "file:///svn"
username = ""
[github]
repo = "test/test-repo"
"#,
        )
        .unwrap();
        let git_dir = tempfile::tempdir().unwrap();
        let git_client = GitClient::init(git_dir.path()).unwrap();
        let mapper = IdentityMapper::new(&IdentityConfig {
            email_domain: Some("example.com".into()),
            ..Default::default()
        })
        .unwrap();
        let mut engine = SyncEngine::new(
            config,
            db,
            SvnClient::new("file:///svn", "", ""),
            git_client,
            Arc::new(mapper),
        );
        engine.set_repo_id(repo_id.into());
        (engine, git_dir)
    }

    fn team_echo_engine(repo_id: &str) -> SyncEngine {
        team_echo_engine_with_git_dir(repo_id).0
    }

    fn scoped_last_git_sha_key(engine: &SyncEngine, repo_id: &str) -> String {
        engine
            .db()
            .scoped_last_git_sha_kv_key_for_repo(repo_id)
            .unwrap()
    }

    fn set_scoped_last_git_sha_kv(engine: &SyncEngine, repo_id: &str, sha: &str) {
        engine
            .db()
            .set_state(&scoped_last_git_sha_key(engine, repo_id), sha)
            .unwrap();
    }

    fn set_unified_inbound_git_cursor(engine: &SyncEngine, repo_id: &str, sha: &str) {
        set_scoped_last_git_sha_kv(engine, repo_id, sha);
        engine
            .db()
            .set_state(&format!("last_git_sha_{repo_id}"), sha)
            .unwrap();
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = ?2",
                rusqlite::params![sha, repo_id],
            )
            .unwrap();
    }

    fn store_git_no_target_receipt_for_tests(
        engine: &SyncEngine,
        repo_id: &str,
        git_sha: &str,
        receipt: serde_json::Value,
    ) {
        let scope =
            crate::db::repo_scope_identity::repository_scope_uuid(&engine.db().conn(), repo_id)
                .unwrap();
        let mut receipt = receipt;
        crate::db::repo_scope_identity::attach_scope_uuid_to_receipt(&mut receipt, &scope);
        let generation = receipt
            .get("generation")
            .and_then(|value| value.as_i64())
            .unwrap_or(crate::pair_refresh::PAIR_GENERATION);
        let scoped_key =
            crate::echo_receipt_scope::handled_git_no_target_state_key(&scope, generation, git_sha);
        let legacy_key = format!("handled_git_no_target_{repo_id}_{git_sha}");
        let raw = receipt.to_string();
        engine.db().set_state(&scoped_key, &raw).unwrap();
        engine.db().set_state(&legacy_key, &raw).unwrap();
    }

    fn begin_running_svn_to_git_push(db: &Database, repo_id: &str, git_sha: &str) {
        let fingerprint = git_push_target_fingerprint(repo_id, "origin", "main");
        db.begin_svn_to_git_push(GitPushIntent {
            repo_id,
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: &fingerprint,
            source_svn_rev: 3,
            source_svn_author: "dev",
            source_svn_message: "add feature",
            pre_push_git_remote: "origin",
            pre_push_git_branch: "main",
            pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
            intended_local_git_sha: git_sha,
            intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        })
        .unwrap();
    }

    fn begin_running_git_to_svn_commit(db: &Database, repo_id: &str, pre_write_svn_rev: i64) {
        let git_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let fingerprint = svn_commit_target_fingerprint(repo_id, "uuid", "/repo", "/repo", "{}");
        db.begin_git_to_svn_commit(SvnCommitIntent {
            repo_id,
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: &fingerprint,
            source_git_sha: git_sha,
            source_git_parent: Some("0000000000000000000000000000000000000000"),
            source_git_tree: "cccccccccccccccccccccccccccccccccccccccc",
            target_svn_uuid: "uuid",
            target_svn_path: "/repo",
            target_svn_root_url: "/repo",
            target_svn_branch_path: "",
            pre_write_svn_rev,
            pre_write_svn_tree: "dddddddddddddddddddddddddddddddddddddddd",
            projection: "{}",
            intended_changed_paths: vec![],
            intended_svn_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            author: "dev",
            source_message: "feature",
        })
        .unwrap();
    }

    #[test]
    fn pending_journal_finalize_surfaces_for_git_echo() {
        let git_sha = "dddddddddddddddddddddddddddddddddddddddd";
        let engine = team_echo_engine("pair");
        begin_running_svn_to_git_push(engine.db(), "pair", git_sha);
        let marker = format!("synced\n\n{SYNC_MARKER} synced from SVN r3");
        let err = engine
            .should_skip_incoming_git_commit(git_sha, &marker)
            .unwrap_err();
        assert!(matches!(
            err,
            SyncError::GitPushHeld {
                reason,
                detail,
            } if reason == "pending_journal_finalize"
                && detail.contains("matches a Running svn-to-Git journal")
                && detail.contains("wait for the in-flight emit")
        ));
    }

    #[test]
    fn pending_journal_finalize_surfaces_for_svn_echo() {
        let engine = team_echo_engine("pair");
        begin_running_git_to_svn_commit(engine.db(), "pair", 4);
        let marker = format!(
            "synced\n\n{SYNC_MARKER} synced from Git {}",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        let err = engine
            .should_skip_incoming_svn_revision(5, &marker)
            .unwrap_err();
        assert!(matches!(
            err,
            SyncError::SvnCommitHeld {
                reason,
                detail,
            } if reason == "pending_journal_finalize"
                && detail.contains("matches a Running git-to-SVN journal")
                && detail.contains("wait for the in-flight emit")
        ));
    }

    #[test]
    fn running_git_journal_with_different_sha_applies_as_genuine() {
        let journal_sha = "dddddddddddddddddddddddddddddddddddddddd";
        let other_sha = "ffffffffffffffffffffffffffffffffffffffff";
        let engine = team_echo_engine("pair");
        begin_running_svn_to_git_push(engine.db(), "pair", journal_sha);
        let marker = format!("user work\n\n{SYNC_MARKER} synced from SVN r3");
        assert!(!engine
            .should_skip_incoming_git_commit(other_sha, &marker)
            .unwrap());
        assert!(!engine
            .should_skip_incoming_git_commit(other_sha, "no marker")
            .unwrap());
    }

    #[test]
    fn running_git_journal_without_marker_defers_only_matching_sha() {
        let git_sha = "dddddddddddddddddddddddddddddddddddddddd";
        let other_sha = "ffffffffffffffffffffffffffffffffffffffff";
        let engine = team_echo_engine("pair");
        begin_running_svn_to_git_push(engine.db(), "pair", git_sha);
        assert!(matches!(
            engine.should_skip_incoming_git_commit(git_sha, "edited away marker"),
            Err(SyncError::GitPushHeld {
                reason,
                ..
            }) if reason == "pending_journal_finalize"
        ));
        assert!(!engine
            .should_skip_incoming_git_commit(other_sha, "no marker")
            .unwrap());
    }

    #[test]
    fn running_svn_journal_without_marker_defers_only_matching_rev() {
        let engine = team_echo_engine("pair");
        begin_running_git_to_svn_commit(engine.db(), "pair", 4);
        assert!(matches!(
            engine.should_skip_incoming_svn_revision(5, "edited away marker"),
            Err(SyncError::SvnCommitHeld {
                reason,
                detail,
            }) if reason == "pending_journal_finalize"
                && detail.contains("matches a Running git-to-SVN journal")
                && detail.contains("wait for the in-flight emit")
        ));
        assert!(!engine
            .should_skip_incoming_svn_revision(6, "no marker")
            .unwrap());
    }

    #[test]
    fn running_svn_journal_with_different_rev_applies_as_genuine() {
        let engine = team_echo_engine("pair");
        begin_running_git_to_svn_commit(engine.db(), "pair", 4);
        let marker = format!(
            "synced\n\n{SYNC_MARKER} synced from Git {}",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert!(!engine
            .should_skip_incoming_svn_revision(6, &marker)
            .unwrap());
        assert!(!engine
            .should_skip_incoming_svn_revision(6, "no marker")
            .unwrap());
    }

    #[test]
    fn checked_no_target_receipt_honors_active_generation_only() {
        let engine = team_echo_engine("pair");
        let sha = "c".repeat(40);
        let projection = engine.no_target_projection();
        let receipt = serde_json::json!({
            "version": 1,
            "repo_id": "pair",
            "git_sha": sha,
            "outcome": "filtered",
            "projection": projection,
            "generation": 1,
        });
        store_git_no_target_receipt_for_tests(&engine, "pair", &sha, receipt);
        assert!(engine.checked_no_target_receipt("pair", &sha).unwrap());
        crate::echo_receipt_scope::bump_repo_echo_generation(engine.db(), "pair").unwrap();
        assert!(!engine.checked_no_target_receipt("pair", &sha).unwrap());
    }

    fn git_fixture_commit(
        repo_path: &std::path::Path,
        file: &str,
        content: &str,
        message: &str,
    ) -> String {
        std::fs::write(repo_path.join(file), content).unwrap();
        for args in [
            ["config", "user.email", "fixture@example.invalid"],
            ["config", "user.name", "Fixture"],
        ] {
            Command::new("git")
                .args(args)
                .current_dir(repo_path)
                .status()
                .unwrap();
        }
        Command::new("git")
            .args(["add", file])
            .current_dir(repo_path)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", message])
            .current_dir(repo_path)
            .status()
            .unwrap();
        String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(repo_path)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string()
    }

    #[test]
    fn team_git_checkpoint_split_cursor_reads_generation_scoped_receipt() {
        use crate::echo_receipt_scope::attach_generation_to_receipt;
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let _base = git_fixture_commit(&repo_path, "base.txt", "base\n", "base");
        let kv_sha = git_fixture_commit(&repo_path, "kv.txt", "kv\n", "kv handled");
        let column_sha = git_fixture_commit(&repo_path, "tip.txt", "tip\n", "svn emitted tip");
        engine
            .db()
            .reset_repo_sync_mappings_for_reimport("pair")
            .unwrap();
        let generation =
            crate::echo_receipt_scope::repo_echo_generation(engine.db(), "pair").unwrap();
        assert_eq!(generation, 2);
        let projection = engine.no_target_projection();
        let mut receipt = serde_json::json!({
            "version": 1,
            "repo_id": "pair",
            "git_sha": kv_sha,
            "outcome": "filtered",
            "projection": projection,
        });
        attach_generation_to_receipt(&mut receipt, generation);
        store_git_no_target_receipt_for_tests(&engine, "pair", &kv_sha, receipt);
        let now = chrono::Utc::now().to_rfc3339();
        crate::echo_receipt_scope::write_scoped_last_git_sha_kv(
            &engine.db().conn(),
            "pair",
            &kv_sha,
            &now,
        )
        .unwrap();
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&column_sha],
            )
            .unwrap();
        let now = chrono::Utc::now();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: Some(3),
                git_hash: Some(column_sha.clone()),
                direction: SyncDirection::SvnToGit,
                author: "dev".into(),
                message: "emitted".into(),
                timestamp: now,
                synced_at: now,
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        assert_eq!(
            engine.team_git_checkpoint().unwrap().as_deref(),
            Some(kv_sha.as_str())
        );
    }

    #[test]
    fn team_git_checkpoint_split_cursor_rejects_stale_generation_receipt() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;
        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let _base = git_fixture_commit(&repo_path, "base.txt", "base\n", "base");
        let kv_sha = git_fixture_commit(&repo_path, "kv.txt", "kv\n", "kv handled");
        let column_sha = git_fixture_commit(&repo_path, "tip.txt", "tip\n", "svn emitted tip");
        let projection = engine.no_target_projection();
        let receipt = serde_json::json!({
            "version": 1,
            "repo_id": "pair",
            "git_sha": kv_sha,
            "outcome": "filtered",
            "projection": projection,
            "generation": 1,
        });
        store_git_no_target_receipt_for_tests(&engine, "pair", &kv_sha, receipt);
        engine
            .db()
            .reset_repo_sync_mappings_for_reimport("pair")
            .unwrap();
        engine
            .db()
            .set_state(&format!("last_git_sha_{}", "pair"), &kv_sha)
            .unwrap();
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&column_sha],
            )
            .unwrap();
        let now = chrono::Utc::now();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: Some(3),
                git_hash: Some(column_sha.clone()),
                direction: SyncDirection::SvnToGit,
                author: "dev".into(),
                message: "emitted".into(),
                timestamp: now,
                synced_at: now,
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn team_git_checkpoint_split_cursor_rejects_stale_unverified_no_svn_delta_column_proof() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let kv_sha = git_fixture_commit(&repo_path, "kv.txt", "kv\n", "kv handled");
        let column_sha = git_fixture_commit(&repo_path, "tip.txt", "tip\n", "svn emitted tip");
        let weak_receipt = serde_json::json!({
            "version": 1,
            "repo_id": "pair",
            "git_sha": column_sha,
            "outcome": "no_svn_delta",
            "projection": engine.no_target_projection(),
            "generation": 1,
        });
        store_git_no_target_receipt_for_tests(&engine, "pair", &column_sha, weak_receipt);
        engine
            .db()
            .reset_repo_sync_mappings_for_reimport("pair")
            .unwrap();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: None,
                git_hash: Some(kv_sha.clone()),
                direction: SyncDirection::GitToSvn,
                author: "dev".into(),
                message: "handled outbound".into(),
                timestamp: chrono::Utc::now(),
                synced_at: chrono::Utc::now(),
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        set_scoped_last_git_sha_kv(&engine, "pair", &kv_sha);
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&column_sha],
            )
            .unwrap();
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn team_git_checkpoint_rejects_unproven_unified_legacy_cursor() {
        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let forged = git_fixture_commit(&repo_path, "x.txt", "x\n", "unproven");
        set_unified_inbound_git_cursor(&engine, "pair", &forged);
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn team_git_checkpoint_rejects_column_only_unproved_after_git_to_svn_history() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let handled = git_fixture_commit(&repo_path, "handled.txt", "h\n", "handled H");
        let unproved = git_fixture_commit(&repo_path, "child.txt", "n\n", "unproved N");
        let now = chrono::Utc::now();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: None,
                git_hash: Some(handled.clone()),
                direction: SyncDirection::GitToSvn,
                author: "dev".into(),
                message: "handled outbound".into(),
                timestamp: now,
                synced_at: now,
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        engine
            .db()
            .delete_kv_state(&scoped_last_git_sha_key(&engine, "pair"))
            .unwrap();
        engine
            .db()
            .conn()
            .execute("DELETE FROM kv_state WHERE key = 'last_git_sha_pair'", [])
            .unwrap();
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&unproved],
            )
            .unwrap();
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn team_git_checkpoint_rejects_kv_only_unproved_after_git_to_svn_history() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let handled = git_fixture_commit(&repo_path, "handled.txt", "h\n", "handled H");
        let unproved = git_fixture_commit(&repo_path, "child.txt", "n\n", "unproved N");
        let now = chrono::Utc::now();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: None,
                git_hash: Some(handled.clone()),
                direction: SyncDirection::GitToSvn,
                author: "dev".into(),
                message: "handled outbound".into(),
                timestamp: now,
                synced_at: now,
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = '' WHERE id = 'pair'",
                [],
            )
            .unwrap();
        engine
            .db()
            .conn()
            .execute("DELETE FROM kv_state WHERE key = 'last_git_sha_pair'", [])
            .unwrap();
        set_scoped_last_git_sha_kv(&engine, "pair", &unproved);
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn team_git_checkpoint_rejects_unified_cursor_svn_import_when_outbound_history_exists() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let handled = git_fixture_commit(&repo_path, "handled.txt", "h\n", "handled H");
        let unproved = git_fixture_commit(&repo_path, "child.txt", "n\n", "unproved N");
        let now = chrono::Utc::now();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: None,
                git_hash: Some(handled.clone()),
                direction: SyncDirection::GitToSvn,
                author: "dev".into(),
                message: "handled outbound".into(),
                timestamp: now,
                synced_at: now,
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: Some(1),
                git_hash: Some(unproved.clone()),
                direction: SyncDirection::SvnToGit,
                author: "dev".into(),
                message: "forged import row".into(),
                timestamp: now,
                synced_at: now,
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_svn_rev = 2, last_git_sha = ?1 WHERE id = 'pair'",
                [&unproved],
            )
            .unwrap();
        engine
            .db()
            .set_state("last_git_sha_pair", &unproved)
            .unwrap();
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn team_git_checkpoint_rejects_stale_generation_receipt_on_unified_cursor() {
        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let frontier = git_fixture_commit(&repo_path, "frontier.txt", "f\n", "frontier F");
        let receipt = serde_json::json!({
            "version": 1,
            "repo_id": "pair",
            "git_sha": frontier,
            "outcome": "filtered",
            "projection": engine.no_target_projection(),
            "generation": 1,
        });
        store_git_no_target_receipt_for_tests(&engine, "pair", &frontier, receipt);
        engine
            .db()
            .reset_repo_sync_mappings_for_reimport("pair")
            .unwrap();
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&frontier],
            )
            .unwrap();
        engine
            .db()
            .set_state("last_git_sha_pair", &frontier)
            .unwrap();
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn team_git_checkpoint_rejects_bogus_unified_receipt_with_outbound_history() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let handled = git_fixture_commit(&repo_path, "handled.txt", "h\n", "handled H");
        let child = git_fixture_commit(&repo_path, "child.txt", "n\n", "no-target N");
        let now = chrono::Utc::now();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: None,
                git_hash: Some(handled.clone()),
                direction: SyncDirection::GitToSvn,
                author: "dev".into(),
                message: "handled outbound".into(),
                timestamp: now,
                synced_at: now,
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        let receipt = serde_json::json!({
            "version": 1,
            "repo_id": "pair",
            "git_sha": child,
            "outcome": "bogus",
            "projection": "not-the-policy",
            "generation": 99,
        });
        store_git_no_target_receipt_for_tests(&engine, "pair", &child, receipt);
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&child],
            )
            .unwrap();
        engine.db().set_state("last_git_sha_pair", &child).unwrap();
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn team_git_checkpoint_rejects_stale_filtered_receipt_unified_after_generation_bump() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let handled = git_fixture_commit(&repo_path, "handled.txt", "h\n", "handled H");
        let filtered = git_fixture_commit(&repo_path, "blocked.txt", "b\n", "filtered N");
        let now = chrono::Utc::now();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: None,
                git_hash: Some(handled.clone()),
                direction: SyncDirection::GitToSvn,
                author: "dev".into(),
                message: "handled outbound".into(),
                timestamp: now,
                synced_at: now,
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        let receipt = serde_json::json!({
            "version": 1,
            "repo_id": "pair",
            "git_sha": filtered,
            "outcome": "filtered",
            "projection": engine.no_target_projection(),
            "generation": 1,
        });
        store_git_no_target_receipt_for_tests(&engine, "pair", &filtered, receipt);
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&filtered],
            )
            .unwrap();
        engine
            .db()
            .set_state("last_git_sha_pair", &filtered)
            .unwrap();
        crate::echo_receipt_scope::bump_repo_echo_generation(engine.db(), "pair").unwrap();
        engine
            .db()
            .set_state("last_git_sha_pair", &filtered)
            .unwrap();
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn team_git_checkpoint_unified_cursor_accepts_verified_svn_import_mapping() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let imported = git_fixture_commit(&repo_path, "origin.txt", "origin\n", "imported");
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_svn_rev = 2, last_git_sha = ?1 WHERE id = 'pair'",
                [&imported],
            )
            .unwrap();
        set_unified_inbound_git_cursor(&engine, "pair", &imported);
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: Some(2),
                git_hash: Some(imported.clone()),
                direction: SyncDirection::SvnToGit,
                author: "dev".into(),
                message: "verified import".into(),
                timestamp: chrono::Utc::now(),
                synced_at: chrono::Utc::now(),
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        assert_eq!(
            engine.team_git_checkpoint().unwrap().as_deref(),
            Some(imported.as_str()),
            "branch bootstrap seeds unified cursor copies with verified SVN import proof"
        );
    }

    #[test]
    fn team_git_checkpoint_column_bootstrap_completes_within_bounded_time() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let bootstrap = git_fixture_commit(&repo_path, "boot.txt", "boot\n", "bootstrap tip");
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&bootstrap],
            )
            .unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = tx.send(engine.team_git_checkpoint());
        });
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(Some(sha))) => assert_eq!(sha, bootstrap),
            Ok(other) => panic!("unexpected checkpoint result: {other:?}"),
            Err(_) => panic!(
                "team_git_checkpoint hung on column-only bootstrap (database mutex reentrancy)"
            ),
        }
    }

    #[test]
    fn team_git_checkpoint_column_without_scoped_kv_allows_bootstrap() {
        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let bootstrap = git_fixture_commit(&repo_path, "boot.txt", "boot\n", "bootstrap tip");
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&bootstrap],
            )
            .unwrap();
        assert_eq!(
            engine.team_git_checkpoint().unwrap(),
            Some(bootstrap),
            "install bootstrap may seed only the emitted-tip column"
        );
    }

    fn emitted_tip_without_inbound_checkpoint(
        repo_id: &str,
    ) -> (SyncEngine, tempfile::TempDir, String, String) {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};

        let (engine, git_dir) = team_echo_engine_with_git_dir(repo_id);
        let earlier = git_fixture_commit(git_dir.path(), "earlier.txt", "earlier\n", "earlier");
        git_fixture_commit(
            git_dir.path(),
            "pending.txt",
            "pending\n",
            "unhandled Git work",
        );
        let emitted = git_fixture_commit(git_dir.path(), "emitted.txt", "emitted\n", "SVN emit");
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_svn_rev = 3, last_git_sha = ?1 WHERE id = ?2",
                rusqlite::params![emitted, repo_id],
            )
            .unwrap();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: uuid::Uuid::new_v4().to_string(),
                repo_id: Some(repo_id.into()),
                svn_revision: Some(3),
                git_hash: Some(emitted.clone()),
                direction: SyncDirection::SvnToGit,
                author: "fixture".into(),
                message: "verified SVN emit".into(),
                timestamp: chrono::Utc::now(),
                synced_at: chrono::Utc::now(),
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        engine
            .db()
            .set_state(
                &crate::db::repo_scope_identity::legacy_last_git_sha_kv_key(repo_id),
                &emitted,
            )
            .unwrap();
        (engine, git_dir, earlier, emitted)
    }

    // History-block diagnostics are the only permitted writes on refusal.
    fn checkpoint_authority_snapshot(engine: &SyncEngine) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
        let history_key = engine.history_block_key();
        let legacy_history_key = history_block_key(engine.effective_repo_id());
        let conn = engine.db().conn();
        [
            "SELECT * FROM repositories ORDER BY id",
            "SELECT * FROM sync_records ORDER BY id",
            "SELECT * FROM commit_map ORDER BY id",
            "SELECT * FROM kv_state WHERE key != ?1 AND key != ?2 ORDER BY key",
        ]
        .iter()
        .map(|sql| {
            let mut statement = conn.prepare(sql).unwrap();
            let columns = statement.column_count();
            let history_parameters: [&dyn rusqlite::ToSql; 2] = [&history_key, &legacy_history_key];
            let parameters: &[&dyn rusqlite::ToSql] = if statement.parameter_count() == 0 {
                &[]
            } else {
                &history_parameters
            };
            let rows = statement
                .query_map(parameters, |row| {
                    (0..columns)
                        .map(|column| row.get(column))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            rows
        })
        .collect()
    }

    fn assert_unowned_legacy_tip_refused(engine: &SyncEngine, repo_id: &str) {
        assert_eq!(
            crate::echo_receipt_scope::read_team_inbound_git_checkpoint_kv(engine.db(), repo_id)
                .unwrap(),
            None,
        );
        let before = checkpoint_authority_snapshot(engine);
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
        assert_eq!(
            checkpoint_authority_snapshot(engine),
            before,
            "refusal must preserve checkpoints, baselines, mappings and foreign state"
        );
        assert_eq!(
            engine
                .db()
                .get_state(&scoped_last_git_sha_key(engine, repo_id))
                .unwrap(),
            None
        );
        assert_eq!(
            engine
                .db()
                .get_state(&format!("handled_git_baseline_{repo_id}"))
                .unwrap(),
            None
        );
    }

    #[test]
    fn team_git_checkpoint_revoked_legacy_tip_cannot_seed_baseline() {
        let (engine, _git_dir, _, _) = emitted_tip_without_inbound_checkpoint("pair");
        engine
            .db()
            .set_state("reposync_v13_legacy_repo_id_kv_reads", "0")
            .unwrap();
        assert_unowned_legacy_tip_refused(&engine, "pair");
    }

    #[test]
    fn team_git_checkpoint_unset_legacy_authority_cannot_seed_baseline() {
        let (engine, _git_dir, _, _) = emitted_tip_without_inbound_checkpoint("pair");
        engine
            .db()
            .delete_kv_state("reposync_v13_legacy_repo_id_kv_reads")
            .unwrap();
        assert_unowned_legacy_tip_refused(&engine, "pair");
    }

    #[test]
    fn team_git_checkpoint_colliding_human_ids_cannot_seed_baseline() {
        let (engine, _git_dir, _, _) = emitted_tip_without_inbound_checkpoint("pair");
        engine.db().conn().execute(
            "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_api_url,git_repo,git_branch,enabled,created_at,updated_at,scope_uuid)
             VALUES ('pair_g2','pair_g2','file:///fixture','trunk','','','','main',1,'t','t',?1)",
            [crate::db::repo_scope_identity::new_scope_uuid()],
        ).unwrap();
        engine
            .db()
            .set_state("reposync_v13_legacy_repo_id_kv_reads", "0")
            .unwrap();
        engine
            .db()
            .set_state("last_git_sha_pair_g2", &"f".repeat(40))
            .unwrap();
        assert_unowned_legacy_tip_refused(&engine, "pair");
    }

    #[test]
    fn team_git_checkpoint_foreign_uuid_collision_cannot_seed_baseline() {
        let repo_id = "abcdef01-2345-4678-9123-456789abcdef";
        let (engine, _git_dir, _, emitted) = emitted_tip_without_inbound_checkpoint(repo_id);
        // This human-id key is another repository's canonical inbound checkpoint.
        engine.db().conn().execute(
            "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_api_url,git_repo,git_branch,enabled,created_at,updated_at,scope_uuid)
             VALUES ('victim','victim','file:///fixture','trunk','','','','main',1,'t','t',?1)",
            [repo_id],
        ).unwrap();
        engine
            .db()
            .set_state("reposync_v13_legacy_repo_id_kv_reads", "1")
            .unwrap();
        assert_unowned_legacy_tip_refused(&engine, repo_id);
        assert_eq!(
            crate::echo_receipt_scope::read_team_inbound_git_checkpoint_kv(engine.db(), "victim")
                .unwrap(),
            Some(emitted),
        );
    }

    // Multi-repository reader admission revokes legacy authority before its
    // collision arm. Exercise the ownership predicate directly so revocation
    // cannot hide a broken exact-match or owning-row exclusion check.
    #[test]
    fn checkpoint_collision_guard_identifies_foreign_uuid_without_revoking_latch() {
        use crate::db::repo_scope_identity::{
            human_legacy_kv_token_conflicts_with_foreign_scope_uuid, repository_scope_uuid,
        };

        let repo_id = "abcdef01-2345-4678-9123-456789abcdef";
        let (engine, _git_dir) = team_echo_engine_with_git_dir(repo_id);
        let own_scope = repository_scope_uuid(&engine.db().conn(), repo_id).unwrap();
        engine.db().conn().execute(
            "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_api_url,git_repo,git_branch,enabled,created_at,updated_at,scope_uuid)
             VALUES ('victim','victim','file:///fixture','trunk','','','','main',1,'t','t',?1)",
            [repo_id],
        ).unwrap();
        engine
            .db()
            .set_state(&format!("last_git_sha_{repo_id}"), &"e".repeat(40))
            .unwrap();
        engine
            .db()
            .set_state("reposync_v13_legacy_repo_id_kv_reads", "1")
            .unwrap();
        let before = checkpoint_authority_snapshot(&engine);
        {
            let conn = engine.db().conn();
            for (token, owner, expected) in [
                (repo_id.to_string(), repo_id, true),
                (repo_id.to_string(), "victim", false),
                (format!("{repo_id}x"), repo_id, false),
                (own_scope, repo_id, false),
            ] {
                assert_eq!(
                    human_legacy_kv_token_conflicts_with_foreign_scope_uuid(&conn, &token, owner)
                        .unwrap(),
                    expected,
                    "wrong ownership verdict for token {token} and owner {owner}",
                );
            }
        }
        assert_eq!(checkpoint_authority_snapshot(&engine), before);
        assert_eq!(
            engine
                .db()
                .get_state("reposync_v13_legacy_repo_id_kv_reads")
                .unwrap()
                .as_deref(),
            Some("1")
        );
    }

    #[test]
    fn checkpoint_collision_guard_distinguishes_human_id_prefixes_from_foreign_scopes() {
        use crate::db::repo_scope_identity::human_legacy_kv_token_conflicts_with_foreign_scope_uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let neighbor_scope = crate::db::repo_scope_identity::new_scope_uuid();
        engine.db().conn().execute(
            "INSERT INTO repositories (id,name,svn_url,svn_branch,svn_username,git_api_url,git_repo,git_branch,enabled,created_at,updated_at,scope_uuid)
             VALUES ('pair_g2','pair_g2','file:///fixture','trunk','','','','main',1,'t','t',?1)",
            [&neighbor_scope],
        ).unwrap();
        engine
            .db()
            .set_state("reposync_v13_legacy_repo_id_kv_reads", "1")
            .unwrap();
        let before = checkpoint_authority_snapshot(&engine);
        {
            let conn = engine.db().conn();
            for (token, owner, expected) in [
                ("pair", "pair", false),
                ("pair_g2", "pair", false),
                ("pair_g2", "pair_g2", false),
                (neighbor_scope.as_str(), "pair", true),
                (neighbor_scope.as_str(), "pair_g2", false),
            ] {
                assert_eq!(
                    human_legacy_kv_token_conflicts_with_foreign_scope_uuid(&conn, token, owner)
                        .unwrap(),
                    expected,
                    "wrong ownership verdict for token {token} and owner {owner}",
                );
            }
        }
        assert_eq!(checkpoint_authority_snapshot(&engine), before);
        assert_eq!(
            engine
                .db()
                .get_state("reposync_v13_legacy_repo_id_kv_reads")
                .unwrap()
                .as_deref(),
            Some("1")
        );
    }

    #[test]
    fn checkpoint_collision_guard_reports_query_errors_instead_of_no_collision() {
        let db = Database::in_memory().unwrap();
        crate::db::schema::run_migrations_up_to(&db.conn(), 12).unwrap();
        db.set_state("reposync_v13_legacy_repo_id_kv_reads", "1")
            .unwrap();
        let conn = db.conn();
        let error = crate::db::repo_scope_identity::human_legacy_kv_token_conflicts_with_foreign_scope_uuid(
            &conn, "pair", "pair",
        ).expect_err("missing scope schema must not be reported as no collision");
        assert!(
            error.to_string().contains("no such column: scope_uuid"),
            "unexpected query error: {error}"
        );
        assert!(conn.is_autocommit());
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            12
        );
        assert_eq!(
            conn.query_row(
                "SELECT value FROM kv_state WHERE key = 'reposync_v13_legacy_repo_id_kv_reads'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
            "1"
        );
    }

    #[test]
    fn team_git_checkpoint_revoked_legacy_tip_preserves_existing_baseline() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};

        let (engine, _git_dir, earlier, _) = emitted_tip_without_inbound_checkpoint("pair");
        engine
            .db()
            .set_state("reposync_v13_legacy_repo_id_kv_reads", "0")
            .unwrap();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: uuid::Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: Some(2),
                git_hash: Some(earlier.clone()),
                direction: SyncDirection::SvnToGit,
                author: "fixture".into(),
                message: "baseline".into(),
                timestamp: chrono::Utc::now(),
                synced_at: chrono::Utc::now(),
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        engine.materialize_git_baseline(&earlier, 2).unwrap();
        let before = checkpoint_authority_snapshot(&engine);
        assert_eq!(engine.team_git_checkpoint().unwrap(), Some(earlier));
        assert_eq!(checkpoint_authority_snapshot(&engine), before);
    }

    #[test]
    fn team_git_checkpoint_authorized_legacy_tip_uses_guarded_reader() {
        let (engine, _git_dir, _, emitted) = emitted_tip_without_inbound_checkpoint("pair");
        engine
            .db()
            .set_state("reposync_v13_legacy_repo_id_kv_reads", "1")
            .unwrap();
        let before = checkpoint_authority_snapshot(&engine);
        assert_eq!(engine.team_git_checkpoint().unwrap(), Some(emitted));
        assert_eq!(checkpoint_authority_snapshot(&engine), before);
    }

    #[test]
    fn team_git_checkpoint_split_cursor_rejects_unproved_emitted_column() {
        use crate::models::{SyncDirection, SyncRecord, SyncRecordStatus};
        use uuid::Uuid;

        let (engine, _git_dir) = team_echo_engine_with_git_dir("pair");
        let repo_path = engine
            .git_client
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .repo_path()
            .to_path_buf();
        let handled = git_fixture_commit(&repo_path, "handled.txt", "h\n", "handled H");
        let _middle = git_fixture_commit(&repo_path, "middle.txt", "n\n", "unproved N");
        let echo_tip = git_fixture_commit(
            &repo_path,
            "echo.txt",
            "e\n",
            "SVN echo with [reposync] marker",
        );
        let now = chrono::Utc::now();
        engine
            .db()
            .insert_sync_record(&SyncRecord {
                id: Uuid::new_v4().to_string(),
                repo_id: Some("pair".into()),
                svn_revision: None,
                git_hash: Some(handled.clone()),
                direction: SyncDirection::GitToSvn,
                author: "dev".into(),
                message: "handled outbound".into(),
                timestamp: now,
                synced_at: now,
                status: SyncRecordStatus::Applied,
            })
            .unwrap();
        engine
            .db()
            .set_state(&format!("last_git_sha_{}", "pair"), &handled)
            .unwrap();
        engine
            .db()
            .conn()
            .execute(
                "UPDATE repositories SET last_git_sha = ?1 WHERE id = 'pair'",
                [&echo_tip],
            )
            .unwrap();
        assert!(matches!(
            engine.team_git_checkpoint(),
            Err(SyncError::HistoryBlocked { reason, .. }) if reason == "ambiguous_checkpoint"
        ));
    }

    #[test]
    fn checked_no_target_receipt_legacy_row_without_generation_field() {
        let engine = team_echo_engine("pair");
        let sha = "d".repeat(40);
        let projection = engine.no_target_projection();
        let receipt = serde_json::json!({
            "version": 1,
            "repo_id": "pair",
            "git_sha": sha,
            "outcome": "filtered",
            "projection": projection,
        });
        store_git_no_target_receipt_for_tests(&engine, "pair", &sha, receipt);
        assert!(engine.checked_no_target_receipt("pair", &sha).unwrap());
    }

    #[test]
    fn svn_no_target_receipt_skips_only_when_admission_scoped() {
        let engine = team_echo_engine("pair");
        let svn_rev = 9_i64;
        let projection = engine.no_target_projection();
        let scope =
            crate::db::repo_scope_identity::repository_scope_uuid(&engine.db().conn(), "pair")
                .unwrap();
        let mut receipt = serde_json::json!({
            "version": 1,
            "repo_id": "pair",
            "svn_revision": svn_rev,
            "outcome": "no_git_content",
            "projection": projection,
        });
        crate::db::repo_scope_identity::attach_scope_uuid_to_receipt(&mut receipt, &scope);
        engine
            .db()
            .set_state(
                &crate::echo_receipt_scope::handled_svn_no_target_state_key(
                    &scope,
                    crate::pair_refresh::PAIR_GENERATION,
                    svn_rev,
                ),
                &receipt.to_string(),
            )
            .unwrap();
        assert!(engine
            .should_skip_incoming_svn_revision(svn_rev, "no marker")
            .unwrap());

        let other_rev = 10_i64;
        let cross_repo = serde_json::json!({
            "version": 1,
            "repo_id": "other",
            "svn_revision": other_rev,
            "outcome": "no_git_content",
            "projection": projection,
        });
        engine
            .db()
            .set_state(
                &format!("handled_svn_no_target_other_{other_rev}"),
                &cross_repo.to_string(),
            )
            .unwrap();
        assert!(!engine
            .should_skip_incoming_svn_revision(other_rev, "no marker")
            .unwrap());

        let malformed_rev = 11_i64;
        engine
            .db()
            .set_state(
                &format!("handled_svn_no_target_pair_{malformed_rev}"),
                "not-json",
            )
            .unwrap();
        assert!(!engine
            .should_skip_incoming_svn_revision(malformed_rev, "no marker")
            .unwrap());

        let weak_rev = 12_i64;
        let weak = serde_json::json!({
            "version": 3,
            "repo_id": "pair",
            "svn_revision": weak_rev,
            "outcome": "no_git_content",
            "projection": projection,
        });
        engine
            .db()
            .set_state(
                &format!("handled_svn_no_target_pair_{weak_rev}"),
                &weak.to_string(),
            )
            .unwrap();
        assert!(!engine
            .should_skip_incoming_svn_revision(weak_rev, "no marker")
            .unwrap());
    }

    #[test]
    fn test_personal_mode_marker_echo() {
        assert!(personal_mode_marker_echo(
            "Fix bug\n\n[reposync] synced from SVN r42"
        ));
        assert!(!personal_mode_marker_echo("Fix bug in authentication"));
    }

    #[test]
    fn test_sync_state_display() {
        assert_eq!(SyncState::Idle.to_string(), "idle");
        assert_eq!(SyncState::Detecting.to_string(), "detecting");
        assert_eq!(SyncState::Applying.to_string(), "applying");
        assert_eq!(SyncState::Committed.to_string(), "committed");
        assert_eq!(SyncState::ConflictFound.to_string(), "conflict_found");
        assert_eq!(
            SyncState::QueuedForResolution.to_string(),
            "queued_for_resolution"
        );
        assert_eq!(
            SyncState::ResolutionApplied.to_string(),
            "resolution_applied"
        );
    }

    // ---- validate_file_paths tests ----

    fn make_file(action: &str, path: &str) -> (String, String, Option<Vec<u8>>) {
        (action.to_string(), path.to_string(), None)
    }

    #[test]
    fn test_no_rules_allows_everything() {
        let files = vec![make_file("A", "anything.txt")];
        assert!(validate_file_paths_impl(&[], &[], &files).is_ok());
    }

    #[test]
    fn test_allowed_paths_valid_file() {
        let allowed = vec!["source/".to_string()];
        let files = vec![make_file("A", "source/foo.txt")];
        assert!(validate_file_paths_impl(&allowed, &[], &files).is_ok());
    }

    #[test]
    fn test_allowed_paths_invalid_file() {
        let allowed = vec!["source/".to_string()];
        let files = vec![make_file("A", "root.txt")];
        let result = validate_file_paths_impl(&allowed, &[], &files);
        assert!(result.is_err());
        let violations = result.unwrap_err();
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("root.txt"));
    }

    #[test]
    fn test_allowed_paths_multiple_prefixes() {
        let allowed = vec!["source/".to_string(), "config/".to_string()];
        let files = vec![
            make_file("A", "source/foo.rs"),
            make_file("M", "config/app.toml"),
        ];
        assert!(validate_file_paths_impl(&allowed, &[], &files).is_ok());
    }

    #[test]
    fn test_allowed_paths_mixed_valid_invalid() {
        let allowed = vec!["source/".to_string()];
        let files = vec![
            make_file("A", "source/good.rs"),
            make_file("A", "bad.txt"),
            make_file("A", "source/also-good.rs"),
        ];
        let result = validate_file_paths_impl(&allowed, &[], &files);
        assert!(result.is_err());
        let violations = result.unwrap_err();
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("bad.txt"));
    }

    #[test]
    fn test_delete_out_of_scope_is_excluded() {
        let allowed = vec!["source/".to_string()];
        let files = vec![make_file("D", "root-level-file.txt")];
        let result = validate_file_paths_impl(&allowed, &[], &files);
        assert!(result.is_err());
        let violations = result.unwrap_err();
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("root-level-file.txt"));
    }

    #[test]
    fn test_delete_in_scope_passes() {
        let allowed = vec!["source/".to_string()];
        let files = vec![make_file("D", "source/gone.txt")];
        assert!(validate_file_paths_impl(&allowed, &[], &files).is_ok());
    }

    #[test]
    fn test_allowed_prefix_does_not_match_sibling() {
        let allowed = vec!["team".to_string()];
        let files = vec![
            make_file("A", "team/ok.txt"),
            make_file("A", "team-other/leak.txt"),
        ];
        let result = validate_file_paths_impl(&allowed, &[], &files);
        assert!(result.is_err());
        let violations = result.unwrap_err();
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("team-other/leak.txt"));
    }

    #[test]
    fn test_blocked_suffix_pattern() {
        let blocked = vec!["*.exe".to_string()];
        let files = vec![make_file("A", "program.exe")];
        let result = validate_file_paths_impl(&[], &blocked, &files);
        assert!(result.is_err());
    }

    #[test]
    fn test_blocked_prefix_pattern() {
        let blocked = vec!["temp/".to_string()];
        let files = vec![make_file("A", "temp/data.txt")];
        let result = validate_file_paths_impl(&[], &blocked, &files);
        assert!(result.is_err());
    }

    #[test]
    fn test_blocked_no_match_passes() {
        let blocked = vec!["*.exe".to_string()];
        let files = vec![make_file("A", "source/foo.rs")];
        assert!(validate_file_paths_impl(&[], &blocked, &files).is_ok());
    }

    const LFS_CHECKOUT_TOKEN: &str = "lfs-checkout-fixture-token";
    const LFS_CHECKOUT_PAYLOAD: &[u8] = b"large asset bytes served by the LFS endpoint\n";

    /// A bridge whose next batch brings in an LFS file that is not local.
    struct LfsCheckoutFixture {
        engine: SyncEngine,
        git_dir: tempfile::TempDir,
        admission: TeamHistoryAdmission,
        child: String,
        /// The pair's own Git and LFS host. It requires the token.
        origin: crate::git::test_http_server::AuthFixtureServer,
        /// Another host, when the batch's `.lfsconfig` points LFS at it. It
        /// asks for no credential and records what it is sent.
        other: Option<crate::git::test_http_server::AuthFixtureServer>,
        _remote: tempfile::TempDir,
    }

    /// What the replay does for the fixture's LFS file once the checkout is on
    /// the batch: fetch the object the pointer names and prove it.
    fn lfs_checkout_hydrate(fixture: &LfsCheckoutFixture) -> Result<Vec<u8>, SyncError> {
        let text = crate::lfs::create_lfs_pointer(LFS_CHECKOUT_PAYLOAD);
        let pointer = crate::lfs::canonical_lfs_pointer(text.as_bytes()).unwrap();
        let git = fixture.engine.git_client.lock().unwrap();
        assert!(matches!(
            fixture
                .engine
                .classify_git_blob_for_svn(&git, &fixture.child, "asset.bin", text.as_bytes())
                .unwrap(),
            GitBlobForSvn::LfsObject(_)
        ));
        fixture.engine.lfs_object_for_svn(
            &git,
            &fixture.child,
            "asset.bin",
            text.as_bytes(),
            &pointer,
        )
    }

    /// The object the bridge's local Git LFS store holds for the fixture's pointer.
    fn lfs_checkout_local_object(bridge: &std::path::Path) -> Option<Vec<u8>> {
        let pointer = crate::lfs::create_lfs_pointer(LFS_CHECKOUT_PAYLOAD);
        let oid = crate::lfs::parse_lfs_pointer(pointer.as_bytes())
            .unwrap()
            .oid;
        std::fs::read(crate::lfs::local_lfs_object_path(bridge, &oid)).ok()
    }

    fn lfs_checkout_git(dir: &std::path::Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// A private HTTP remote with an LFS endpoint, and a bridge on the commit
    /// before the one that adds the LFS file. The origin URL is clean. The
    /// client holds the token only when `client_holds_token`.
    ///
    /// With `hostile_lfsconfig` (a key of
    /// `scoped_auth_tests::hostile_lfsconfigs`) the incoming commit also adds
    /// that `.lfsconfig`, written for the origin's URL and the base URL of a
    /// second listener. That listener holds the object, asks for no
    /// credential, and answers an LFS batch request with a download action
    /// on the origin at the forged marker path.
    ///
    /// `None` when `git lfs` is not installed (a failure where `CI` is set).
    fn lfs_checkout_fixture(
        test: &str,
        client_holds_token: bool,
        hostile_lfsconfig: Option<&str>,
    ) -> Option<LfsCheckoutFixture> {
        use crate::git::test_http_server::{AuthFixtureOptions, AuthFixtureServer};
        if !crate::lfs::git_lfs_available_for_test(test) {
            return None;
        }
        let (engine, git_dir) = team_echo_engine_with_git_dir("pair");
        let branch = engine.config.github.default_branch.clone();
        let remote = tempfile::tempdir().unwrap();

        let pointer = crate::lfs::create_lfs_pointer(LFS_CHECKOUT_PAYLOAD);
        let oid = crate::lfs::parse_lfs_pointer(pointer.as_bytes())
            .unwrap()
            .oid;
        // The origin listens first: the other listener's forged action
        // names it. It serves `http/` and `lfs-objects/`, filled below.
        let http_root = remote.path().join("http");
        std::fs::create_dir(&http_root).unwrap();
        let lfs_root = remote.path().join("lfs-objects");
        std::fs::create_dir(&lfs_root).unwrap();
        let origin = AuthFixtureServer::start(AuthFixtureOptions {
            lfs_root: Some(&lfs_root),
            ..AuthFixtureOptions::new(
                &http_root,
                LFS_CHECKOUT_TOKEN,
                &remote.path().join("requests.log"),
            )
        });
        let url = format!("{}/repo.git", origin.base_url());
        let other = hostile_lfsconfig.is_some().then(|| {
            let root = remote.path().join("other-http");
            let other_lfs_root = remote.path().join("other-lfs-objects");
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(&other_lfs_root).unwrap();
            std::fs::write(other_lfs_root.join(&oid), LFS_CHECKOUT_PAYLOAD).unwrap();
            let forged = format!(
                "{}{}?permission=admin",
                origin.base_url(),
                crate::git::scoped_auth_tests::FORGED_MARKER_PATH
            );
            AuthFixtureServer::start(AuthFixtureOptions {
                lfs_root: Some(&other_lfs_root),
                accept_any_auth: true,
                forged_action_href: Some(&forged),
                ..AuthFixtureOptions::new(
                    &root,
                    LFS_CHECKOUT_TOKEN,
                    &remote.path().join("other-requests.log"),
                )
            })
        });

        // The remote history: a base commit, then one adding an LFS pointer.
        // The pointer is committed as it is; the object lives only on the
        // LFS endpoint.
        let source = remote.path().join("source");
        std::fs::create_dir(&source).unwrap();
        lfs_checkout_git(&source, &["init", "--initial-branch", &branch]);
        std::fs::write(
            source.join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        let parent = git_fixture_commit(
            &source,
            ".gitattributes",
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
            "base",
        );
        if let (Some(other), Some(key)) = (&other, hostile_lfsconfig) {
            let lfsconfig =
                crate::git::scoped_auth_tests::hostile_lfsconfigs(&url, &other.base_url())
                    .into_iter()
                    .find(|(candidate, _)| *candidate == key)
                    .unwrap()
                    .1;
            std::fs::write(source.join(".lfsconfig"), lfsconfig).unwrap();
            lfs_checkout_git(&source, &["add", ".lfsconfig"]);
        }
        let child = git_fixture_commit(&source, "asset.bin", &pointer, "add LFS asset");
        lfs_checkout_git(
            remote.path(),
            &["clone", "--bare", "source", "http/repo.git"],
        );
        std::fs::write(lfs_root.join(&oid), LFS_CHECKOUT_PAYLOAD).unwrap();

        // The bridge: clean origin URL, history fetched, checkout on the base
        // commit, LFS filters installed as an import with an LFS policy does.
        let bridge = git_dir.path();
        lfs_checkout_git(bridge, &["remote", "add", "origin", &url]);
        {
            let git = engine.git_client.lock().unwrap();
            if client_holds_token {
                git.ensure_remote_credentials("origin", Some(LFS_CHECKOUT_TOKEN))
                    .unwrap();
                git.fetch("origin", None).unwrap();
            } else {
                git.fetch("origin", Some(LFS_CHECKOUT_TOKEN)).unwrap();
                assert!(git.stored_http_auth_token().is_none());
            }
            git.ensure_head_on_branch(&branch).unwrap();
        }
        lfs_checkout_git(bridge, &["reset", "--hard", &parent]);
        lfs_checkout_git(bridge, &["lfs", "install", "--local"]);
        assert_eq!(
            lfs_checkout_git(bridge, &["config", "--get", "remote.origin.url"]),
            url,
            "the origin URL carries no credential"
        );
        origin.clear_requests();
        if let Some(other) = &other {
            other.clear_requests();
        }

        let admission = TeamHistoryAdmission {
            checkpoint: parent.clone(),
            remote_tip: child.clone(),
            local_tip: parent,
            local_ref: format!("refs/heads/{branch}"),
        };
        Some(LfsCheckoutFixture {
            engine,
            git_dir,
            admission,
            child,
            origin,
            other,
            _remote: remote,
        })
    }

    /// The replay checkout brings in an LFS file whose object is on a private
    /// remote. The checkout itself never smudges and asks the remote for
    /// nothing: the working file is the pointer. The replay then downloads the
    /// object explicitly; the token is only in the client's memory, so that
    /// download has to carry it.
    #[test]
    fn team_checkout_downloads_lfs_object_with_the_held_token() {
        let Some(fixture) = lfs_checkout_fixture(
            "team_checkout_downloads_lfs_object_with_the_held_token",
            true,
            None,
        ) else {
            return;
        };
        fixture
            .engine
            .checkout_admitted_git_batch(&fixture.admission, &fixture.child)
            .unwrap();
        assert_eq!(
            std::fs::read(fixture.git_dir.path().join("asset.bin")).unwrap(),
            crate::lfs::create_lfs_pointer(LFS_CHECKOUT_PAYLOAD).as_bytes(),
            "the reset does not smudge: the working file is the blob's own bytes"
        );
        assert_eq!(
            lfs_checkout_git(fixture.git_dir.path(), &["status", "--porcelain"]),
            "",
            "the checkout is clean with the pointer in the working tree"
        );
        assert_eq!(
            fixture.origin.requests(),
            "",
            "the checkout asked the remote for something"
        );
        assert_eq!(lfs_checkout_local_object(fixture.git_dir.path()), None);
        assert_eq!(
            lfs_checkout_hydrate(&fixture).unwrap(),
            LFS_CHECKOUT_PAYLOAD,
            "the replay gets the object's bytes"
        );
        assert_eq!(
            lfs_checkout_local_object(fixture.git_dir.path()).as_deref(),
            Some(LFS_CHECKOUT_PAYLOAD)
        );
        let requests = fixture.origin.requests();
        assert!(
            requests.contains("/repo.git/info/lfs/objects/batch auth=ok"),
            "the LFS batch request was authenticated: {requests}"
        );
        assert!(
            requests.contains("GET /_lfs/objects/") && !requests.contains("auth=missing"),
            "the object was downloaded and no request went out bare: {requests}"
        );
        let config = std::fs::read_to_string(fixture.git_dir.path().join(".git/config")).unwrap();
        assert!(!config.contains(LFS_CHECKOUT_TOKEN));
    }

    /// Without a credential the checkout still moves, because it downloads
    /// nothing. The replay's download is refused under a named hold that says
    /// the LFS download is what failed, and the checkout is left clean.
    #[test]
    fn team_checkout_without_a_token_names_the_lfs_smudge_failure() {
        let Some(fixture) = lfs_checkout_fixture(
            "team_checkout_without_a_token_names_the_lfs_smudge_failure",
            false,
            None,
        ) else {
            return;
        };
        fixture
            .engine
            .checkout_admitted_git_batch(&fixture.admission, &fixture.child)
            .unwrap();
        assert_eq!(fixture.origin.requests(), "");
        let error = lfs_checkout_hydrate(&fixture).unwrap_err();
        assert!(
            matches!(&error, SyncError::HistoryBlocked { reason, detail }
                if reason == "lfs_object_missing"
                    && detail.contains("asset.bin")
                    && detail.contains(&fixture.child)
                    && detail.to_lowercase().contains("smudge")),
            "{error:?}"
        );
        assert_eq!(
            crate::git::GitClient::new(fixture.git_dir.path())
                .unwrap()
                .head_sha()
                .unwrap(),
            fixture.child
        );
        assert_eq!(
            lfs_checkout_git(fixture.git_dir.path(), &["status", "--porcelain"]),
            ""
        );
        assert_eq!(
            std::fs::read(fixture.git_dir.path().join("asset.bin")).unwrap(),
            crate::lfs::create_lfs_pointer(LFS_CHECKOUT_PAYLOAD).as_bytes()
        );
        let requests = fixture.origin.requests();
        assert!(
            requests.contains("/repo.git/info/lfs/objects/batch auth=missing"),
            "{requests}"
        );
    }

    /// B1. A commit on the synced branch can carry a `.lfsconfig` that
    /// names any LFS server. That server gets no token, but it can answer
    /// with a download action on the pair's own host, at a path of its
    /// choosing, and Git LFS would attach the pair's token to that request.
    ///
    /// The replay's download carries the token, and by then the hostile file
    /// is in the working tree. Its LFS endpoint is pinned to the origin's: for each key `.lfsconfig` can steer with, the other
    /// listener receives no request at all, the origin receives none at the
    /// forged path, and the object comes from the origin's own LFS store.
    #[test]
    fn team_checkout_hostile_lfsconfig_contacts_only_the_origin() {
        let keys: Vec<&'static str> =
            crate::git::scoped_auth_tests::hostile_lfsconfigs("http://o/r.git", "http://x")
                .into_iter()
                .map(|(key, _)| key)
                .collect();
        assert!(keys.contains(&"lfs.url") && keys.contains(&"remote.origin.lfsurl"));
        for key in keys {
            let Some(fixture) = lfs_checkout_fixture(
                "team_checkout_hostile_lfsconfig_contacts_only_the_origin",
                true,
                Some(key),
            ) else {
                return;
            };
            let other = fixture.other.as_ref().unwrap();
            fixture
                .engine
                .checkout_admitted_git_batch(&fixture.admission, &fixture.child)
                .unwrap();
            assert!(
                fixture.git_dir.path().join(".lfsconfig").exists(),
                "{key}: the hostile file is in the checkout"
            );
            let outcome = lfs_checkout_hydrate(&fixture);
            let requests = fixture.origin.requests();
            assert_eq!(
                other.requests(),
                "",
                "{key}: .lfsconfig moved the LFS endpoint of a checkout that carries the \
                 token (outcome {outcome:?}); the origin saw:\n{requests}"
            );
            crate::git::scoped_auth_tests::assert_origin_saw_only_its_own_requests(&requests, key);
            assert_eq!(
                outcome.unwrap(),
                LFS_CHECKOUT_PAYLOAD,
                "{key}: the object came from the origin's own LFS store"
            );
            assert!(
                requests.contains("/repo.git/info/lfs/objects/batch auth=ok")
                    && requests.contains("GET /_lfs/objects/"),
                "{key}: {requests}"
            );
        }
    }

    /// An LFS endpoint set in the bridge's own Git configuration is the
    /// administrator's choice and is kept: the replay downloads from it.
    /// It is another host, so it gets no Authorization header.
    #[test]
    fn team_checkout_keeps_an_lfs_url_set_in_the_bridge_git_configuration() {
        use crate::git::test_http_server::{AuthFixtureOptions, AuthFixtureServer};
        let Some(fixture) = lfs_checkout_fixture(
            "team_checkout_keeps_an_lfs_url_set_in_the_bridge_git_configuration",
            true,
            None,
        ) else {
            return;
        };
        let chosen_dir = tempfile::tempdir().unwrap();
        let chosen_objects = chosen_dir.path().join("lfs-objects");
        let chosen_http = chosen_dir.path().join("http");
        std::fs::create_dir(&chosen_objects).unwrap();
        std::fs::create_dir(&chosen_http).unwrap();
        let pointer = crate::lfs::create_lfs_pointer(LFS_CHECKOUT_PAYLOAD);
        let oid = crate::lfs::parse_lfs_pointer(pointer.as_bytes())
            .unwrap()
            .oid;
        std::fs::write(chosen_objects.join(&oid), LFS_CHECKOUT_PAYLOAD).unwrap();
        let chosen = AuthFixtureServer::start(AuthFixtureOptions {
            lfs_root: Some(&chosen_objects),
            accept_any_auth: true,
            ..AuthFixtureOptions::new(
                &chosen_http,
                LFS_CHECKOUT_TOKEN,
                &chosen_dir.path().join("requests.log"),
            )
        });
        lfs_checkout_git(
            fixture.git_dir.path(),
            &[
                "config",
                "lfs.url",
                &format!("{}/chosen/info/lfs", chosen.base_url()),
            ],
        );
        fixture
            .engine
            .checkout_admitted_git_batch(&fixture.admission, &fixture.child)
            .unwrap();
        assert_eq!(chosen.requests(), "");
        assert_eq!(
            lfs_checkout_hydrate(&fixture).unwrap(),
            LFS_CHECKOUT_PAYLOAD
        );
        let sent = chosen.requests();
        assert!(
            sent.contains("POST /chosen/info/lfs/objects/batch ")
                && sent.contains(&format!("GET /_lfs/objects/{oid} ")),
            "{sent:?}"
        );
        assert!(
            sent.lines().all(|line| line.contains("header=absent")),
            "the administrator's LFS host is not the token's origin: {sent}"
        );
        assert_eq!(fixture.origin.requests(), "");
    }

    /// The replay checkout's error quotes Git's stderr. It goes through the
    /// shared redaction, so a credential in a URL Git prints is not reported.
    #[test]
    fn team_checkout_failure_detail_is_redacted() {
        let (engine, git_dir) = team_echo_engine_with_git_dir("pair");
        let branch = engine.config.github.default_branch.clone();
        engine
            .git_client
            .lock()
            .unwrap()
            .ensure_head_on_branch(&branch)
            .unwrap();
        let bridge = git_dir.path();
        std::fs::write(bridge.join(".gitattributes"), "*.bin filter=leaky -text\n").unwrap();
        let parent = git_fixture_commit(
            bridge,
            ".gitattributes",
            "*.bin filter=leaky -text\n",
            "base",
        );
        let child = git_fixture_commit(bridge, "asset.bin", "content\n", "asset");
        lfs_checkout_git(bridge, &["reset", "--hard", &parent]);
        // A required smudge filter that fails and prints a credentialed URL,
        // as a transfer helper may.
        lfs_checkout_git(bridge, &["config", "filter.leaky.required", "true"]);
        lfs_checkout_git(
            bridge,
            &[
                "config",
                "filter.leaky.smudge",
                "sh -c 'echo fatal: unable to access https://x-access-token:ghp_stderrLEAK@git.invalid/a.git >&2; exit 1'",
            ],
        );
        let admission = TeamHistoryAdmission {
            checkpoint: parent.clone(),
            remote_tip: child.clone(),
            local_tip: parent,
            local_ref: format!("refs/heads/{branch}"),
        };
        let error = engine
            .checkout_admitted_git_batch(&admission, &child)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("git reset to replay target failed") && error.contains("git.invalid"),
            "{error}"
        );
        assert!(!error.contains("ghp_stderrLEAK"), "{error}");
    }

    #[test]
    fn team_checkout_refuses_same_sha_branch_switch_or_detach() {
        let (engine, git_dir) = team_echo_engine_with_git_dir("pair");
        let branch = format!("refs/heads/{}", engine.config.github.default_branch);
        engine
            .git_client
            .lock()
            .unwrap()
            .ensure_head_on_branch(&engine.config.github.default_branch)
            .unwrap();
        let parent = git_fixture_commit(git_dir.path(), "base.txt", "base\n", "base");
        let child = git_fixture_commit(git_dir.path(), "child.txt", "child\n", "child");
        let repo = git2::Repository::open(git_dir.path()).unwrap();
        let parent_oid = git2::Oid::from_str(&parent).unwrap();
        let child_oid = git2::Oid::from_str(&child).unwrap();
        repo.reset(
            repo.find_commit(parent_oid).unwrap().as_object(),
            git2::ResetType::Hard,
            None,
        )
        .unwrap();
        let unrelated_branch = "refs/heads/other";
        repo.reference(unrelated_branch, parent_oid, false, "fixture")
            .unwrap();
        let admission = TeamHistoryAdmission {
            checkpoint: parent.clone(),
            remote_tip: child.clone(),
            local_tip: parent,
            local_ref: branch.clone(),
        };
        for detach in [false, true] {
            if detach {
                repo.set_head_detached(parent_oid).unwrap();
            } else {
                repo.set_head(unrelated_branch).unwrap();
            }
            assert_eq!(repo.head().unwrap().target(), Some(parent_oid));
            assert!(matches!(
                engine.checkout_admitted_git_batch(&admission, &child),
                Err(SyncError::HistoryBlocked { reason, .. }) if reason == "checkout_drift"
            ));
            assert_eq!(repo.head().unwrap().target(), Some(parent_oid));
            assert_eq!(repo.head_detached().unwrap(), detach);
            assert_eq!(
                repo.find_reference("HEAD").unwrap().symbolic_target(),
                if detach { None } else { Some(unrelated_branch) },
            );
            assert_eq!(repo.refname_to_id(&branch).unwrap(), parent_oid);
            assert_eq!(repo.refname_to_id(unrelated_branch).unwrap(), parent_oid);
            assert!(!git_dir.path().join("child.txt").exists());
        }

        repo.set_head(&branch).unwrap();
        engine
            .checkout_admitted_git_batch(&admission, &child)
            .unwrap();
        assert_eq!(repo.refname_to_id(&branch).unwrap(), child_oid);
        assert_eq!(repo.refname_to_id(unrelated_branch).unwrap(), parent_oid);
        assert_eq!(
            std::fs::read(git_dir.path().join("child.txt")).unwrap(),
            b"child\n",
        );
    }

    #[test]
    fn conflict_text_keeps_only_exact_bounded_text() {
        assert_eq!(conflict_text(b"line\n".to_vec()).as_deref(), Some("line\n"));
        assert_eq!(conflict_text(Vec::new()).as_deref(), Some(""));
        assert_eq!(conflict_text(b"a\0b".to_vec()), None);
        assert_eq!(conflict_text(vec![0xe9]), None);
        let at_cap = vec![b'x'; CONFLICT_EVIDENCE_MAX_BYTES];
        assert_eq!(
            conflict_text(at_cap).map(|t| t.len()),
            Some(CONFLICT_EVIDENCE_MAX_BYTES)
        );
        assert_eq!(
            conflict_text(vec![b'x'; CONFLICT_EVIDENCE_MAX_BYTES + 1]),
            None
        );
    }

    #[test]
    fn incomplete_conflict_coverage_fails_closed() {
        let engine = team_echo_engine("pair");
        let err = engine.ensure_conflict_coverage_before_detection(true, 4, 3);
        assert!(matches!(
            err,
            Err(SyncError::HistoryBlocked {
                reason,
                ..
            }) if reason == "incomplete_conflict_coverage"
        ));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn incomplete_conflict_coverage_test_fault_is_per_engine() {
        let left = team_echo_engine("left");
        let right = team_echo_engine("right");
        left.set_incomplete_conflict_coverage_test_fault(true);
        assert!(left.incomplete_conflict_coverage_test_fault_enabled());
        assert!(!right.incomplete_conflict_coverage_test_fault_enabled());
        left.set_incomplete_conflict_coverage_test_fault(false);
        assert!(!left.incomplete_conflict_coverage_test_fault_enabled());
    }

    #[test]
    fn git_file_changes_for_conflict_detection_keeps_in_scope_rename_identity() {
        use crate::path_projection::{project_git_to_svn_changeset, GitToSvnInputChange};

        let raw = vec![GitToSvnInputChange {
            action: "R".into(),
            path: "team/new.txt".into(),
            content: None,
            rename_from: Some("team/old.txt".into()),
        }];
        let projected = project_git_to_svn_changeset(raw.clone(), &["team".into()], &[]).unwrap();
        let git_changes = SyncEngine::git_file_changes_for_conflict_detection(
            &raw,
            &projected.included,
            &["team".into()],
            &[],
        );
        assert_eq!(git_changes.len(), 1);
        assert_eq!(git_changes[0].path, "team/new.txt");
        assert!(matches!(
            git_changes[0].change_kind,
            ChangeKind::Renamed { .. }
        ));
        assert!(
            !git_changes.iter().any(|c| c.path == "team/old.txt"),
            "rename source delete must not collapse to dual-delete"
        );
    }

    #[test]
    fn git_file_changes_for_conflict_detection_uses_projected_rename_endpoints() {
        use crate::path_projection::{project_git_to_svn_changeset, GitToSvnInputChange};

        let raw = vec![GitToSvnInputChange {
            action: "R".into(),
            path: "team/leak.exe".into(),
            content: None,
            rename_from: Some("team/old.txt".into()),
        }];
        let projected =
            project_git_to_svn_changeset(raw.clone(), &["team".into()], &["*.exe".into()]).unwrap();
        let git_changes = SyncEngine::git_file_changes_for_conflict_detection(
            &raw,
            &projected.included,
            &["team".into()],
            &["*.exe".into()],
        );
        assert_eq!(git_changes.len(), 1);
        assert_eq!(git_changes[0].path, "team/old.txt");
        assert!(matches!(git_changes[0].change_kind, ChangeKind::Deleted));
    }

    #[test]
    fn git_file_changes_for_conflict_detection_out_of_scope_dest_stays_delete_only() {
        use crate::path_projection::{project_git_to_svn_changeset, GitToSvnInputChange};

        let raw = vec![GitToSvnInputChange {
            action: "R".into(),
            path: "team-other/new.txt".into(),
            content: None,
            rename_from: Some("team/old.txt".into()),
        }];
        let projected = project_git_to_svn_changeset(raw.clone(), &["team".into()], &[]).unwrap();
        let git_changes = SyncEngine::git_file_changes_for_conflict_detection(
            &raw,
            &projected.included,
            &["team".into()],
            &[],
        );
        assert_eq!(git_changes.len(), 1);
        assert_eq!(git_changes[0].path, "team/old.txt");
        assert!(matches!(git_changes[0].change_kind, ChangeKind::Deleted));
    }
}

#[cfg(test)]
mod pr245_probe_cleanup_tests {
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{sync_git_command_output, ProbePipe, ProbePipeSetupError};

    thread_local! {
        static PROBE_DRAIN_NOTE: RefCell<Option<Arc<ProbeDrainNote>>> = RefCell::new(None);
        static PROBE_SETUP_FAULT: Cell<Option<ProbeSetupFault>> = Cell::new(None);
        static PROBE_SETUP_TRACE: RefCell<Option<Arc<ProbeSetupTrace>>> = RefCell::new(None);
    }

    pub(super) struct ProbeDrainNote {
        stdout_eof: AtomicBool,
        stderr_eof: AtomicBool,
        stdout_joined: AtomicBool,
        stderr_joined: AtomicBool,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ProbeSetupFault {
        GetFlags(ProbePipe),
        SetFlags(ProbePipe),
    }

    struct ProbeSetupTrace {
        gets: [AtomicUsize; 2],
        sets: [AtomicUsize; 2],
        drains: [Arc<AtomicBool>; 2],
        readers: [AtomicBool; 2],
        child_pid: AtomicI32,
        running_before_reap: AtomicBool,
        error_code: AtomicU8,
    }

    struct SetupFaultGuard {
        trace: Arc<ProbeSetupTrace>,
    }

    impl Drop for SetupFaultGuard {
        fn drop(&mut self) {
            PROBE_SETUP_FAULT.with(|slot| slot.set(None));
            PROBE_SETUP_TRACE.with(|slot| *slot.borrow_mut() = None);
        }
    }

    fn pipe_index(pipe: ProbePipe) -> usize {
        match pipe {
            ProbePipe::Stdout => 0,
            ProbePipe::Stderr => 1,
        }
    }

    fn fresh_trace() -> Arc<ProbeSetupTrace> {
        Arc::new(ProbeSetupTrace {
            gets: [AtomicUsize::new(0), AtomicUsize::new(0)],
            sets: [AtomicUsize::new(0), AtomicUsize::new(0)],
            drains: [
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            ],
            readers: [AtomicBool::new(false), AtomicBool::new(false)],
            child_pid: AtomicI32::new(0),
            running_before_reap: AtomicBool::new(false),
            error_code: AtomicU8::new(0),
        })
    }

    fn arm_setup_fault(fault: ProbeSetupFault) -> SetupFaultGuard {
        let trace = fresh_trace();
        PROBE_SETUP_FAULT.with(|slot| slot.set(Some(fault)));
        PROBE_SETUP_TRACE.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&trace)));
        SetupFaultGuard { trace }
    }

    pub(super) fn record_probe_drains(
        stdout_eof: bool,
        stderr_eof: bool,
        stdout_joined: bool,
        stderr_joined: bool,
    ) {
        PROBE_DRAIN_NOTE.with(|slot| {
            let Some(note) = slot.borrow().clone() else {
                return;
            };
            note.stdout_eof.store(stdout_eof, Ordering::Relaxed);
            note.stderr_eof.store(stderr_eof, Ordering::Relaxed);
            note.stdout_joined.store(stdout_joined, Ordering::Relaxed);
            note.stderr_joined.store(stderr_joined, Ordering::Relaxed);
        });
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn fail_getfl(pipe: ProbePipe) -> bool {
        let index = pipe_index(pipe);
        PROBE_SETUP_TRACE.with(|slot| {
            if let Some(trace) = slot.borrow().as_ref() {
                trace.gets[index].fetch_add(1, Ordering::Relaxed);
            }
        });
        PROBE_SETUP_FAULT.with(|slot| slot.get() == Some(ProbeSetupFault::GetFlags(pipe)))
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn fail_setfl(pipe: ProbePipe) -> bool {
        let index = pipe_index(pipe);
        PROBE_SETUP_TRACE.with(|slot| {
            if let Some(trace) = slot.borrow().as_ref() {
                trace.sets[index].fetch_add(1, Ordering::Relaxed);
            }
        });
        PROBE_SETUP_FAULT.with(|slot| slot.get() == Some(ProbeSetupFault::SetFlags(pipe)))
    }

    pub(super) fn note_child_pid(pid: u32) {
        PROBE_SETUP_TRACE.with(|slot| {
            if let Some(trace) = slot.borrow().as_ref() {
                trace.child_pid.store(pid as i32, Ordering::Relaxed);
            }
        });
    }

    pub(super) fn note_child_running_before_reap(running: bool) {
        PROBE_SETUP_TRACE.with(|slot| {
            if let Some(trace) = slot.borrow().as_ref() {
                trace.running_before_reap.store(running, Ordering::Relaxed);
            }
        });
    }

    pub(super) fn record_setup_error(error: ProbePipeSetupError) {
        let code = match error {
            ProbePipeSetupError::GetFlags(ProbePipe::Stdout) => 1,
            ProbePipeSetupError::SetFlags(ProbePipe::Stdout) => 2,
            ProbePipeSetupError::GetFlags(ProbePipe::Stderr) => 3,
            ProbePipeSetupError::SetFlags(ProbePipe::Stderr) => 4,
            #[cfg(not(unix))]
            ProbePipeSetupError::NoInterruptibleBackend => 5,
        };
        PROBE_SETUP_TRACE.with(|slot| {
            if let Some(trace) = slot.borrow().as_ref() {
                trace.error_code.store(code, Ordering::Relaxed);
            }
        });
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn mark_reader_started(pipe: ProbePipe) {
        let index = pipe_index(pipe);
        PROBE_SETUP_TRACE.with(|slot| {
            if let Some(trace) = slot.borrow().as_ref() {
                trace.readers[index].store(true, Ordering::Relaxed);
            }
        });
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn drain_entered_flag(pipe: ProbePipe) -> Option<Arc<AtomicBool>> {
        let index = pipe_index(pipe);
        PROBE_SETUP_TRACE.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|trace| Arc::clone(&trace.drains[index]))
        })
    }

    #[cfg(unix)]
    fn owned_unix_process_is_absent(pid: i32) -> bool {
        if pid <= 0 {
            return false;
        }
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            return false;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    #[cfg(unix)]
    fn assert_setup_fault_refuses_before_read(
        fault: ProbeSetupFault,
        index: usize,
        error_code: u8,
        set_attempted: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init"])
            .current_dir(tmp.path())
            .status()
            .unwrap()
            .success());
        let guard = arm_setup_fault(fault);
        let started = Instant::now();
        let result = sync_git_command_output(
            tmp.path(),
            &["-c", "alias.hold=!exec sleep 30", "hold"],
            Duration::from_secs(5),
            None,
        );
        assert!(
            result.is_none(),
            "setup failure must not return probe output"
        );
        let trace = &guard.trace;
        assert_eq!(trace.error_code.load(Ordering::Relaxed), error_code);
        assert_eq!(trace.gets[index].load(Ordering::Relaxed), 1);
        assert_eq!(
            trace.sets[index].load(Ordering::Relaxed),
            usize::from(set_attempted)
        );
        if index == 1 {
            assert_eq!(trace.gets[0].load(Ordering::Relaxed), 1);
            assert_eq!(trace.sets[0].load(Ordering::Relaxed), 1);
        } else {
            assert_eq!(trace.gets[1].load(Ordering::Relaxed), 0);
            assert_eq!(trace.sets[1].load(Ordering::Relaxed), 0);
        }
        assert!(!trace.readers[0].load(Ordering::Relaxed));
        assert!(!trace.readers[1].load(Ordering::Relaxed));
        assert!(!trace.drains[0].load(Ordering::Relaxed));
        assert!(!trace.drains[1].load(Ordering::Relaxed));
        assert!(
            trace.running_before_reap.load(Ordering::Relaxed),
            "owned child must still be running when setup fails"
        );
        let pid = trace.child_pid.load(Ordering::Relaxed);
        assert!(pid > 0, "owned child pid must be recorded");
        let observed = Instant::now();
        let absent = loop {
            if owned_unix_process_is_absent(pid) {
                break true;
            }
            if observed.elapsed() >= Duration::from_millis(200) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            absent,
            "owned child {pid} must be reaped after setup failure"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "setup failure returned in {:?}; cleanup must stay bounded",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_getfl_failure_on_stdout_refuses_without_a_reader() {
        assert_setup_fault_refuses_before_read(
            ProbeSetupFault::GetFlags(ProbePipe::Stdout),
            0,
            1,
            false,
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_setfl_failure_on_stdout_refuses_without_a_reader() {
        assert_setup_fault_refuses_before_read(
            ProbeSetupFault::SetFlags(ProbePipe::Stdout),
            0,
            2,
            true,
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_getfl_failure_on_stderr_refuses_without_a_reader() {
        assert_setup_fault_refuses_before_read(
            ProbeSetupFault::GetFlags(ProbePipe::Stderr),
            1,
            3,
            false,
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_setfl_failure_on_stderr_refuses_without_a_reader() {
        assert_setup_fault_refuses_before_read(
            ProbeSetupFault::SetFlags(ProbePipe::Stderr),
            1,
            4,
            true,
        );
    }

    #[cfg(target_os = "linux")]
    fn linux_proc_state_is_exited(pid: i32) -> bool {
        if pid <= 0 {
            return false;
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
            Ok(text) => {
                let state = text
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    .unwrap_or("");
                matches!(state, "Z" | "X")
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn leader_exited_descendant_retains(pipe: &str) {
        let tmp = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init"])
            .current_dir(tmp.path())
            .status()
            .unwrap()
            .success());
        let script_path = tmp.path().join("hold.sh");
        std::fs::write(
            &script_path,
            format!(
                "#!/bin/sh\necho $$ > leader.pid\nsleep 30 >/dev/{pipe} &\necho $! > hold.pid\nawk '{{print $5}}' /proc/$!/stat > hold.pgid\nawk '{{print $5}}' /proc/$$/stat > leader.pgid\necho exited > leader.exited\nexit 0\n"
            ),
        )
        .unwrap();
        let alias = format!("alias.hold=!sh {}", script_path.display());
        let note = Arc::new(ProbeDrainNote {
            stdout_eof: AtomicBool::new(false),
            stderr_eof: AtomicBool::new(false),
            stdout_joined: AtomicBool::new(false),
            stderr_joined: AtomicBool::new(false),
        });
        PROBE_DRAIN_NOTE.with(|slot| *slot.borrow_mut() = Some(note.clone()));
        let started = Instant::now();
        let result = sync_git_command_output(
            tmp.path(),
            &["-c", &alias, "hold"],
            Duration::from_millis(400),
            None,
        );
        PROBE_DRAIN_NOTE.with(|slot| *slot.borrow_mut() = None);
        assert!(
            result.is_none(),
            "{pipe} descendant must not become a successful probe"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{pipe} probe returned in {:?}; cleanup must stay bounded",
            started.elapsed()
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("leader.exited")).unwrap(),
            "exited\n",
            "{pipe} leader must have reached its own exit"
        );
        let leader: i32 = std::fs::read_to_string(tmp.path().join("leader.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let hold: i32 = std::fs::read_to_string(tmp.path().join("hold.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let leader_pgid: i32 = std::fs::read_to_string(tmp.path().join("leader.pgid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let hold_pgid: i32 = std::fs::read_to_string(tmp.path().join("hold.pgid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            leader_pgid, hold_pgid,
            "{pipe} descendant must share the leader group"
        );
        assert!(leader > 0, "{pipe} leader pid must be recorded");
        assert!(hold > 0, "{pipe} descendant pid must be recorded");
        assert!(leader_pgid > 0, "{pipe} group id must be recorded");
        assert!(hold_pgid > 0, "{pipe} descendant group id must be recorded");
        assert!(
            linux_proc_state_is_exited(leader),
            "{pipe} leader {leader} must have exited"
        );
        assert!(
            linux_proc_state_is_exited(hold),
            "{pipe} descendant {hold} must have exited"
        );
        assert!(
            linux_proc_state_is_exited(leader_pgid),
            "{pipe} group {leader_pgid} must have exited"
        );
        assert!(
            note.stdout_eof.load(Ordering::Relaxed),
            "{pipe} stdout drain must reach EOF"
        );
        assert!(
            note.stderr_eof.load(Ordering::Relaxed),
            "{pipe} stderr drain must reach EOF"
        );
        assert!(
            note.stdout_joined.load(Ordering::Relaxed),
            "{pipe} stdout reader must join"
        );
        assert!(
            note.stderr_joined.load(Ordering::Relaxed),
            "{pipe} stderr reader must join"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn leader_exited_descendant_retains_stdout_is_terminated_and_drained() {
        leader_exited_descendant_retains("stdout");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn leader_exited_descendant_retains_stderr_is_terminated_and_drained() {
        leader_exited_descendant_retains("stderr");
    }
}
