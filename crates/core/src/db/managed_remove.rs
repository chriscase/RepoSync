//! Durable KV journal for explicit managed removal (#65).
//!
//! Documents live in `kv_state` under `managed_remove_v1:`. Ordinary schema
//! stays at its existing operational version 13. Legacy root DELETE does not write this journal.
//!
//! Removal disables the registration, waits until #64 import / Git→SVN /
//! SVN→Git ownership is quiet, then deletes only exact per-repo secret keys and the
//! repository row. Commit mappings, audit rows, and remote history are kept.
//! Completed removals keep a tombstone and retained mappings for optional
//! restore while recovery data exists. A tombstone blocks a stale job from
//! inserting the same id again until restore or purge.

use std::collections::HashMap;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::Database;
use crate::errors::DatabaseError;
use crate::models::Repository;

const PREFIX: &str = "managed_remove_v1:";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedRemoveState {
    Queued,
    Cancelling,
    Running,
    Completed,
    Failed,
    ReconciliationRequired,
}

impl ManagedRemoveState {
    pub fn is_terminal_success(&self) -> bool {
        matches!(self, Self::Completed)
    }

    pub fn blocks_success_response(&self) -> bool {
        !self.is_terminal_success()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedRemoveOperation {
    pub version: u8,
    pub id: String,
    pub repo_id: String,
    pub operation_type: String,
    pub initiator_id: String,
    pub request_id: String,
    pub target_fingerprint: String,
    pub created_at: String,
    pub updated_at: String,
    pub state: ManagedRemoveState,
    pub outcome_detail: Option<String>,
    pub last_svn_rev: i64,
    pub last_git_sha: String,
    #[serde(default = "untouched_remote")]
    pub remote_git: String,
    #[serde(default = "untouched_remote")]
    pub remote_svn: String,
    #[serde(default)]
    pub restore_supported: bool,
    /// Version 2 is an explicit reviewed protocol; legacy v1 bytes stay unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed: Option<Box<ReviewedRemoval>>,
}

fn untouched_remote() -> String {
    "untouched".into()
}

// Pure decoding must not initialize libgit2 or execute a ref-format subprocess.
fn reviewed_ref_name(reference: &str) -> bool {
    reference.starts_with("refs/heads/")
        && reference.len() > "refs/heads/".len()
        && !reference.ends_with('.')
        && !reference.ends_with('/')
        && !reference.contains("..")
        && !reference.contains("@{")
        && !reference
            .bytes()
            .any(|b| b <= b' ' || b == 127 || b"~^:?*[\\".contains(&b))
        && reference
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

pub const REVIEWED_REMOVAL_POLICY: &str = "reviewed_managed_removal_v2";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovalChoices {
    pub delete_git: bool,
    pub delete_svn: bool,
    /// Explicit #199 disposition. Omitted false preserves old v2 plan digests.
    #[serde(default, skip_serializing_if = "is_false")]
    pub archive_pair: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ManagedRemoveOperation {
    pub fn archives_pair(&self) -> bool {
        self.reviewed
            .as_ref()
            .is_some_and(|r| r.plan.choices.archive_pair)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedGitDeletion {
    pub remote_url: String,
    pub reference: String,
    /// None is a positively observed missing ref, never an unavailable lookup.
    pub expected_sha: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedSvnDeletion {
    pub root_url: String,
    pub uuid: String,
    pub url: String,
    pub branch_path: String,
    pub base_revision: i64,
    pub expected_present: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedRemovalPlan {
    pub version: u8,
    pub policy: String,
    pub actor: String,
    pub repo_id: String,
    pub scope_uuid: String,
    pub parent_id: Option<String>,
    pub parent_scope_uuid: Option<String>,
    pub configuration_digest: String,
    pub managed_root: String,
    pub choices: RemovalChoices,
    pub git: Option<ReviewedGitDeletion>,
    pub svn: Option<ReviewedSvnDeletion>,
    pub approval_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionPhase {
    NotRequested,
    Prepared,
    IntentRecorded,
    VerifiedDeleted,
    VerifiedAlreadyAbsent,
    FailedBeforeEffect,
    ReconciliationRequired,
}

impl DeletionPhase {
    pub fn is_verified(&self) -> bool {
        matches!(
            self,
            Self::NotRequested | Self::VerifiedDeleted | Self::VerifiedAlreadyAbsent
        )
    }
}

pub(crate) fn deletion_evidence_digest(
    operation: &str,
    pin: &str,
    side: &str,
    receipt: &DeletionReceipt,
) -> Result<String, DatabaseError> {
    let bytes = serde_json::to_vec(&(
        REVIEWED_REMOVAL_POLICY,
        operation,
        pin,
        side,
        &receipt.operation_marker,
        &receipt.phase,
        receipt.confirmed_svn_revision,
    ))
    .map_err(|_| DatabaseError::Other("deletion evidence encoding failed".into()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeletionReceipt {
    pub phase: DeletionPhase,
    pub operation_marker: String,
    pub confirmed_svn_revision: Option<i64>,
    pub observed_git_sha: Option<String>,
    pub evidence_digest: Option<String>,
    /// Ordered bounded causes are retained across retry/inspection.
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedRemoval {
    pub plan: ReviewedRemovalPlan,
    pub git: DeletionReceipt,
    pub svn: DeletionReceipt,
    pub cleanup_started: bool,
    pub cleanup_completed: bool,
    #[serde(default)]
    pub cleanup_errors: Vec<String>,
}

impl ReviewedRemovalPlan {
    pub fn digest(&self) -> Result<String, DatabaseError> {
        let mut canonical = self.clone();
        canonical.approval_digest.clear();
        let bytes = serde_json::to_vec(&canonical)
            .map_err(|_| DatabaseError::Other("removal plan encoding failed".into()))?;
        if bytes.len() > 65536 {
            return Err(DatabaseError::Other(
                "removal plan exceeds retained evidence bound".into(),
            ));
        }
        let mut hash = Sha256::new();
        hash.update(b"reposync:reviewed-managed-removal:v2\0");
        hash.update(bytes);
        Ok(hex::encode(hash.finalize()))
    }

    pub fn validate(&self) -> Result<(), DatabaseError> {
        let invalid = || DatabaseError::Other("invalid reviewed removal plan".into());
        if self.version != 2
            || self.policy != REVIEWED_REMOVAL_POLICY
            || self.actor.is_empty()
            || self.actor.len() > 256
            || crate::managed_remove::validate_repo_id(&self.repo_id).is_err()
            || uuid::Uuid::parse_str(&self.scope_uuid).is_err()
            || self.parent_id.is_some() != self.parent_scope_uuid.is_some()
            || self
                .parent_scope_uuid
                .as_ref()
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_err())
            || self.configuration_digest.len() != 64
            || !self
                .configuration_digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            || !std::path::Path::new(&self.managed_root).is_absolute()
            || self.choices.delete_git != self.git.is_some()
            || self.choices.delete_svn != self.svn.is_some()
            || ((self.choices.delete_git || self.choices.delete_svn) && self.parent_id.is_none())
            || (self.choices.archive_pair
                && (self.parent_id.is_none() || self.choices.delete_git == self.choices.delete_svn))
            || self.approval_digest != self.digest()?
        {
            return Err(invalid());
        }
        if let Some(git) = &self.git {
            if !reviewed_ref_name(&git.reference)
                || git
                    .expected_sha
                    .as_ref()
                    .is_some_and(|s| s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
                || git.remote_url.is_empty()
            {
                return Err(invalid());
            }
        }
        if let Some(svn) = &self.svn {
            if svn.uuid.is_empty()
                || svn.base_revision < 0
                || svn.branch_path.is_empty()
                || crate::svn::operand::configured_branch_url(&svn.root_url, &svn.branch_path)
                    .ok()
                    .as_deref()
                    != Some(svn.url.as_str())
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalTombstone {
    pub version: u8,
    pub repo_id: String,
    pub operation_id: String,
    pub name: String,
    pub svn_url: String,
    pub svn_branch: String,
    pub git_api_url: String,
    pub git_repo: String,
    pub git_branch: String,
    pub parent_id: Option<String>,
    pub last_svn_rev: i64,
    pub last_git_sha: String,
    pub commit_map_count: i64,
    pub remote_git: String,
    pub remote_svn: String,
    pub restore_supported: bool,
    pub retention: String,
    #[serde(default)]
    pub svn_username: String,
    #[serde(default = "default_git_provider")]
    pub git_provider: String,
    #[serde(default = "default_sync_mode")]
    pub sync_mode: String,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: i64,
    #[serde(default)]
    pub lfs_threshold_mb: i64,
    #[serde(default = "default_auto_merge")]
    pub auto_merge: bool,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub allowed_paths: Option<String>,
    #[serde(default)]
    pub blocked_patterns: Option<String>,
    #[serde(default)]
    pub consecutive_errors: i64,
    #[serde(default)]
    pub teams_webhook_url: Option<String>,
    #[serde(default)]
    pub total_syncs: i64,
    #[serde(default)]
    pub total_errors: i64,
    #[serde(default = "default_sync_status")]
    pub sync_status: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    /// Per-repo scoped secret state captured before owned keys are deleted.
    #[serde(default)]
    pub scoped_secrets: HashMap<String, TombstoneScopedSecret>,
    /// Inbound Git checkpoint (`last_git_sha_<repo>`) at removal time (recovery only).
    #[serde(default)]
    pub inbound_last_git_sha: Option<String>,
    /// Scheduler poll anchor at removal time (recovery only).
    #[serde(default)]
    pub last_sync_at: Option<String>,
}

/// Scoped credential snapshot for restore (ciphertext at rest; empty revocation is explicit).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TombstoneScopedSecret {
    #[serde(default)]
    pub revoked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ciphertext: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
}

/// Remote branch/path outcomes recorded on managed removal completion.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ManagedRemoveRemoteOutcome {
    pub remote_git: String,
    pub remote_svn: String,
}

impl ManagedRemoveRemoteOutcome {
    pub fn untouched() -> Self {
        Self {
            remote_git: "untouched".into(),
            remote_svn: "untouched".into(),
        }
    }
}

fn default_git_provider() -> String {
    "gitea".into()
}

fn default_sync_mode() -> String {
    "direct".into()
}

fn default_poll_interval() -> i64 {
    60
}

fn default_auto_merge() -> bool {
    true
}

fn default_sync_status() -> String {
    "idle".into()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemovalBlocker {
    ImportRunning,
    ImportReconciliationRequired,
    SvnCommitRunning,
    SvnCommitReconciliationRequired,
    GitPushRunning,
    GitPushReconciliationRequired,
    LatePairOwnedOrUncertain,
    ChildRegistrations { count: i64 },
}

impl RemovalBlocker {
    pub fn detail(&self) -> String {
        match self {
            Self::ImportRunning => {
                "in-flight import still owns the repository; local data was not deleted".into()
            }
            Self::ImportReconciliationRequired => {
                "import has an unresolved external effect; registration and local data were kept"
                    .into()
            }
            Self::SvnCommitRunning => {
                "in-flight Git-to-SVN commit still owns the repository; local data was not deleted"
                    .into()
            }
            Self::SvnCommitReconciliationRequired => {
                "Git-to-SVN commit has an unresolved external effect; registration and local data were kept"
                    .into()
            }
            Self::GitPushRunning => {
                "in-flight SVN-to-Git push still owns the repository; local data was not deleted"
                    .into()
            }
            Self::GitPushReconciliationRequired => {
                "SVN-to-Git push has an unresolved external effect; registration and local data were kept"
                    .into()
            }
            Self::LatePairOwnedOrUncertain => "late pairing still owns or holds this scope; registration and local data were kept".into(),
            Self::ChildRegistrations { count } => format!(
                "parent removal is blocked while {count} child registration(s) exist; remove child branch pairs first — children are not removed automatically"
            ),
        }
    }

    pub fn waiting_state(&self) -> ManagedRemoveState {
        match self {
            Self::ImportReconciliationRequired
            | Self::SvnCommitReconciliationRequired
            | Self::GitPushReconciliationRequired => ManagedRemoveState::ReconciliationRequired,
            Self::LatePairOwnedOrUncertain => ManagedRemoveState::ReconciliationRequired,
            Self::ChildRegistrations { .. } => ManagedRemoveState::Failed,
            Self::ImportRunning | Self::SvnCommitRunning | Self::GitPushRunning => {
                ManagedRemoveState::Cancelling
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum RestoreAdvance {
    Restored { repo: Repository },
    AlreadyListed { repo: Repository },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemovalAdvance {
    NotFound,
    ParentBlocked {
        child_count: i64,
    },
    Waiting {
        operation: ManagedRemoveOperation,
        blocker: RemovalBlocker,
    },
    Cleanup {
        operation: ManagedRemoveOperation,
    },
    Completed {
        operation: ManagedRemoveOperation,
    },
}

fn key(kind: &str, id: &str) -> String {
    format!("{PREFIX}{kind}:{id}")
}

fn read_value(conn: &Connection, name: &str) -> Result<Option<String>, DatabaseError> {
    Ok(conn
        .query_row("SELECT value FROM kv_state WHERE key=?1", [name], |row| {
            row.get(0)
        })
        .optional()?)
}

fn write_value(conn: &Connection, name: &str, value: &str) -> Result<(), DatabaseError> {
    conn.execute(
        "INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,?3)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",
        params![name, value, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

fn parse_op(raw: &str) -> Result<ManagedRemoveOperation, DatabaseError> {
    if raw.len() > 1_048_576 {
        return Err(DatabaseError::Other(
            "managed removal exceeds evidence bound".into(),
        ));
    }
    let op: ManagedRemoveOperation = serde_json::from_str(raw)
        .map_err(|error| DatabaseError::Other(format!("invalid managed removal: {error}")))?;
    if op.operation_type != "managed_remove" {
        return Err(DatabaseError::Other(
            "unsupported managed removal document".into(),
        ));
    }
    match (op.version, op.reviewed.as_deref()) {
        (1, None) => {}
        (2, Some(progress)) => {
            progress.plan.validate()?;
            if op.id.is_empty()
                || Uuid::parse_str(&op.id).is_err()
                || op.request_id.is_empty()
                || op.request_id.len() > 256
                || op.repo_id != progress.plan.repo_id
                || op.initiator_id != progress.plan.actor
                || op.target_fingerprint != progress.plan.approval_digest
                || (progress.cleanup_completed
                    && (!progress.cleanup_started || op.state != ManagedRemoveState::Completed))
                || (progress.cleanup_started
                    && (!progress.git.phase.is_verified() || !progress.svn.phase.is_verified()))
                || (op.state == ManagedRemoveState::Completed && !progress.cleanup_completed)
                || progress.cleanup_errors.len() > 8
                || progress.cleanup_errors.iter().any(|e| e.len() > 8192)
            {
                return Err(DatabaseError::Other(
                    "contradictory reviewed removal identity or completion".into(),
                ));
            }
            for (side, requested, receipt) in [
                ("git", progress.plan.choices.delete_git, &progress.git),
                ("svn", progress.plan.choices.delete_svn, &progress.svn),
            ] {
                let valid_digest =
                    |value: &str| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit());
                if requested == matches!(receipt.phase, DeletionPhase::NotRequested)
                    || receipt.operation_marker != format!("{}:{side}", op.id)
                    || receipt.errors.len() > 8
                    || receipt.errors.iter().any(|e| e.len() > 8192)
                    || receipt
                        .evidence_digest
                        .as_deref()
                        .is_some_and(|value| !valid_digest(value))
                    || (requested
                        && receipt.phase.is_verified()
                        && receipt.evidence_digest.is_none())
                    || (requested
                        && receipt.phase.is_verified()
                        && receipt.evidence_digest.as_deref()
                            != Some(
                                deletion_evidence_digest(
                                    &op.id,
                                    &op.target_fingerprint,
                                    side,
                                    receipt,
                                )?
                                .as_str(),
                            ))
                    || (!receipt.phase.is_verified()
                        && (receipt.evidence_digest.is_some()
                            || receipt.confirmed_svn_revision.is_some()))
                    || (!requested
                        && (!receipt.errors.is_empty() || receipt.evidence_digest.is_some()))
                    || (side == "git" && receipt.confirmed_svn_revision.is_some())
                    || (side == "svn" && receipt.observed_git_sha.is_some())
                    || (side == "svn"
                        && receipt.phase == DeletionPhase::VerifiedDeleted
                        && receipt.confirmed_svn_revision.is_none())
                    || (side == "git"
                        && receipt.phase.is_verified()
                        && receipt.observed_git_sha.is_some())
                {
                    return Err(DatabaseError::Other(
                        "invalid or incomplete reviewed deletion receipt".into(),
                    ));
                }
                if op.remote_git != reviewed_remote_label(&progress.git.phase)
                    || op.remote_svn != reviewed_remote_label(&progress.svn.phase)
                {
                    return Err(DatabaseError::Other(
                        "reviewed remote summary differs from its typed receipt".into(),
                    ));
                }
                if receipt.phase == DeletionPhase::VerifiedAlreadyAbsent {
                    let absent = if side == "git" {
                        progress
                            .plan
                            .git
                            .as_ref()
                            .is_some_and(|t| t.expected_sha.is_none())
                    } else {
                        progress
                            .plan
                            .svn
                            .as_ref()
                            .is_some_and(|t| !t.expected_present)
                    };
                    if !absent {
                        return Err(DatabaseError::Other(
                            "unexpected absent-target receipt".into(),
                        ));
                    }
                }
                if side == "svn"
                    && receipt.confirmed_svn_revision.is_some_and(|r| {
                        progress
                            .plan
                            .svn
                            .as_ref()
                            .is_none_or(|t| r <= t.base_revision)
                    })
                {
                    return Err(DatabaseError::Other("invalid deletion revision".into()));
                }
            }
            if serde_json::to_string(&op)
                .map_err(|_| DatabaseError::Other("removal encoding failed".into()))?
                != raw
            {
                return Err(DatabaseError::Other(
                    "noncanonical reviewed removal document".into(),
                ));
            }
        }
        _ => {
            return Err(DatabaseError::Other(
                "unsupported or blended managed-removal version".into(),
            ))
        }
    }
    Ok(op)
}

/// Strict read-only decoder for foreign journal consumers. Serde's concrete
/// structs reject duplicate and unknown fields at every nested object level.
pub fn validated_foreign_document(raw: &str) -> Result<serde_json::Value, DatabaseError> {
    serde_json::to_value(parse_op(raw)?)
        .map_err(|_| DatabaseError::Other("managed removal encoding failed".into()))
}

pub fn completed_for_foreign_journal(
    raw: &str,
    id: &str,
    owner: &str,
) -> Result<bool, DatabaseError> {
    let op = parse_op(raw)?;
    Ok(!id.is_empty()
        && !owner.is_empty()
        && op.id == id
        && op.repo_id == owner
        && op.state == ManagedRemoveState::Completed)
}

/// Terminal #199 archives retain their registration and evidence indefinitely.
pub fn archived_pair(conn: &Connection, repo_id: &str) -> Result<bool, DatabaseError> {
    let Some(raw) = read_value(conn, &key("tombstone", repo_id))? else {
        return Ok(false);
    };
    let tombstone: RemovalTombstone = serde_json::from_str(&raw)
        .map_err(|e| DatabaseError::Other(format!("invalid removal tombstone: {e}")))?;
    Ok(tombstone.retention == "terminal_archived_pair_survivor_and_history_retained")
}

pub fn new_work_blocked(conn: &Connection, repo_id: &str) -> Result<bool, DatabaseError> {
    Ok(read_value(conn, &key("active", repo_id))?.is_some() || tombstone_present(conn, repo_id)?)
}

pub fn tombstone_present(conn: &Connection, repo_id: &str) -> Result<bool, DatabaseError> {
    Ok(read_value(conn, &key("tombstone", repo_id))?.is_some())
}

/// True when a non-terminal managed removal still owns the registration id.
pub fn removal_in_progress(conn: &Connection, repo_id: &str) -> Result<bool, DatabaseError> {
    let Some(op_id) = read_value(conn, &key("active", repo_id))? else {
        return Ok(false);
    };
    let Some(raw) = read_value(conn, &key("document", &op_id))? else {
        return Ok(true);
    };
    let op = parse_op(&raw)?;
    Ok(!op.state.is_terminal_success())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CredentialHolder {
    Revoked,
    Repo(String),
    Global,
    None,
}

fn credential_holder(conn: &Connection, repo_id: &str, key_prefix: &str) -> CredentialHolder {
    let repo_key = format!("{}_{}", key_prefix, repo_id);
    match read_value(conn, &repo_key) {
        Ok(Some(val)) if val.is_empty() => return CredentialHolder::Revoked,
        Ok(Some(_)) => return CredentialHolder::Repo(repo_id.to_string()),
        Ok(None) => {}
        Err(_) => return CredentialHolder::None,
    }
    let mut pid = load_repo(conn, repo_id)
        .ok()
        .flatten()
        .and_then(|r| r.parent_id);
    let mut visited = std::collections::HashSet::new();
    while let Some(current_pid) = pid {
        if !visited.insert(current_pid.clone()) {
            break;
        }
        let ancestor_key = format!("{}_{}", key_prefix, current_pid);
        match read_value(conn, &ancestor_key) {
            Ok(Some(val)) if val.is_empty() => return CredentialHolder::Revoked,
            Ok(Some(_)) => return CredentialHolder::Repo(current_pid),
            Ok(None) => {}
            Err(_) => return CredentialHolder::None,
        }
        pid = load_repo(conn, &current_pid)
            .ok()
            .flatten()
            .and_then(|r| r.parent_id);
    }
    match read_value(conn, key_prefix) {
        Ok(Some(val)) if !val.is_empty() => CredentialHolder::Global,
        _ => CredentialHolder::None,
    }
}

fn list_all_repo_ids(conn: &Connection) -> Result<Vec<String>, DatabaseError> {
    let mut stmt = conn.prepare("SELECT id FROM repositories ORDER BY id")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(DatabaseError::from)
}

fn repos_sharing_credential_holder(
    conn: &Connection,
    holder: &CredentialHolder,
    key_prefix: &str,
) -> Result<Vec<String>, DatabaseError> {
    let mut out = Vec::new();
    for id in list_all_repo_ids(conn)? {
        let theirs = credential_holder(conn, &id, key_prefix);
        let matches = match holder {
            CredentialHolder::Repo(owner) => {
                matches!(&theirs, CredentialHolder::Repo(h) if h == owner)
            }
            CredentialHolder::Global => theirs == CredentialHolder::Global,
            _ => false,
        };
        if matches {
            out.push(id);
        }
    }
    Ok(out)
}

fn git_remote_identity_nonempty(repo: &Repository) -> bool {
    !repo.git_api_url.trim().is_empty() && !repo.git_repo.trim().is_empty()
}

pub(crate) fn owned_secret_keys(repo_id: &str) -> [String; 2] {
    [
        format!("secret_svn_password_{repo_id}"),
        format!("secret_git_token_{repo_id}"),
    ]
}

fn load_repo(conn: &Connection, repo_id: &str) -> Result<Option<Repository>, DatabaseError> {
    conn.query_row(
        "SELECT id, name, svn_url, svn_branch, svn_username, git_provider, git_api_url, git_repo, git_branch, sync_mode, poll_interval_secs, lfs_threshold_mb, auto_merge, enabled, created_by, created_at, updated_at, last_svn_rev, last_git_sha, last_sync_at, sync_status, total_syncs, total_errors, parent_id, allowed_paths, blocked_patterns, consecutive_errors, teams_webhook_url
         FROM repositories WHERE id=?1",
        [repo_id],
        |row| {
            Ok(Repository {
                id: row.get(0)?,
                name: row.get(1)?,
                svn_url: row.get(2)?,
                svn_branch: row.get(3)?,
                svn_username: row.get(4)?,
                git_provider: row.get(5)?,
                git_api_url: row.get(6)?,
                git_repo: row.get(7)?,
                git_branch: row.get(8)?,
                sync_mode: row.get(9)?,
                poll_interval_secs: row.get(10)?,
                lfs_threshold_mb: row.get(11)?,
                auto_merge: row.get::<_, i32>(12)? != 0,
                enabled: row.get::<_, i32>(13)? != 0,
                created_by: row.get(14)?,
                parent_id: row.get(23)?,
                allowed_paths: row.get(24)?,
                blocked_patterns: row.get(25)?,
                consecutive_errors: row.get(26)?,
                teams_webhook_url: row.get(27)?,
                created_at: row.get(15)?,
                updated_at: row.get(16)?,
                last_svn_rev: row.get(17)?,
                last_git_sha: row.get(18)?,
                last_sync_at: row.get(19)?,
                sync_status: row.get(20)?,
                total_syncs: row.get(21)?,
                total_errors: row.get(22)?,
            })
        },
    )
    .optional()
    .map_err(DatabaseError::from)
}

fn child_count(conn: &Connection, repo_id: &str) -> Result<i64, DatabaseError> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM repositories WHERE parent_id=?1",
        [repo_id],
        |row| row.get(0),
    )?;
    Ok(count)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalChildRef {
    pub id: String,
    pub name: String,
    pub git_branch: String,
    pub svn_branch: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalParentRef {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedGitRegistrationRef {
    pub id: String,
    pub name: String,
    pub git_branch: String,
    pub svn_branch: String,
    pub relationship: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialKeyPreview {
    pub key: String,
    pub action: String,
    pub retained_for_repo_ids: Vec<String>,
    pub inheriting_repo_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalDependencyPreview {
    pub repo_id: String,
    pub repo_name: String,
    pub parent: Option<RemovalParentRef>,
    pub children: Vec<RemovalChildRef>,
    pub parent_removal_blocked: bool,
    pub block_reason: Option<String>,
    pub credentials: Vec<CredentialKeyPreview>,
    pub managed_local_path: String,
    pub sibling_local_paths_preserved: Vec<String>,
    pub shared_git_registrations: Vec<SharedGitRegistrationRef>,
}

fn list_children(conn: &Connection, repo_id: &str) -> Result<Vec<RemovalChildRef>, DatabaseError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, git_branch, svn_branch, enabled FROM repositories WHERE parent_id=?1 ORDER BY name",
    )?;
    let rows = stmt.query_map([repo_id], |row| {
        Ok(RemovalChildRef {
            id: row.get(0)?,
            name: row.get(1)?,
            git_branch: row.get(2)?,
            svn_branch: row.get(3)?,
            enabled: row.get::<_, i32>(4)? != 0,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(DatabaseError::from)
}

fn shared_git_registrations(
    conn: &Connection,
    repo: &Repository,
) -> Result<Vec<SharedGitRegistrationRef>, DatabaseError> {
    if !git_remote_identity_nonempty(repo) {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id, name, git_branch, svn_branch, parent_id FROM repositories
         WHERE git_api_url=?1 AND git_repo=?2 AND id!=?3
         ORDER BY name",
    )?;
    let rows = stmt.query_map(params![repo.git_api_url, repo.git_repo, repo.id], |row| {
        let id: String = row.get(0)?;
        let parent_id: Option<String> = row.get(4)?;
        let relationship = if parent_id.as_deref() == Some(repo.id.as_str()) {
            "child_branch_pair"
        } else if repo.parent_id.as_deref() == Some(id.as_str()) {
            "parent_registration"
        } else if parent_id == repo.parent_id && parent_id.is_some() {
            "sibling_branch_pair"
        } else {
            "shared_remote_registration"
        };
        Ok(SharedGitRegistrationRef {
            id,
            name: row.get(1)?,
            git_branch: row.get(2)?,
            svn_branch: row.get(3)?,
            relationship: relationship.to_string(),
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(DatabaseError::from)
}

fn credential_key_nonempty(conn: &Connection, key: &str) -> Result<bool, DatabaseError> {
    Ok(read_value(conn, key)?
        .map(|v| !v.is_empty())
        .unwrap_or(false))
}

fn scoped_secret_present(conn: &Connection, key: &str) -> Result<bool, DatabaseError> {
    if read_value(conn, key)?.is_some() {
        return Ok(true);
    }
    Ok(read_encrypted_secret_tx(conn, key)?.is_some())
}

fn read_encrypted_secret_tx(
    conn: &Connection,
    key: &str,
) -> Result<Option<(String, String)>, DatabaseError> {
    conn.query_row(
        "SELECT ciphertext, nonce FROM encrypted_secrets WHERE key = ?1",
        [key],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(DatabaseError::from)
}

fn classify_chain_dependent_repo(
    conn: &Connection,
    repo_id: &str,
    key_prefix: &str,
) -> Result<&'static str, DatabaseError> {
    let repo_key = format!("{}_{}", key_prefix, repo_id);
    if scoped_secret_present(conn, &repo_key)? {
        Ok("own")
    } else {
        Ok("inherits")
    }
}

fn capture_one_scoped_secret(
    conn: &Connection,
    key: &str,
    enc_key: &[u8; 32],
) -> Result<Option<TombstoneScopedSecret>, DatabaseError> {
    match read_value(conn, key)? {
        Some(val) if val.is_empty() => Ok(Some(TombstoneScopedSecret {
            revoked: true,
            ciphertext: None,
            nonce: None,
        })),
        Some(val) => {
            let (ct, nonce) =
                crate::crypto::encrypt_credential(&val, enc_key).map_err(|error| {
                    DatabaseError::Other(format!("secret encryption failed: {error}"))
                })?;
            Ok(Some(TombstoneScopedSecret {
                revoked: false,
                ciphertext: Some(ct),
                nonce: Some(nonce),
            }))
        }
        None => {
            if let Some((ct, nonce)) = read_encrypted_secret_tx(conn, key)? {
                return Ok(Some(TombstoneScopedSecret {
                    revoked: false,
                    ciphertext: Some(ct),
                    nonce: Some(nonce),
                }));
            }
            Ok(None)
        }
    }
}

fn capture_owned_scoped_secrets(
    conn: &Connection,
    repo_id: &str,
    enc_key: &[u8; 32],
) -> Result<HashMap<String, TombstoneScopedSecret>, DatabaseError> {
    let mut out = HashMap::new();
    for key in owned_secret_keys(repo_id) {
        if let Some(snap) = capture_one_scoped_secret(conn, &key, enc_key)? {
            out.insert(key, snap);
        }
    }
    Ok(out)
}

fn restore_scoped_secrets_from_tombstone(
    conn: &Connection,
    enc_key: &[u8; 32],
    repo_id: &str,
    tombstone: &RemovalTombstone,
) -> Result<(), DatabaseError> {
    for key in owned_secret_keys(repo_id) {
        let Some(snap) = tombstone.scoped_secrets.get(&key) else {
            continue;
        };
        if snap.revoked {
            write_value(conn, &key, "")?;
            conn.execute("DELETE FROM encrypted_secrets WHERE key=?1", [&key])?;
            continue;
        }
        if let (Some(ct), Some(nonce)) = (&snap.ciphertext, &snap.nonce) {
            let plaintext =
                crate::crypto::decrypt_credential(ct, nonce, enc_key).map_err(|error| {
                    DatabaseError::Other(format!("secret decryption failed: {error}"))
                })?;
            write_value(conn, &key, &plaintext)?;
            conn.execute("DELETE FROM encrypted_secrets WHERE key=?1", [&key])?;
        }
    }
    Ok(())
}

fn completed_removal_outcome_detail(
    remote: &ManagedRemoveRemoteOutcome,
    restore_supported: bool,
) -> String {
    let mut parts = vec!["removed from active listings; owned local data cleaned".to_string()];
    if remote.remote_git == "untouched" && remote.remote_svn == "untouched" {
        parts.push("remote Git and SVN history were not modified".into());
    } else {
        parts.push(format!(
            "remote Git branch outcome: {}; remote SVN path outcome: {}",
            remote.remote_git, remote.remote_svn
        ));
    }
    if restore_supported {
        parts.push("registration can be restored while recovery metadata remains".into());
    }
    parts.join("; ")
}

fn build_credential_preview(
    conn: &Connection,
    repo: &Repository,
) -> Result<Vec<CredentialKeyPreview>, DatabaseError> {
    let mut out = Vec::new();
    let svn_key = format!("secret_svn_password_{}", repo.id);
    let git_key = format!("secret_git_token_{}", repo.id);
    if credential_key_nonempty(conn, &svn_key)? {
        let mut retained = Vec::new();
        if let Some(parent_id) = repo.parent_id.as_deref() {
            let parent_key = format!("secret_svn_password_{parent_id}");
            if credential_key_nonempty(conn, &parent_key)? {
                retained.push(parent_id.to_string());
            }
        }
        for child in list_children(conn, &repo.id)? {
            let child_key = format!("secret_svn_password_{}", child.id);
            if credential_key_nonempty(conn, &child_key)? {
                retained.push(child.id);
            }
        }
        let mut inheriting = Vec::new();
        for id in repos_sharing_credential_holder(
            conn,
            &CredentialHolder::Repo(repo.id.clone()),
            "secret_svn_password",
        )? {
            if id == repo.id {
                continue;
            }
            match classify_chain_dependent_repo(conn, &id, "secret_svn_password")? {
                "own" if !retained.contains(&id) => retained.push(id),
                "inherits" if !inheriting.contains(&id) => inheriting.push(id),
                _ => {}
            }
        }
        out.push(CredentialKeyPreview {
            key: svn_key,
            action: "delete_if_present".into(),
            retained_for_repo_ids: retained,
            inheriting_repo_ids: inheriting,
        });
    }
    if credential_key_nonempty(conn, &git_key)? {
        let mut retained = Vec::new();
        if let Some(parent_id) = repo.parent_id.as_deref() {
            let parent_key = format!("secret_git_token_{parent_id}");
            if credential_key_nonempty(conn, &parent_key)? {
                retained.push(parent_id.to_string());
            }
        }
        for child in list_children(conn, &repo.id)? {
            let child_key = format!("secret_git_token_{}", child.id);
            if credential_key_nonempty(conn, &child_key)? {
                retained.push(child.id);
            }
        }
        let mut inheriting = Vec::new();
        for id in repos_sharing_credential_holder(
            conn,
            &CredentialHolder::Repo(repo.id.clone()),
            "secret_git_token",
        )? {
            if id == repo.id {
                continue;
            }
            match classify_chain_dependent_repo(conn, &id, "secret_git_token")? {
                "own" if !retained.contains(&id) => retained.push(id),
                "inherits" if !inheriting.contains(&id) => inheriting.push(id),
                _ => {}
            }
        }
        out.push(CredentialKeyPreview {
            key: git_key,
            action: "delete_if_present".into(),
            retained_for_repo_ids: retained,
            inheriting_repo_ids: inheriting,
        });
    }
    for global in ["secret_svn_password", "secret_git_token"] {
        if credential_key_nonempty(conn, global)? {
            let retained =
                repos_sharing_credential_holder(conn, &CredentialHolder::Global, global)?;
            out.push(CredentialKeyPreview {
                key: global.to_string(),
                action: "never_deleted_by_managed_remove".into(),
                retained_for_repo_ids: retained,
                inheriting_repo_ids: Vec::new(),
            });
        }
    }
    Ok(out)
}

fn sibling_local_paths(conn: &Connection, repo: &Repository) -> Result<Vec<String>, DatabaseError> {
    let mut paths = Vec::new();
    if let Some(parent_id) = repo.parent_id.as_deref() {
        paths.push(format!("repos/{parent_id}"));
        for child in list_children(conn, parent_id)? {
            if child.id != repo.id {
                paths.push(format!("repos/{}", child.id));
            }
        }
    } else {
        for child in list_children(conn, &repo.id)? {
            paths.push(format!("repos/{}", child.id));
        }
    }
    Ok(paths)
}

pub fn build_removal_dependency_preview(
    conn: &Connection,
    repo_id: &str,
) -> Result<Option<RemovalDependencyPreview>, DatabaseError> {
    let Some(repo) = load_repo(conn, repo_id)? else {
        return Ok(None);
    };
    let children = list_children(conn, repo_id)?;
    let blocked = !children.is_empty();
    let block_reason = if blocked {
        Some(
            RemovalBlocker::ChildRegistrations {
                count: children.len() as i64,
            }
            .detail(),
        )
    } else {
        None
    };
    let parent = if let Some(parent_id) = repo.parent_id.clone() {
        load_repo(conn, &parent_id)?.map(|p| RemovalParentRef {
            id: p.id,
            name: p.name,
        })
    } else {
        None
    };
    Ok(Some(RemovalDependencyPreview {
        repo_id: repo.id.clone(),
        repo_name: repo.name.clone(),
        parent,
        children,
        parent_removal_blocked: blocked,
        block_reason,
        credentials: build_credential_preview(conn, &repo)?,
        managed_local_path: format!("repos/{}", repo.id),
        sibling_local_paths_preserved: sibling_local_paths(conn, &repo)?,
        shared_git_registrations: shared_git_registrations(conn, &repo)?,
    }))
}

fn fingerprint(repo: &Repository) -> String {
    let source = serde_json::json!({
        "repo_id": repo.id,
        "svn_url": repo.svn_url,
        "svn_branch": repo.svn_branch,
        "git_api_url": repo.git_api_url,
        "git_repo": repo.git_repo,
        "git_branch": repo.git_branch,
        "managed_rel": format!("repos/{}", repo.id),
    })
    .to_string();
    hex::encode(Sha256::digest(source.as_bytes()))
}

/// Stable configuration/credential generations, excluding operational counters
/// and the disable timestamp written by this removal itself. No secret values
/// are retained in the plan or returned to a client.
pub(crate) fn reviewed_configuration_digest(
    conn: &Connection,
    repo_id: &str,
) -> Result<String, DatabaseError> {
    let mut lineage = Vec::new();
    let mut credentials = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut next = Some(repo_id.to_string());
    while let Some(id) = next {
        if !seen.insert(id.clone()) {
            return Err(DatabaseError::Other("repository ancestry is cyclic".into()));
        }
        let repo = load_repo(conn, &id)?
            .ok_or_else(|| DatabaseError::Other("repository ancestry is missing".into()))?;
        let scope = super::repo_scope_identity::repository_scope_uuid(conn, &id)?;
        lineage.push(serde_json::json!({"id":id,"scope_uuid":scope,"parent_id":repo.parent_id,"svn_url":repo.svn_url,"svn_branch":repo.svn_branch,"svn_username":repo.svn_username,"git_provider":repo.git_provider,"git_api_url":repo.git_api_url,"git_repo":repo.git_repo,"git_branch":repo.git_branch,"sync_mode":repo.sync_mode,"allowed_paths":repo.allowed_paths,"blocked_patterns":repo.blocked_patterns}));
        for prefix in ["secret_git_token", "secret_svn_password"] {
            let key = format!("{prefix}_{id}");
            let kv: Option<(String, bool)> = conn
                .query_row(
                    "SELECT updated_at,value='' FROM kv_state WHERE key=?1",
                    [&key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let encrypted: Option<(String, String)> = conn
                .query_row(
                    "SELECT updated_at,nonce FROM encrypted_secrets WHERE key=?1",
                    [&key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            credentials.push((key, kv, encrypted));
        }
        next = repo.parent_id;
    }
    for key in ["secret_git_token", "secret_svn_password"] {
        let kv: Option<(String, bool)> = conn
            .query_row(
                "SELECT updated_at,value='' FROM kv_state WHERE key=?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let encrypted: Option<(String, String)> = conn
            .query_row(
                "SELECT updated_at,nonce FROM encrypted_secrets WHERE key=?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        credentials.push((key.to_string(), kv, encrypted));
    }
    // A new registration sharing a target is also drift, even if the selected
    // row and its ancestors did not change. Operational counters are excluded.
    let ids = {
        let mut statement = conn.prepare("SELECT id FROM repositories ORDER BY id")?;
        let values = statement
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        values
    };
    let mut registrations = Vec::new();
    for id in ids {
        let repo = load_repo(conn, &id)?.ok_or_else(|| {
            DatabaseError::Other("registration disappeared during dependency capture".into())
        })?;
        registrations.push((
            id.clone(),
            super::repo_scope_identity::repository_scope_uuid(conn, &id)?,
            repo.parent_id,
            repo.svn_url,
            repo.svn_branch,
            repo.git_api_url,
            repo.git_repo,
            repo.git_branch,
        ));
    }
    let bytes = serde_json::to_vec(&(REVIEWED_REMOVAL_POLICY, lineage, credentials, registrations))
        .map_err(|_| DatabaseError::Other("removal configuration encoding failed".into()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

fn reviewed_remote_label(phase: &DeletionPhase) -> &'static str {
    match phase {
        DeletionPhase::NotRequested => "untouched",
        DeletionPhase::Prepared => "pending",
        DeletionPhase::IntentRecorded | DeletionPhase::ReconciliationRequired => {
            "reconciliation_required"
        }
        DeletionPhase::VerifiedDeleted => "deleted",
        DeletionPhase::VerifiedAlreadyAbsent => "already_absent",
        DeletionPhase::FailedBeforeEffect => "failed",
    }
}

fn check_reviewed_registration(
    conn: &Connection,
    op: &ManagedRemoveOperation,
) -> Result<(), DatabaseError> {
    let p = op
        .reviewed
        .as_deref()
        .ok_or_else(|| DatabaseError::Other("reviewed removal payload missing".into()))?;
    if super::repo_scope_identity::repository_scope_uuid(conn, &op.repo_id)? != p.plan.scope_uuid
        || reviewed_configuration_digest(conn, &op.repo_id)? != p.plan.configuration_digest
    {
        return Err(DatabaseError::Other("removal registration, incarnation or credential generation changed; new effects remain held".into()));
    }
    Ok(())
}

impl Database {
    pub fn reviewed_removal_configuration(&self, repo_id: &str) -> Result<String, DatabaseError> {
        reviewed_configuration_digest(&self.conn(), repo_id)
    }

    pub(crate) fn claim_reviewed_removal(
        &self,
        plan: ReviewedRemovalPlan,
        request_id: &str,
    ) -> Result<ManagedRemoveOperation, DatabaseError> {
        plan.validate()?;
        if request_id.is_empty() || request_id.len() > 256 {
            return Err(DatabaseError::Other(
                "invalid removal request identity".into(),
            ));
        }
        self.immediate_transaction(|tx| {
            crate::writer_fence::require_current(tx)?;
            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(
                tx,
                &plan.repo_id,
            )?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
                tx,
                &plan.repo_id,
            )?;
            super::late_pair_publish_operations::require_no_reconciliation_hold(tx, &plan.repo_id)
                .map_err(DatabaseError::Other)?;
            if let Some(op) = read_op(tx, &plan.repo_id)? {
                if op.version == 2
                    && op.initiator_id == plan.actor
                    && op.request_id == request_id
                    && op.target_fingerprint == plan.approval_digest
                {
                    return Ok(op);
                }
                if !op.state.is_terminal_success() {
                    return Err(DatabaseError::Other(
                        "another removal owns the repository; inspect its operation".into(),
                    ));
                }
                if load_repo(tx, &plan.repo_id)?.is_none() {
                    return Err(DatabaseError::Other(
                        "repository is already removed; retained receipt remains available".into(),
                    ));
                }
                if tombstone_present(tx, &plan.repo_id)? {
                    return Err(DatabaseError::Other(
                        "archived pair is terminal; no new removal or reattachment is permitted"
                            .into(),
                    ));
                }
                retire_managed_remove_completion_pointer(tx, &plan.repo_id)?;
            }
            let repo = load_repo(tx, &plan.repo_id)?
                .ok_or_else(|| DatabaseError::Other("repository not found".into()))?;
            if child_count(tx, &repo.id)? > 0 {
                return Err(DatabaseError::Other(
                    "parent removal requires child registrations to be handled first".into(),
                ));
            }
            let scope = super::repo_scope_identity::repository_scope_uuid(tx, &repo.id)?;
            if scope != plan.scope_uuid
                || reviewed_configuration_digest(tx, &repo.id)? != plan.configuration_digest
            {
                return Err(DatabaseError::Other(
                    "stale removal review; review the current target again".into(),
                ));
            }
            if plan.choices.archive_pair {
                if crate::busy::is_busy(&repo.id) || writer_blocker(tx, &repo.id)?.is_some() {
                    return Err(DatabaseError::Other(
                        "pair is busy or held; archive refused without changing registration"
                            .into(),
                    ));
                }
                super::ordinary_writer_windows::require_quiet_for_refresh(tx, &repo.id, &scope)?;
            }
            let mut op = fresh_op(&repo, &plan.actor, request_id);
            op.version = 2;
            op.target_fingerprint = plan.approval_digest.clone();
            let receipt = |side: &str, requested: bool| DeletionReceipt {
                phase: if requested {
                    DeletionPhase::Prepared
                } else {
                    DeletionPhase::NotRequested
                },
                operation_marker: format!("{}:{side}", op.id),
                confirmed_svn_revision: None,
                observed_git_sha: None,
                evidence_digest: None,
                errors: Vec::new(),
            };
            let git = receipt("git", plan.choices.delete_git);
            let svn = receipt("svn", plan.choices.delete_svn);
            op.remote_git = reviewed_remote_label(&git.phase).into();
            op.remote_svn = reviewed_remote_label(&svn.phase).into();
            op.reviewed = Some(Box::new(ReviewedRemoval {
                plan,
                git,
                svn,
                cleanup_started: false,
                cleanup_completed: false,
                cleanup_errors: Vec::new(),
            }));
            tx.execute(
                "UPDATE repositories SET enabled=0,updated_at=?1 WHERE id=?2",
                params![Utc::now().to_rfc3339(), repo.id],
            )?;
            if let Some(blocker) = writer_blocker(tx, &repo.id)? {
                op.state = blocker.waiting_state();
                op.outcome_detail = Some(blocker.detail());
            } else {
                super::ordinary_writer_windows::require_quiet_for_refresh(tx, &repo.id, &scope)?;
                op.state = ManagedRemoveState::Running;
            }
            store_op(tx, &op)?;
            audit(
                tx,
                &repo.id,
                "reviewed_managed_remove_accepted",
                "explicit reviewed removal recorded; no effect or cleanup acknowledged",
                true,
            )?;
            Ok(op)
        })
    }

    pub(crate) fn transition_reviewed_removal(
        &self,
        expected: &ManagedRemoveOperation,
        mut next: ManagedRemoveOperation,
    ) -> Result<ManagedRemoveOperation, DatabaseError> {
        self.transition_reviewed_removal_inner(expected, &mut next, false)
    }

    pub(crate) fn record_reviewed_deletion(
        &self,
        expected: &ManagedRemoveOperation,
        proof: crate::managed_remove::reviewed::VerifiedDeletion,
    ) -> Result<ManagedRemoveOperation, DatabaseError> {
        let (operation, pin, side, receipt) = proof.into_parts();
        if operation != expected.id || pin != expected.target_fingerprint {
            return Err(DatabaseError::Other(
                "native deletion proof belongs to another operation".into(),
            ));
        }
        let mut next = expected.clone();
        let progress = next
            .reviewed
            .as_mut()
            .ok_or_else(|| DatabaseError::Other("reviewed removal missing".into()))?;
        match side {
            "git" => {
                progress.git = receipt;
                next.remote_git = reviewed_remote_label(&progress.git.phase).into();
            }
            "svn" => {
                progress.svn = receipt;
                next.remote_svn = reviewed_remote_label(&progress.svn.phase).into();
            }
            _ => return Err(DatabaseError::Other("unknown native deletion side".into())),
        }
        self.transition_reviewed_removal_inner(expected, &mut next, true)
    }

    fn transition_reviewed_removal_inner(
        &self,
        expected: &ManagedRemoveOperation,
        next: &mut ManagedRemoveOperation,
        native_proof: bool,
    ) -> Result<ManagedRemoveOperation, DatabaseError> {
        if expected.version != 2
            || next.version != 2
            || expected.id != next.id
            || expected.repo_id != next.repo_id
            || expected.initiator_id != next.initiator_id
            || expected.request_id != next.request_id
            || expected.target_fingerprint != next.target_fingerprint
            || expected.created_at != next.created_at
            || expected.reviewed.as_ref().map(|p| &p.plan)
                != next.reviewed.as_ref().map(|p| &p.plan)
        {
            return Err(DatabaseError::Other(
                "reviewed removal immutable identity changed".into(),
            ));
        }
        for (before, after) in [
            (
                expected.reviewed.as_ref().map(|p| &p.git),
                next.reviewed.as_ref().map(|p| &p.git),
            ),
            (
                expected.reviewed.as_ref().map(|p| &p.svn),
                next.reviewed.as_ref().map(|p| &p.svn),
            ),
        ] {
            let (before, after) = before
                .zip(after)
                .ok_or_else(|| DatabaseError::Other("missing reviewed removal receipt".into()))?;
            if before.operation_marker != after.operation_marker
                || !after.errors.starts_with(&before.errors)
                || (before.phase.is_verified() && before != after)
                || (before.phase == DeletionPhase::ReconciliationRequired && before != after)
                || (before.phase == DeletionPhase::IntentRecorded
                    && !matches!(
                        after.phase,
                        DeletionPhase::IntentRecorded
                            | DeletionPhase::ReconciliationRequired
                            | DeletionPhase::VerifiedDeleted
                    ))
                || (!native_proof && !before.phase.is_verified() && after.phase.is_verified())
            {
                return Err(DatabaseError::Other(
                    "retained deletion receipt was changed, lost or lacks native proof".into(),
                ));
            }
        }
        if expected
            .reviewed
            .as_ref()
            .map(|p| (p.cleanup_started, p.cleanup_completed))
            != next
                .reviewed
                .as_ref()
                .map(|p| (p.cleanup_started, p.cleanup_completed))
        {
            return Err(DatabaseError::Other(
                "cleanup requires its separate native admission".into(),
            ));
        }
        if !next
            .reviewed
            .as_ref()
            .unwrap()
            .cleanup_errors
            .starts_with(&expected.reviewed.as_ref().unwrap().cleanup_errors)
        {
            return Err(DatabaseError::Other(
                "retained cleanup errors were lost or reordered".into(),
            ));
        }
        next.updated_at = Utc::now().to_rfc3339();
        self.immediate_transaction(|tx| {
            crate::writer_fence::require_current(tx)?;
            let current = require_active(tx, &expected.repo_id, &expected.id)?;
            if current != *expected {
                return Err(DatabaseError::Other(
                    "removal operation changed during work".into(),
                ));
            }
            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(
                tx,
                &expected.repo_id,
            )?;
            if !matches!(
                next.state,
                ManagedRemoveState::Failed | ManagedRemoveState::ReconciliationRequired
            ) {
                check_reviewed_registration(tx, next)?;
            }
            store_op(tx, next)?;
            Ok(next.clone())
        })
    }

    pub(crate) fn admit_reviewed_removal_work(
        &self,
        expected: &ManagedRemoveOperation,
        cleanup: bool,
    ) -> Result<ManagedRemoveOperation, DatabaseError> {
        self.immediate_transaction(|tx| {
            crate::writer_fence::require_current(tx)?;
            let mut current = require_active(tx, &expected.repo_id, &expected.id)?;
            if current != *expected {
                return Err(DatabaseError::Other(
                    "removal operation changed before admission".into(),
                ));
            }
            check_reviewed_registration(tx, &current)?;
            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(
                tx,
                &current.repo_id,
            )?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
                tx,
                &current.repo_id,
            )?;
            super::late_pair_publish_operations::require_no_reconciliation_hold(
                tx,
                &current.repo_id,
            )
            .map_err(DatabaseError::Other)?;
            if let Some(blocker) = writer_blocker(tx, &current.repo_id)? {
                current.state = blocker.waiting_state();
                current.outcome_detail = Some(blocker.detail());
                current.updated_at = Utc::now().to_rfc3339();
                store_op(tx, &current)?;
                return Ok(current);
            }
            let p = current
                .reviewed
                .as_mut()
                .ok_or_else(|| DatabaseError::Other("reviewed removal missing".into()))?;
            super::ordinary_writer_windows::require_quiet_for_refresh(
                tx,
                &current.repo_id,
                &p.plan.scope_uuid,
            )?;
            if child_count(tx, &current.repo_id)? > 0 {
                return Err(DatabaseError::Other(
                    "child registrations block removal".into(),
                ));
            }
            if cleanup {
                if !p.git.phase.is_verified() || !p.svn.phase.is_verified() {
                    return Err(DatabaseError::Other(
                        "remote effects are not verified; cleanup remains held".into(),
                    ));
                }
                p.cleanup_started = true;
            }
            current.state = ManagedRemoveState::Running;
            current.updated_at = Utc::now().to_rfc3339();
            store_op(tx, &current)?;
            Ok(current)
        })
    }
}

fn read_op(
    conn: &Connection,
    repo_id: &str,
) -> Result<Option<ManagedRemoveOperation>, DatabaseError> {
    let active = read_value(conn, &key("active", repo_id))?;
    let Some(op_id) = active
        .clone()
        .or(read_value(conn, &key("latest", repo_id))?)
    else {
        return Ok(None);
    };
    let raw = read_value(conn, &key("document", &op_id))?
        .ok_or_else(|| DatabaseError::Other("managed removal pointer has no document".into()))?;
    let op = parse_op(&raw)?;
    if op.repo_id != repo_id
        || op.id != op_id
        || (active.is_some() && op.state.is_terminal_success())
    {
        return Err(DatabaseError::Other(
            "managed removal pointer identity or state is contradictory".into(),
        ));
    }
    Ok(Some(op))
}

/// Drop the idempotency pointer for a completed removal while keeping the document.
fn retire_managed_remove_completion_pointer(
    conn: &Connection,
    repo_id: &str,
) -> Result<(), DatabaseError> {
    conn.execute(
        "DELETE FROM kv_state WHERE key=?1",
        [key("latest", repo_id)],
    )?;
    conn.execute(
        "DELETE FROM kv_state WHERE key=?1",
        [key("active", repo_id)],
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TombstoneBaselineRestore {
    /// Tombstone cursors are proven and scoped SVN state is absent or matches.
    Verified,
    /// Tombstone columns disagree with a surviving scoped SVN cursor; do not overwrite kv.
    SplitScopedSvnCursor,
    /// Tombstone cursors are not proven; restore registration without adopting sync proof.
    Pending,
}

fn tombstone_has_sync_cursor(tombstone: &RemovalTombstone) -> bool {
    tombstone.last_svn_rev > 0 && !tombstone.last_git_sha.is_empty()
}

fn scoped_svn_rev(tx: &Connection, repo_id: &str) -> Result<Option<i64>, DatabaseError> {
    Ok(read_value(tx, &format!("last_svn_rev_{repo_id}"))?
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|rev| *rev > 0))
}

fn tombstone_baseline_proven(
    tx: &Connection,
    repo_id: &str,
    svn_rev: i64,
    git_sha: &str,
) -> Result<bool, DatabaseError> {
    let commit_map: i64 = tx.query_row(
        "SELECT COUNT(*) FROM commit_map WHERE repo_id=?1 AND svn_rev=?2 AND git_sha=?3",
        params![repo_id, svn_rev, git_sha],
        |row| row.get(0),
    )?;
    if commit_map > 0 {
        return Ok(true);
    }
    let sync_records: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sync_records WHERE repo_id=?1 AND svn_rev=?2 AND git_sha=?3 AND status='applied'",
        params![repo_id, svn_rev, git_sha],
        |row| row.get(0),
    )?;
    if sync_records > 0 {
        return Ok(true);
    }
    if let Some(latest_id) = read_value(tx, &format!("import_operation_v1:latest:{repo_id}"))? {
        if let Some(raw) = read_value(tx, &format!("import_operation_v1:document:{latest_id}"))? {
            let op: crate::db::import_operations::ImportOperation = serde_json::from_str(&raw)
                .map_err(|error| {
                    DatabaseError::Other(format!("invalid import operation document: {error}"))
                })?;
            if op.repo_id == repo_id
                && op.state == crate::db::import_operations::ImportOperationState::Completed
                && op.last_confirmed_svn_rev == Some(svn_rev)
                && op.last_confirmed_git_sha.as_deref() == Some(git_sha)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn classify_tombstone_baseline_restore(
    tx: &Connection,
    repo_id: &str,
    tombstone: &RemovalTombstone,
) -> Result<TombstoneBaselineRestore, DatabaseError> {
    if !tombstone_has_sync_cursor(tombstone) {
        return Ok(TombstoneBaselineRestore::Pending);
    }
    let scoped = scoped_svn_rev(tx, repo_id)?;
    if scoped.is_some_and(|rev| rev != tombstone.last_svn_rev) {
        return Ok(TombstoneBaselineRestore::SplitScopedSvnCursor);
    }
    if tombstone_baseline_proven(tx, repo_id, tombstone.last_svn_rev, &tombstone.last_git_sha)? {
        Ok(TombstoneBaselineRestore::Verified)
    } else {
        Ok(TombstoneBaselineRestore::Pending)
    }
}

pub fn remote_branch_delete_already_applied(status: &str) -> bool {
    status == "deleted"
}

fn merge_remote_branch_outcome(existing: &str, incoming: &str) -> String {
    if remote_branch_delete_already_applied(existing)
        || (existing == "failed" && (incoming.is_empty() || incoming == "untouched"))
    {
        existing.to_string()
    } else {
        incoming.to_string()
    }
}

fn store_op(conn: &Connection, op: &ManagedRemoveOperation) -> Result<(), DatabaseError> {
    let encoded = serde_json::to_string(op).map_err(|error| {
        DatabaseError::Other(format!("managed removal serialization failed: {error}"))
    })?;
    parse_op(&encoded)?;
    write_value(conn, &key("document", &op.id), &encoded)?;
    write_value(conn, &key("latest", &op.repo_id), &op.id)?;
    if op.state.is_terminal_success() {
        conn.execute(
            "DELETE FROM kv_state WHERE key=?1 AND value=?2",
            params![key("active", &op.repo_id), op.id],
        )?;
    } else {
        write_value(conn, &key("active", &op.repo_id), &op.id)?;
    }
    Ok(())
}

fn audit(
    conn: &Connection,
    repo_id: &str,
    action: &str,
    details: &str,
    success: bool,
) -> Result<(), DatabaseError> {
    conn.execute(
        "INSERT INTO audit_log (action, direction, svn_rev, git_sha, author, details, created_at, success, repo_id)
         VALUES (?1, NULL, NULL, NULL, 'managed_remove', ?2, ?3, ?4, ?5)",
        params![
            action,
            details,
            Utc::now().to_rfc3339(),
            success as i32,
            repo_id
        ],
    )?;
    Ok(())
}

fn active_import_id(conn: &Connection, repo_id: &str) -> Result<Option<String>, DatabaseError> {
    read_value(conn, &format!("import_operation_v1:active:{repo_id}"))
}

pub(super) fn require_import_released(
    conn: &Connection,
    repo_id: &str,
) -> Result<(), DatabaseError> {
    if active_import_id(conn, repo_id)?.is_some() {
        return Err(DatabaseError::ImportBlocksDisable);
    }
    Ok(())
}

fn import_blocker(
    conn: &Connection,
    repo_id: &str,
) -> Result<Option<RemovalBlocker>, DatabaseError> {
    let Some(op_id) = active_import_id(conn, repo_id)? else {
        return Ok(None);
    };
    let Some(raw) = read_value(conn, &format!("import_operation_v1:document:{op_id}"))? else {
        return Ok(Some(RemovalBlocker::ImportRunning));
    };
    let state = serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|value| value.get("state")?.as_str().map(str::to_owned));
    Ok(match state.as_deref() {
        Some("completed" | "cancelled" | "failed") => None,
        Some("reconciliation_required") => Some(RemovalBlocker::ImportReconciliationRequired),
        _ => Some(RemovalBlocker::ImportRunning),
    })
}

fn svn_commit_blocker(
    conn: &Connection,
    repo_id: &str,
) -> Result<Option<RemovalBlocker>, DatabaseError> {
    let Some(op_id) = read_value(conn, &format!("git_to_svn_commit_v1:active:{repo_id}"))? else {
        return Ok(None);
    };
    let Some(raw) = read_value(conn, &format!("git_to_svn_commit_v1:document:{op_id}"))? else {
        return Ok(Some(RemovalBlocker::SvnCommitRunning));
    };
    let value: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    let state = value.get("state").and_then(|s| s.as_str());
    Ok(match state {
        Some("completed" | "failed") => None,
        Some("reconciliation_required") => Some(RemovalBlocker::SvnCommitReconciliationRequired),
        _ => Some(RemovalBlocker::SvnCommitRunning),
    })
}

fn git_push_blocker(
    conn: &Connection,
    repo_id: &str,
) -> Result<Option<RemovalBlocker>, DatabaseError> {
    let Some(op_id) = read_value(conn, &format!("svn_to_git_push_v1:active:{repo_id}"))? else {
        return Ok(None);
    };
    let Some(raw) = read_value(conn, &format!("svn_to_git_push_v1:document:{op_id}"))? else {
        return Ok(Some(RemovalBlocker::GitPushRunning));
    };
    let value: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
    let state = value.get("state").and_then(|s| s.as_str());
    Ok(match state {
        Some("completed" | "failed") => None,
        Some("reconciliation_required") => Some(RemovalBlocker::GitPushReconciliationRequired),
        _ => Some(RemovalBlocker::GitPushRunning),
    })
}

fn writer_blocker(
    conn: &Connection,
    repo_id: &str,
) -> Result<Option<RemovalBlocker>, DatabaseError> {
    let parent = load_repo(conn, repo_id)?.and_then(|r| r.parent_id);
    for owner in std::iter::once(repo_id).chain(parent.as_deref()) {
        if read_value(conn, &format!("late_pair_publish_v1:active:{owner}"))?.is_some() {
            return Ok(Some(RemovalBlocker::LatePairOwnedOrUncertain));
        }
    }
    if super::late_pair_publish_operations::require_no_reconciliation_hold(conn, repo_id).is_err() {
        return Ok(Some(RemovalBlocker::LatePairOwnedOrUncertain));
    }
    if let Some(blocker) = import_blocker(conn, repo_id)? {
        return Ok(Some(blocker));
    }
    if let Some(blocker) = svn_commit_blocker(conn, repo_id)? {
        return Ok(Some(blocker));
    }
    git_push_blocker(conn, repo_id)
}

fn fresh_op(repo: &Repository, initiator_id: &str, request_id: &str) -> ManagedRemoveOperation {
    let now = Utc::now().to_rfc3339();
    ManagedRemoveOperation {
        version: 1,
        id: Uuid::new_v4().to_string(),
        repo_id: repo.id.clone(),
        operation_type: "managed_remove".into(),
        initiator_id: initiator_id.into(),
        request_id: request_id.into(),
        target_fingerprint: fingerprint(repo),
        created_at: now.clone(),
        updated_at: now,
        state: ManagedRemoveState::Queued,
        outcome_detail: None,
        last_svn_rev: repo.last_svn_rev,
        last_git_sha: repo.last_git_sha.clone(),
        remote_git: "untouched".into(),
        remote_svn: "untouched".into(),
        restore_supported: false,
        reviewed: None,
    }
}

impl Database {
    pub fn managed_remove_blocks_new_work(&self, repo_id: &str) -> Result<bool, DatabaseError> {
        let conn = self.conn();
        new_work_blocked(&conn, repo_id)
    }

    pub fn managed_removal(
        &self,
        repo_id: &str,
    ) -> Result<Option<ManagedRemoveOperation>, DatabaseError> {
        let conn = self.conn();
        read_op(&conn, repo_id)
    }

    /// Load a specific managed-removal document when the UI holds a receipt
    /// `operation_id` that may differ from the current `latest` pointer.
    pub fn managed_removal_operation(
        &self,
        repo_id: &str,
        operation_id: &str,
    ) -> Result<Option<ManagedRemoveOperation>, DatabaseError> {
        let conn = self.conn();
        let Some(raw) = read_value(&conn, &key("document", operation_id))? else {
            return Ok(None);
        };
        let op = parse_op(&raw)?;
        if op.id != operation_id {
            return Err(DatabaseError::Other(
                "managed removal document key differs from its identity".into(),
            ));
        }
        if op.repo_id != repo_id {
            return Ok(None);
        }
        Ok(Some(op))
    }

    /// Read-only recovery of one authenticated browser's stable request. Scan
    /// retained documents, not only latest: a restored incarnation must not
    /// hide an older completed receipt or cause a new action to be fabricated.
    pub fn reviewed_removal_request(
        &self,
        repo_id: &str,
        actor: &str,
        request: &str,
        pin: &str,
    ) -> Result<Option<ManagedRemoveOperation>, DatabaseError> {
        if request.is_empty()
            || request.len() > 256
            || pin.len() != 64
            || !pin.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(DatabaseError::Other(
                "invalid removal request lookup identity".into(),
            ));
        }
        let conn = self.conn();
        read_op(&conn, repo_id)?;
        let mut stmt=conn.prepare("SELECT key,value FROM kv_state WHERE substr(key,1,27)='managed_remove_v1:document:' ORDER BY key")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut found = None;
        for (document_key, raw) in rows {
            let op = parse_op(&raw)?;
            if document_key != key("document", &op.id) {
                return Err(DatabaseError::Other(
                    "retained removal document identity mismatch".into(),
                ));
            }
            if op.version == 2
                && op.repo_id == repo_id
                && op.initiator_id == actor
                && op.request_id == request
                && op.target_fingerprint == pin
            {
                if found.is_some() {
                    return Err(DatabaseError::Other(
                        "duplicate removal request identity".into(),
                    ));
                }
                found = Some(op);
            }
        }
        Ok(found)
    }

    pub fn removal_dependency_preview(
        &self,
        repo_id: &str,
    ) -> Result<Option<RemovalDependencyPreview>, DatabaseError> {
        let conn = self.conn();
        build_removal_dependency_preview(&conn, repo_id)
    }

    pub fn removal_tombstone(
        &self,
        repo_id: &str,
    ) -> Result<Option<RemovalTombstone>, DatabaseError> {
        let conn = self.conn();
        let Some(raw) = read_value(&conn, &key("tombstone", repo_id))? else {
            return Ok(None);
        };
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|error| DatabaseError::Other(format!("invalid removal tombstone: {error}")))
    }

    /// Refuse an already visible import hold without competing with its writer.
    pub fn require_repository_import_released(&self, repo_id: &str) -> Result<(), DatabaseError> {
        require_import_released(&self.conn(), repo_id)
    }

    /// Narrow legacy DELETE: clear `enabled` only. Does not create a removal
    /// journal and does not delete mappings, secrets, files, or remotes.
    pub fn legacy_disable_repository(&self, repo_id: &str) -> Result<bool, DatabaseError> {
        // A visible owner can be refused without competing with its finalizer.
        self.require_repository_import_released(repo_id)?;
        self.immediate_transaction(|tx| {
            // The import may have enrolled since the first read.
            require_import_released(tx, repo_id)?;
            if archived_pair(tx, repo_id)? {
                return Err(DatabaseError::Other("archived pair is immutable".into()));
            }

            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(tx, repo_id)?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
                tx, repo_id,
            )?;
            let changed = tx.execute(
                "UPDATE repositories SET enabled=0, updated_at=?1 WHERE id=?2",
                params![Utc::now().to_rfc3339(), repo_id],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn prepare_managed_remove(
        &self,
        repo_id: &str,
        initiator_id: &str,
        request_id: &str,
    ) -> Result<RemovalAdvance, DatabaseError> {
        self.transaction(|tx| {
            if archived_pair(tx, repo_id)? {
                return Err(DatabaseError::Other("archived pair is terminal; removal is not supported".into()));
            }

            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(tx, repo_id)?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(tx, repo_id)?;
            if let Some(op) = read_op(tx, repo_id)? {
                if op.state.is_terminal_success() {
                    if load_repo(tx, repo_id)?.is_none() {
                        return Ok(RemovalAdvance::Completed { operation: op });
                    }
                    retire_managed_remove_completion_pointer(tx, repo_id)?;
                }
            }
            let children = child_count(tx, repo_id)?;
            if children > 0 {
                return Ok(RemovalAdvance::ParentBlocked {
                    child_count: children,
                });
            }
            let Some(repo) = load_repo(tx, repo_id)? else {
                return Ok(match read_op(tx, repo_id)? {
                    Some(op) if op.state.is_terminal_success() => {
                        RemovalAdvance::Completed { operation: op }
                    }
                    Some(_) => RemovalAdvance::NotFound,
                    None => RemovalAdvance::NotFound,
                });
            };
            let mut op = match read_op(tx, repo_id)? {
                Some(op) => op,
                None => {
                    let op = fresh_op(&repo, initiator_id, request_id);
                    audit(
                        tx,
                        repo_id,
                        "managed_remove_accepted",
                        "explicit managed removal accepted; restore is available after completion when recovery metadata remains",
                        true,
                    )?;
                    op
                }
            };
            if op.version == 2 {
                return Err(DatabaseError::Other("reviewed removal must continue through its pinned operation endpoint".into()));
            }
            tx.execute(
                "UPDATE repositories SET enabled=0, updated_at=?1 WHERE id=?2",
                params![Utc::now().to_rfc3339(), repo_id],
            )?;
            if let Some(blocker) = writer_blocker(tx, repo_id)? {
                op.state = blocker.waiting_state();
                op.outcome_detail = Some(blocker.detail());
                op.updated_at = Utc::now().to_rfc3339();
                store_op(tx, &op)?;
                return Ok(RemovalAdvance::Waiting { operation: op, blocker });
            }
            op.state = ManagedRemoveState::Running;
            op.outcome_detail = Some(
                "writers are quiet; owned local cleanup has not finished".into(),
            );
            op.updated_at = Utc::now().to_rfc3339();
            op.last_svn_rev = repo.last_svn_rev;
            op.last_git_sha = repo.last_git_sha;
            store_op(tx, &op)?;
            Ok(RemovalAdvance::Cleanup { operation: op })
        })
    }

    /// Persist remote deletion effects before owned-path cleanup so a later local
    /// failure cannot erase already-applied remote outcomes.
    pub fn record_managed_remove_remote_progress(
        &self,
        repo_id: &str,
        op_id: &str,
        remote: &ManagedRemoveRemoteOutcome,
    ) -> Result<(), DatabaseError> {
        self.transaction(|tx| {
            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(tx, repo_id)?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
                tx, repo_id,
            )?;
            let mut op = require_active(tx, repo_id, op_id)?;
            if op.state.is_terminal_success() {
                return Ok(());
            }
            op.remote_git = merge_remote_branch_outcome(&op.remote_git, &remote.remote_git);
            op.remote_svn = merge_remote_branch_outcome(&op.remote_svn, &remote.remote_svn);
            op.updated_at = Utc::now().to_rfc3339();
            store_op(tx, &op)?;
            Ok(())
        })
    }

    pub fn note_removal_waiting(
        &self,
        repo_id: &str,
        op_id: &str,
        detail: &str,
    ) -> Result<ManagedRemoveOperation, DatabaseError> {
        self.transaction(|tx| {
            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(tx, repo_id)?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
                tx, repo_id,
            )?;
            let mut op = require_active(tx, repo_id, op_id)?;
            if op.state.is_terminal_success() {
                return Ok(op);
            }
            op.state = ManagedRemoveState::Cancelling;
            op.outcome_detail = Some(detail.into());
            op.updated_at = Utc::now().to_rfc3339();
            store_op(tx, &op)?;
            Ok(op)
        })
    }

    pub fn fail_managed_remove(
        &self,
        repo_id: &str,
        op_id: &str,
        detail: &str,
    ) -> Result<ManagedRemoveOperation, DatabaseError> {
        self.fail_managed_remove_with_remote(repo_id, op_id, detail, None)
    }

    pub fn fail_managed_remove_with_remote(
        &self,
        repo_id: &str,
        op_id: &str,
        detail: &str,
        remote: Option<&ManagedRemoveRemoteOutcome>,
    ) -> Result<ManagedRemoveOperation, DatabaseError> {
        self.transaction(|tx| {
            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(tx, repo_id)?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
                tx, repo_id,
            )?;
            let mut op = require_active(tx, repo_id, op_id)?;
            if op.state.is_terminal_success() {
                return Err(DatabaseError::Other(
                    "completed removal cannot be marked failed".into(),
                ));
            }
            if let Some(remote) = remote {
                op.remote_git = merge_remote_branch_outcome(&op.remote_git, &remote.remote_git);
                op.remote_svn = merge_remote_branch_outcome(&op.remote_svn, &remote.remote_svn);
            }
            op.state = ManagedRemoveState::Failed;
            op.outcome_detail = Some(detail.into());
            op.updated_at = Utc::now().to_rfc3339();
            store_op(tx, &op)?;
            audit(tx, repo_id, "managed_remove_failed", detail, false)?;
            Ok(op)
        })
    }

    /// Finish removal only after owned-path cleanup has returned success.
    /// Partial failure must use [`Database::fail_managed_remove`] instead.
    pub fn complete_managed_remove(
        &self,
        repo_id: &str,
        op_id: &str,
        remote: &ManagedRemoveRemoteOutcome,
    ) -> Result<ManagedRemoveOperation, DatabaseError> {
        self.immediate_transaction(|tx| {
            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(tx, repo_id)?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(
                tx, repo_id,
            )?;
            let enc_key = crate::crypto::get_or_create_encryption_key_tx(tx).map_err(|error| {
                DatabaseError::Other(format!("encryption key unavailable: {error}"))
            })?;
            crate::db::repo_scope_identity::ensure_repository_removal_ready(tx)?;
            let scoped_secrets = capture_owned_scoped_secrets(tx, repo_id, &enc_key)?;
            let inbound_last_git_sha =
                crate::echo_receipt_scope::read_scoped_last_git_sha_kv_tx(tx, repo_id)?
                    .filter(|value| !value.is_empty());
            let mut op = require_active(tx, repo_id, op_id)?;
            if op.state.is_terminal_success() {
                return Ok(op);
            }
            if let Some(reviewed) = &op.reviewed {
                crate::writer_fence::require_current(tx)?;
                check_reviewed_registration(tx, &op)?;
                if !reviewed.cleanup_started
                    || !reviewed.git.phase.is_verified()
                    || !reviewed.svn.phase.is_verified()
                {
                    return Err(DatabaseError::Other(
                        "reviewed removal lacks cleanup admission or verified remote outcomes"
                            .into(),
                    ));
                }
                if remote.remote_git != op.remote_git || remote.remote_svn != op.remote_svn {
                    return Err(DatabaseError::Other(
                        "reviewed remote receipt cannot be replaced at completion".into(),
                    ));
                }
            }
            if child_count(tx, repo_id)? > 0 {
                return Err(DatabaseError::Other(
                    "child registrations appeared before removal finished".into(),
                ));
            }
            if let Some(blocker) = writer_blocker(tx, repo_id)? {
                return Err(DatabaseError::Other(blocker.detail()));
            }
            let Some(repo) = load_repo(tx, repo_id)? else {
                return Err(DatabaseError::Other(
                    "registration disappeared before removal could record its tombstone".into(),
                ));
            };
            let commit_map_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM commit_map WHERE repo_id=?1",
                [repo_id],
                |row| row.get(0),
            )?;
            let remote_git = merge_remote_branch_outcome(&op.remote_git, &remote.remote_git);
            let remote_svn = merge_remote_branch_outcome(&op.remote_svn, &remote.remote_svn);
            let merged_remote = ManagedRemoveRemoteOutcome {
                remote_git: remote_git.clone(),
                remote_svn: remote_svn.clone(),
            };
            let archive_pair = op.archives_pair();
            let tombstone = RemovalTombstone {
                version: 1,
                repo_id: repo.id.clone(),
                operation_id: op.id.clone(),
                name: repo.name.clone(),
                svn_url: repo.svn_url.clone(),
                svn_branch: repo.svn_branch.clone(),
                git_api_url: repo.git_api_url.clone(),
                git_repo: repo.git_repo.clone(),
                git_branch: repo.git_branch.clone(),
                parent_id: repo.parent_id.clone(),
                last_svn_rev: repo.last_svn_rev,
                last_git_sha: repo.last_git_sha.clone(),
                commit_map_count,
                remote_git,
                remote_svn,
                restore_supported: !archive_pair,
                retention: if archive_pair { "terminal_archived_pair_survivor_and_history_retained" } else { "tombstone_audit_mappings_retained_restore_available" }.into(),
                scoped_secrets,
                inbound_last_git_sha,
                svn_username: repo.svn_username.clone(),
                git_provider: repo.git_provider.clone(),
                sync_mode: repo.sync_mode.clone(),
                poll_interval_secs: repo.poll_interval_secs,
                lfs_threshold_mb: repo.lfs_threshold_mb,
                auto_merge: repo.auto_merge,
                created_by: repo.created_by.clone(),
                allowed_paths: repo.allowed_paths.clone(),
                blocked_patterns: repo.blocked_patterns.clone(),
                consecutive_errors: repo.consecutive_errors,
                teams_webhook_url: repo.teams_webhook_url.clone(),
                total_syncs: repo.total_syncs,
                total_errors: repo.total_errors,
                sync_status: repo.sync_status.clone(),
                created_at: repo.created_at.clone(),
                updated_at: repo.updated_at.clone(),
                last_sync_at: repo.last_sync_at.clone(),
            };
            write_value(
                tx,
                &key("tombstone", repo_id),
                &serde_json::to_string(&tombstone).map_err(|error| {
                    DatabaseError::Other(format!("tombstone serialization failed: {error}"))
                })?,
            )?;
            if archive_pair {
                tx.execute("UPDATE repositories SET enabled=0,sync_status='archived',updated_at=?1 WHERE id=?2", params![Utc::now().to_rfc3339(), repo_id])?;
                let side = if op.reviewed.as_ref().unwrap().plan.choices.delete_git { "git" } else { "svn" };
                let details = serde_json::json!({"operation_id":op.id,"deleted_side":side,"git_branch":repo.git_branch,"svn_branch":repo.svn_branch,"survivor":"untouched","state":"archived"}).to_string();
                tx.execute("INSERT INTO audit_log (action,direction,svn_rev,git_sha,author,details,created_at,success,repo_id) VALUES ('branch_pair_archived',NULL,?1,?2,?3,?4,?5,1,?6)",params![repo.last_svn_rev,repo.last_git_sha,op.initiator_id,details,Utc::now().to_rfc3339(),repo_id])?;
            } else {
            for secret_key in owned_secret_keys(repo_id) {
                tx.execute("DELETE FROM kv_state WHERE key=?1", [&secret_key])?;
                tx.execute("DELETE FROM encrypted_secrets WHERE key=?1", [&secret_key])?;
            }
            let scoped_svn_rev_at_removal = scoped_svn_rev(tx, repo_id)?;
            crate::db::repo_scope_identity::purge_repository_kv_before_row_delete(tx, repo_id)?;
            // Tag sync records go with the registration; SVN copies stay.
            tx.execute("DELETE FROM pair_tags WHERE repo_id=?1", [repo_id])?;
            if tx.execute("DELETE FROM repositories WHERE id=?1", [repo_id])? != 1 {
                return Err(DatabaseError::Other(
                    "registration row was not removed".into(),
                ));
            }
            crate::db::repo_scope_identity::after_repository_row_deleted(tx)?;
            if let Some(rev) = scoped_svn_rev_at_removal {
                write_value(tx, &format!("last_svn_rev_{repo_id}"), &rev.to_string())?;
            }
            }
            op.state = ManagedRemoveState::Completed;
            if let Some(reviewed) = op.reviewed.as_mut() {
                reviewed.cleanup_completed = true;
            }
            op.restore_supported = !archive_pair;
            op.remote_git = merged_remote.remote_git.clone();
            op.remote_svn = merged_remote.remote_svn.clone();
            op.outcome_detail = Some(if archive_pair {
                "Pair archived permanently; selected remote side deleted, surviving branch, registration, local data and history retained. Sync and restore are blocked.".into()
            } else { completed_removal_outcome_detail(&merged_remote, true) });
            op.updated_at = Utc::now().to_rfc3339();
            op.last_svn_rev = repo.last_svn_rev;
            op.last_git_sha = repo.last_git_sha;
            store_op(tx, &op)?;
            audit(
                tx,
                repo_id,
                "managed_remove_completed",
                op.outcome_detail.as_deref().unwrap_or("completed"),
                true,
            )?;
            Ok(op)
        })
    }

    /// Restore a completed managed removal while its tombstone and retained
    /// mappings still exist. The registration returns disabled until the user
    /// explicitly enables sync again.
    pub fn restore_managed_registration(
        &self,
        repo_id: &str,
    ) -> Result<RestoreAdvance, DatabaseError> {
        self.immediate_transaction(|tx| {
            super::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(tx, repo_id)?;
            super::pair_refresh_operations::require_no_pair_refresh_registration_mutation(tx, repo_id)?;
            let enc_key = crate::crypto::get_or_create_encryption_key_tx(tx).map_err(|error| {
                DatabaseError::Other(format!("encryption key unavailable: {error}"))
            })?;
            if removal_in_progress(tx, repo_id)? {
                return Err(DatabaseError::Other(
                    "managed removal is still in progress; restore is not available".into(),
                ));
            }
            if read_op(tx, repo_id)?.is_some_and(|op| op.archives_pair() && op.state.is_terminal_success()) {
                return Err(DatabaseError::Other("archived pair is terminal; restore and reattachment are not supported".into()));
            }
            if let Some(existing) = load_repo(tx, repo_id)? {
                return Ok(RestoreAdvance::AlreadyListed { repo: existing });
            }
            let Some(raw) = read_value(tx, &key("tombstone", repo_id))? else {
                return Err(DatabaseError::NotFound {
                    entity: "removal_tombstone".into(),
                    id: repo_id.into(),
                });
            };
            let tombstone: RemovalTombstone = serde_json::from_str(&raw).map_err(|error| {
                DatabaseError::Other(format!("invalid removal tombstone: {error}"))
            })?;
            if !tombstone.restore_supported || tombstone.retention.contains("purged") {
                return Err(DatabaseError::Other(
                    "recovery data was purged; restore is not supported".into(),
                ));
            }
            if let Some(parent_id) = tombstone.parent_id.as_deref() {
                if load_repo(tx, parent_id)?.is_none() {
                    return Err(DatabaseError::Other(
                        "parent registration is missing; child restore is not available".into(),
                    ));
                }
            }
            let maps: i64 = tx.query_row(
                "SELECT COUNT(*) FROM commit_map WHERE repo_id=?1",
                [repo_id],
                |row| row.get(0),
            )?;
            if maps < tombstone.commit_map_count {
                return Err(DatabaseError::Other(
                    "retained commit mappings were purged; restore is not available".into(),
                ));
            }
            let now = Utc::now().to_rfc3339();
            let baseline_restore = classify_tombstone_baseline_restore(tx, repo_id, &tombstone)?;
            let adopt_verified_baseline = baseline_restore == TombstoneBaselineRestore::Verified;
            let (last_svn_rev, last_git_sha, last_sync_at) = match baseline_restore {
                TombstoneBaselineRestore::Verified | TombstoneBaselineRestore::SplitScopedSvnCursor => (
                    tombstone.last_svn_rev,
                    tombstone.last_git_sha.clone(),
                    tombstone.last_sync_at.clone(),
                ),
                TombstoneBaselineRestore::Pending => (0, String::new(), None),
            };
            let restored = Repository {
                id: tombstone.repo_id.clone(),
                name: tombstone.name.clone(),
                svn_url: tombstone.svn_url.clone(),
                svn_branch: tombstone.svn_branch.clone(),
                svn_username: tombstone.svn_username.clone(),
                git_provider: tombstone.git_provider.clone(),
                git_api_url: tombstone.git_api_url.clone(),
                git_repo: tombstone.git_repo.clone(),
                git_branch: tombstone.git_branch.clone(),
                sync_mode: tombstone.sync_mode.clone(),
                poll_interval_secs: tombstone.poll_interval_secs,
                lfs_threshold_mb: tombstone.lfs_threshold_mb,
                auto_merge: tombstone.auto_merge,
                enabled: false,
                created_by: tombstone.created_by.clone(),
                parent_id: tombstone.parent_id.clone(),
                created_at: if tombstone.created_at.is_empty() {
                    now.clone()
                } else {
                    tombstone.created_at.clone()
                },
                updated_at: now.clone(),
                last_svn_rev,
                last_git_sha,
                last_sync_at,
                sync_status: "idle".into(),
                total_syncs: tombstone.total_syncs,
                total_errors: tombstone.total_errors,
                allowed_paths: tombstone.allowed_paths.clone(),
                blocked_patterns: tombstone.blocked_patterns.clone(),
                consecutive_errors: tombstone.consecutive_errors,
                teams_webhook_url: tombstone.teams_webhook_url.clone(),
            };
            tx.execute(
                "INSERT INTO repositories (id, name, svn_url, svn_branch, svn_username, git_provider, git_api_url, git_repo, git_branch, sync_mode, poll_interval_secs, lfs_threshold_mb, auto_merge, enabled, created_by, created_at, updated_at, last_svn_rev, last_git_sha, last_sync_at, sync_status, total_syncs, total_errors, parent_id, allowed_paths, blocked_patterns, consecutive_errors, teams_webhook_url)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28)",
                params![
                    restored.id,
                    restored.name,
                    restored.svn_url,
                    restored.svn_branch,
                    restored.svn_username,
                    restored.git_provider,
                    restored.git_api_url,
                    restored.git_repo,
                    restored.git_branch,
                    restored.sync_mode,
                    restored.poll_interval_secs,
                    restored.lfs_threshold_mb,
                    restored.auto_merge as i32,
                    0i32,
                    restored.created_by,
                    restored.created_at,
                    restored.updated_at,
                    restored.last_svn_rev,
                    restored.last_git_sha,
                    restored.last_sync_at,
                    restored.sync_status,
                    restored.total_syncs,
                    restored.total_errors,
                    restored.parent_id,
                    restored.allowed_paths,
                    restored.blocked_patterns,
                    restored.consecutive_errors,
                    restored.teams_webhook_url,
                ],
            )?;
            restore_scoped_secrets_from_tombstone(tx, &enc_key, repo_id, &tombstone)?;
            if adopt_verified_baseline {
                write_value(
                    tx,
                    &format!("last_svn_rev_{repo_id}"),
                    &tombstone.last_svn_rev.to_string(),
                )?;
                if let Some(inbound) = tombstone
                    .inbound_last_git_sha
                    .as_ref()
                    .filter(|value| !value.is_empty())
                {
                    let now = chrono::Utc::now().to_rfc3339();
                    crate::echo_receipt_scope::write_scoped_last_git_sha_kv(
                        tx,
                        repo_id,
                        inbound,
                        &now,
                    )?;
                }
            } else if baseline_restore == TombstoneBaselineRestore::Pending {
                for scoped_key in [
                    format!("last_git_sha_{repo_id}"),
                    format!("last_svn_rev_{repo_id}"),
                ] {
                    tx.execute("DELETE FROM kv_state WHERE key=?1", [scoped_key])?;
                }
                clear_repo_import_operation_journal(tx, repo_id)?;
            }
            retire_managed_remove_completion_pointer(tx, repo_id)?;
            tx.execute(
                "DELETE FROM kv_state WHERE key=?1",
                [key("tombstone", repo_id)],
            )?;
            audit(
                tx,
                repo_id,
                "managed_remove_restored",
                "registration restored from tombstone; sync remains disabled until explicitly enabled",
                true,
            )?;
            Ok(RestoreAdvance::Restored { repo: restored })
        })
    }
}

/// Drop per-repo import journals so [`resolve_repo_import_baseline`] returns
/// pending after a managed restore (completed imports are not replayable
/// without matching repository checkpoints).
fn clear_repo_import_operation_journal(
    tx: &Connection,
    repo_id: &str,
) -> Result<(), DatabaseError> {
    const IMPORT_PREFIX: &str = "import_operation_v1:";
    tx.execute(
        "DELETE FROM kv_state WHERE key=?1 OR key=?2",
        params![
            format!("{IMPORT_PREFIX}active:{repo_id}"),
            format!("{IMPORT_PREFIX}latest:{repo_id}"),
        ],
    )?;
    let mut stmt = tx.prepare("SELECT key, value FROM kv_state WHERE key LIKE ?1")?;
    let pattern = format!("{IMPORT_PREFIX}document:%");
    let rows = stmt
        .query_map([pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, rusqlite::Error>>()?;
    for (document_key, raw) in rows {
        let op: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
            DatabaseError::Other(format!("invalid import operation document: {error}"))
        })?;
        if op.get("repo_id").and_then(|value| value.as_str()) == Some(repo_id) {
            tx.execute("DELETE FROM kv_state WHERE key=?1", [document_key])?;
        }
    }
    Ok(())
}

fn require_active(
    conn: &Connection,
    repo_id: &str,
    op_id: &str,
) -> Result<ManagedRemoveOperation, DatabaseError> {
    let active = read_value(conn, &key("active", repo_id))?;
    if active.as_deref() != Some(op_id) {
        if let Some(op) = read_op(conn, repo_id)? {
            if op.id == op_id && op.state.is_terminal_success() {
                return Ok(op);
            }
        }
        return Err(DatabaseError::Other(
            "stale or inactive managed removal".into(),
        ));
    }
    let raw = read_value(conn, &key("document", op_id))?
        .ok_or_else(|| DatabaseError::Other("missing managed removal document".into()))?;
    let op = parse_op(&raw)?;
    if op.repo_id != repo_id {
        return Err(DatabaseError::Other(
            "managed removal repository mismatch".into(),
        ));
    }
    Ok(op)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::import_operations::{
        resolve_repo_import_baseline, ImportOperationState, RepoImportBaseline,
    };
    use crate::db::queries::CredentialChainState;

    const SYNCED_GIT_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn setup() -> Database {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db
    }

    pub(super) fn repo(id: &str, name: &str, parent: Option<&str>) -> Repository {
        Repository {
            id: id.into(),
            name: name.into(),
            svn_url: "file:///tmp/svn".into(),
            svn_branch: "trunk".into(),
            svn_username: "user".into(),
            git_provider: "gitea".into(),
            git_api_url: "http://127.0.0.1/api/v1".into(),
            git_repo: "local/fixture".into(),
            git_branch: "main".into(),
            sync_mode: "direct".into(),
            poll_interval_secs: 60,
            lfs_threshold_mb: 0,
            auto_merge: true,
            enabled: true,
            created_by: None,
            parent_id: parent.map(str::to_owned),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            last_svn_rev: 3,
            last_git_sha: "abc".into(),
            last_sync_at: None,
            sync_status: "idle".into(),
            total_syncs: 1,
            total_errors: 0,
            allowed_paths: None,
            blocked_patterns: None,
            consecutive_errors: 0,
            teams_webhook_url: None,
        }
    }

    #[test]
    fn candidate_r02_journal_failure_is_retryable_and_stale_job_cannot_resurrect() {
        let db = setup();
        let parent = repo("parent-1", "Parent", None);
        db.insert_repository(&parent).unwrap();
        db.insert_repository(&repo("child-1", "Child", Some("parent-1")))
            .unwrap();
        match db
            .prepare_managed_remove("parent-1", "admin", "req")
            .unwrap()
        {
            RemovalAdvance::ParentBlocked { child_count } => assert_eq!(child_count, 1),
            other => panic!("expected parent block, got {other:?}"),
        }
        assert!(db.get_repository("parent-1").unwrap().unwrap().enabled);
        assert!(db.managed_removal("parent-1").unwrap().is_none());

        db.set_state("secret_svn_password_child-1", "child-secret")
            .unwrap();
        db.set_state("secret_svn_password_parent-1", "owned-secret")
            .unwrap();
        match db
            .prepare_managed_remove("child-1", "admin", "child")
            .unwrap()
        {
            RemovalAdvance::Cleanup { operation } => {
                db.complete_managed_remove(
                    "child-1",
                    &operation.id,
                    &ManagedRemoveRemoteOutcome::untouched(),
                )
                .unwrap();
            }
            other => panic!("expected child cleanup, got {other:?}"),
        }
        assert!(db.get_repository("child-1").unwrap().is_none());
        assert!(db.get_repository("parent-1").unwrap().unwrap().enabled);
        assert_eq!(
            db.get_state("secret_svn_password_parent-1")
                .unwrap()
                .as_deref(),
            Some("owned-secret")
        );
        assert!(db
            .get_state("secret_svn_password_child-1")
            .unwrap()
            .is_none());
        db.set_state("secret_svn_password_parent-1", "owned-secret")
            .unwrap();
        db.set_state("secret_git_token_parent-1", "owned-token")
            .unwrap();
        db.set_state("secret_svn_password", "global-secret")
            .unwrap();
        db.set_state("secret_svn_password_sibling", "sibling-secret")
            .unwrap();
        db.set_state("last_svn_rev_parent-1", "3").unwrap();
        db.conn()
            .execute(
                "INSERT INTO commit_map (svn_rev, git_sha, direction, synced_at, svn_author, git_author, repo_id)
                 VALUES (3, 'abc', 'svn_to_git', 't', 'a', 'b', 'parent-1')",
                [],
            )
            .unwrap();

        let data = tempfile::tempdir().unwrap();
        let owned = data.path().join("repos").join("parent-1");
        std::fs::create_dir_all(owned.join("git-repo")).unwrap();
        std::fs::write(owned.join("git-repo").join("owned.txt"), "owned\n").unwrap();
        std::fs::create_dir_all(data.path().join("repos").join("sibling")).unwrap();
        std::fs::write(
            data.path().join("repos").join("sibling").join("keep.txt"),
            "keep\n",
        )
        .unwrap();

        db.create_import_operation("parent-1", "admin", "imp", "fingerprint")
            .unwrap();
        match db
            .prepare_managed_remove("parent-1", "admin", "req-1")
            .unwrap()
        {
            RemovalAdvance::Waiting { blocker, operation } => {
                assert_eq!(blocker, RemovalBlocker::ImportRunning);
                assert_eq!(operation.state, ManagedRemoveState::Cancelling);
                assert!(!operation.state.is_terminal_success());
            }
            other => panic!("expected import wait, got {other:?}"),
        }
        assert!(owned.join("git-repo").join("owned.txt").exists());
        assert_eq!(
            db.get_state("secret_svn_password_parent-1")
                .unwrap()
                .as_deref(),
            Some("owned-secret")
        );
        let op = db.managed_removal("parent-1").unwrap().unwrap();
        db.finish_import_operation(
            "parent-1",
            &db.active_import_operation("parent-1").unwrap().unwrap().id,
            ImportOperationState::Cancelled,
            "cancelled for removal test",
        )
        .unwrap();

        let failed = db
            .fail_managed_remove(&op.repo_id, &op.id, "injected cleanup failure")
            .unwrap();
        assert_eq!(failed.state, ManagedRemoveState::Failed);
        assert!(db.get_repository("parent-1").unwrap().is_some());
        assert_eq!(
            db.get_state("secret_svn_password_parent-1")
                .unwrap()
                .as_deref(),
            Some("owned-secret")
        );

        match db
            .prepare_managed_remove("parent-1", "admin", "req-2")
            .unwrap()
        {
            RemovalAdvance::Cleanup { operation } => {
                assert_eq!(operation.id, op.id);
                crate::managed_remove::remove_owned_repo_tree(data.path(), "parent-1").unwrap();
                let done = db
                    .complete_managed_remove(
                        "parent-1",
                        &operation.id,
                        &ManagedRemoveRemoteOutcome::untouched(),
                    )
                    .unwrap();
                assert_eq!(done.state, ManagedRemoveState::Completed);
                assert!(done.restore_supported);
                assert_eq!(done.remote_git, "untouched");
                assert_eq!(done.remote_svn, "untouched");
            }
            other => panic!("expected cleanup, got {other:?}"),
        }

        assert!(!owned.exists());
        assert_eq!(
            std::fs::read_to_string(data.path().join("repos").join("sibling").join("keep.txt"))
                .unwrap(),
            "keep\n"
        );
        assert!(db.get_repository("parent-1").unwrap().is_none());
        assert!(db
            .get_state("secret_svn_password_parent-1")
            .unwrap()
            .is_none());
        assert!(db.get_state("secret_git_token_parent-1").unwrap().is_none());
        assert_eq!(
            db.get_state("secret_svn_password").unwrap().as_deref(),
            Some("global-secret")
        );
        assert_eq!(
            db.get_state("secret_svn_password_sibling")
                .unwrap()
                .as_deref(),
            Some("sibling-secret")
        );
        assert_eq!(
            db.get_state("last_svn_rev_parent-1").unwrap().as_deref(),
            Some("3")
        );
        let maps: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM commit_map WHERE repo_id='parent-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(maps, 1);
        let audits: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM audit_log WHERE repo_id='parent-1' AND action='managed_remove_failed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(audits >= 1);
        let tombstone = db.removal_tombstone("parent-1").unwrap().unwrap();
        assert!(tombstone.restore_supported);
        assert_eq!(tombstone.commit_map_count, 1);
        assert_eq!(tombstone.remote_svn, "untouched");

        let again = db
            .prepare_managed_remove("parent-1", "admin", "req-3")
            .unwrap();
        assert!(matches!(again, RemovalAdvance::Completed { .. }));
        let error = db.insert_repository(&parent).unwrap_err();
        assert!(error.to_string().contains("cannot recreate"), "{error}");
        assert!(db.list_repositories().unwrap().is_empty());
    }

    #[test]
    fn removal_blocked_while_svn_to_git_push_running() {
        use crate::db::git_push_operations::{GitPushIntent, GitPushOperationState};

        let db = setup();
        let r = repo("push-repo", "Push", None);
        db.insert_repository(&r).unwrap();

        let intent = GitPushIntent {
            repo_id: "push-repo",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: "fp",
            source_svn_rev: 3,
            source_svn_author: "dev",
            source_svn_message: "add feature",
            pre_push_git_remote: "origin",
            pre_push_git_branch: "main",
            pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
            intended_local_git_sha: "dddddddddddddddddddddddddddddddddddddddd",
            intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        };
        let push = db.begin_svn_to_git_push(intent).unwrap();
        assert_eq!(push.state, GitPushOperationState::Running);

        match db
            .prepare_managed_remove("push-repo", "admin", "req")
            .unwrap()
        {
            RemovalAdvance::Waiting { blocker, operation } => {
                assert_eq!(blocker, RemovalBlocker::GitPushRunning);
                assert_eq!(operation.state, ManagedRemoveState::Cancelling);
            }
            other => panic!("expected git-push wait, got {other:?}"),
        }
        assert!(!db.get_repository("push-repo").unwrap().unwrap().enabled);
    }

    #[test]
    fn removal_blocked_while_svn_to_git_push_held_for_reconcile() {
        use crate::db::git_push_operations::{GitPushIntent, GitPushOperationState};

        let db = setup();
        let r = repo("held-repo", "Held", None);
        db.insert_repository(&r).unwrap();

        let intent = GitPushIntent {
            repo_id: "held-repo",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: "fp",
            source_svn_rev: 3,
            source_svn_author: "dev",
            source_svn_message: "add feature",
            pre_push_git_remote: "origin",
            pre_push_git_branch: "main",
            pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
            intended_local_git_sha: "dddddddddddddddddddddddddddddddddddddddd",
            intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        };
        let push = db.begin_svn_to_git_push(intent).unwrap();
        db.hold_svn_to_git_reconciliation("held-repo", &push.id, "lost reply")
            .unwrap();
        assert_eq!(
            db.active_git_push_operation("held-repo")
                .unwrap()
                .unwrap()
                .state,
            GitPushOperationState::ReconciliationRequired
        );

        match db
            .prepare_managed_remove("held-repo", "admin", "req")
            .unwrap()
        {
            RemovalAdvance::Waiting { blocker, operation } => {
                assert_eq!(blocker, RemovalBlocker::GitPushReconciliationRequired);
                assert_eq!(operation.state, ManagedRemoveState::ReconciliationRequired);
            }
            other => panic!("expected git-push reconcile wait, got {other:?}"),
        }
    }

    #[test]
    fn removal_allowed_when_no_active_git_push() {
        use crate::db::git_push_operations::{GitPushIntent, GitPushOperationState};

        let db = setup();
        let r = repo("quiet-repo", "Quiet", None);
        db.insert_repository(&r).unwrap();

        let intent = GitPushIntent {
            repo_id: "quiet-repo",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: "fp",
            source_svn_rev: 3,
            source_svn_author: "dev",
            source_svn_message: "add feature",
            pre_push_git_remote: "origin",
            pre_push_git_branch: "main",
            pre_push_git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            pre_push_git_tree: Some("cccccccccccccccccccccccccccccccccccccccc"),
            intended_local_git_sha: "dddddddddddddddddddddddddddddddddddddddd",
            intended_local_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            intended_local_git_tree: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        };
        let push = db.begin_svn_to_git_push(intent).unwrap();
        let done = db
            .confirm_svn_to_git_push(
                "quiet-repo",
                &push.id,
                "dddddddddddddddddddddddddddddddddddddddd",
                "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            )
            .unwrap();
        assert_eq!(done.state, GitPushOperationState::Completed);
        assert!(db
            .active_git_push_operation("quiet-repo")
            .unwrap()
            .is_none());

        match db
            .prepare_managed_remove("quiet-repo", "admin", "req")
            .unwrap()
        {
            RemovalAdvance::Cleanup { operation } => {
                assert_eq!(operation.state, ManagedRemoveState::Running);
            }
            other => panic!("expected cleanup, got {other:?}"),
        }
    }

    #[test]
    fn removal_still_blocked_by_git_to_svn_commit() {
        use crate::db::svn_commit_operations::{
            IntendedPath, SvnCommitIntent, SvnCommitOperationState,
        };

        let db = setup();
        let r = repo("svn-repo", "Svn", None);
        db.insert_repository(&r).unwrap();

        let paths = vec![IntendedPath {
            action: "A".into(),
            path: "feature.txt".into(),
            content_sha256: Some("d".repeat(64)),
        }];
        let intent = SvnCommitIntent {
            repo_id: "svn-repo",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: "fp",
            source_git_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            source_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            source_git_tree: "cccccccccccccccccccccccccccccccccccccccc",
            target_svn_uuid: "uuid",
            target_svn_path: "file:///svn",
            target_svn_root_url: "file:///svn",
            target_svn_branch_path: "",
            pre_write_svn_rev: 2,
            pre_write_svn_tree: "pre-tree",
            projection: "{}",
            intended_changed_paths: paths,
            intended_svn_tree: "post-tree",
            author: "dev",
            source_message: "add feature",
        };
        let commit = db.begin_git_to_svn_commit(intent).unwrap();
        assert_eq!(commit.state, SvnCommitOperationState::Running);

        match db
            .prepare_managed_remove("svn-repo", "admin", "req")
            .unwrap()
        {
            RemovalAdvance::Waiting { blocker, operation } => {
                assert_eq!(blocker, RemovalBlocker::SvnCommitRunning);
                assert_eq!(operation.state, ManagedRemoveState::Cancelling);
            }
            other => panic!("expected svn-commit wait, got {other:?}"),
        }
    }

    #[test]
    fn removal_still_blocked_by_git_to_svn_reconcile_hold() {
        use crate::db::svn_commit_operations::{
            IntendedPath, SvnCommitIntent, SvnCommitOperationState,
        };

        let db = setup();
        let r = repo("svn-held", "SvnHeld", None);
        db.insert_repository(&r).unwrap();

        let paths = vec![IntendedPath {
            action: "A".into(),
            path: "feature.txt".into(),
            content_sha256: Some("d".repeat(64)),
        }];
        let intent = SvnCommitIntent {
            repo_id: "svn-held",
            initiator_id: "worker",
            request_id: "req-1",
            target_fingerprint: "fp",
            source_git_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            source_git_parent: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            source_git_tree: "cccccccccccccccccccccccccccccccccccccccc",
            target_svn_uuid: "uuid",
            target_svn_path: "file:///svn",
            target_svn_root_url: "file:///svn",
            target_svn_branch_path: "",
            pre_write_svn_rev: 2,
            pre_write_svn_tree: "pre-tree",
            projection: "{}",
            intended_changed_paths: paths,
            intended_svn_tree: "post-tree",
            author: "dev",
            source_message: "add feature",
        };
        let commit = db.begin_git_to_svn_commit(intent).unwrap();
        db.hold_git_to_svn_reconciliation("svn-held", &commit.id, "lost reply")
            .unwrap();
        assert_eq!(
            db.active_svn_commit_operation("svn-held")
                .unwrap()
                .unwrap()
                .state,
            SvnCommitOperationState::ReconciliationRequired
        );

        match db
            .prepare_managed_remove("svn-held", "admin", "req")
            .unwrap()
        {
            RemovalAdvance::Waiting { blocker, operation } => {
                assert_eq!(blocker, RemovalBlocker::SvnCommitReconciliationRequired);
                assert_eq!(operation.state, ManagedRemoveState::ReconciliationRequired);
            }
            other => panic!("expected svn-commit reconcile wait, got {other:?}"),
        }
    }

    #[test]
    fn credential_chain_inheritance_lists_dependent_repos_in_retained_for_repo_ids() {
        let db = setup();
        db.insert_repository(&repo("inherit-parent", "Parent", None))
            .unwrap();
        db.insert_repository(&repo("inherit-child", "Child", Some("inherit-parent")))
            .unwrap();
        db.set_state("secret_svn_password_inherit-parent", "shared")
            .unwrap();
        let preview = db
            .removal_dependency_preview("inherit-parent")
            .unwrap()
            .unwrap();
        let svn = preview
            .credentials
            .iter()
            .find(|c| c.key == "secret_svn_password_inherit-parent")
            .expect("parent svn credential preview");
        assert!(
            svn.inheriting_repo_ids
                .contains(&"inherit-child".to_string()),
            "child inheriting parent credential must be listed as inheriting: {:?}",
            svn.inheriting_repo_ids
        );
        assert!(
            !svn.retained_for_repo_ids
                .contains(&"inherit-child".to_string()),
            "inheriting child must not appear as retaining its own key: {:?}",
            svn.retained_for_repo_ids
        );
    }

    #[test]
    fn blank_git_remote_does_not_surface_shared_registrations() {
        let db = setup();
        let blank = repo("blank-remote", "Blank", None);
        let mut blank = blank;
        blank.git_api_url = String::new();
        blank.git_repo = String::new();
        db.insert_repository(&blank).unwrap();
        let mut blank2 = repo("blank-remote-2", "Blank2", None);
        blank2.git_api_url = String::new();
        blank2.git_repo = String::new();
        db.insert_repository(&blank2).unwrap();
        let preview = db
            .removal_dependency_preview("blank-remote")
            .unwrap()
            .unwrap();
        assert!(preview.shared_git_registrations.is_empty());
    }

    #[test]
    fn restore_round_trips_scoped_secrets_and_revocations() {
        let db = setup();
        let parent = repo("sec-parent", "Parent", None);
        db.insert_repository(&parent).unwrap();
        let child = repo("sec-child", "Child", Some("sec-parent"));
        db.insert_repository(&child).unwrap();
        db.set_state("secret_git_token_sec-parent", "parent-token")
            .unwrap();
        db.set_state("secret_git_token_sec-child", "").unwrap();
        db.set_state("secret_svn_password_sec-child", "child-svn")
            .unwrap();
        db.set_state("secret_git_token", "global-token").unwrap();
        db.set_state("last_git_sha_sec-child", "inbound-sha")
            .unwrap();
        db.conn()
            .execute(
                "UPDATE repositories SET last_svn_rev=0, last_git_sha='emitted-sha' WHERE id=?1",
                [&child.id],
            )
            .unwrap();
        let RemovalAdvance::Cleanup { operation } = db
            .prepare_managed_remove("sec-child", "admin", "req")
            .unwrap()
        else {
            panic!("expected cleanup");
        };
        crate::managed_remove::remove_owned_repo_tree(
            tempfile::tempdir().unwrap().path(),
            "sec-child",
        )
        .unwrap();
        db.complete_managed_remove(
            "sec-child",
            &operation.id,
            &ManagedRemoveRemoteOutcome::untouched(),
        )
        .unwrap();
        assert!(db.get_repository("sec-child").unwrap().is_none());

        let RestoreAdvance::Restored { repo: restored } =
            db.restore_managed_registration("sec-child").unwrap()
        else {
            panic!("expected restore");
        };
        assert!(!restored.enabled);
        assert!(restored.last_git_sha.is_empty());
        assert_eq!(
            db.resolve_credential_chain_state("sec-child", "secret_git_token"),
            CredentialChainState::revoked()
        );
        assert_eq!(
            db.resolve_credential_chain("sec-child", "secret_svn_password")
                .as_deref(),
            Some("child-svn")
        );
        assert_eq!(db.get_state("last_git_sha_sec-child").unwrap(), None);
        let tombstone = db.removal_tombstone("sec-child").unwrap();
        assert!(tombstone.is_none());
    }

    #[test]
    fn restore_after_synced_registration_readopts_baseline() {
        let db = setup();
        let repo_id = "synced-restore";
        let mut synced = repo(repo_id, "Synced", None);
        synced.last_svn_rev = 4;
        synced.last_git_sha = SYNCED_GIT_SHA.into();
        synced.last_sync_at = Some("2026-01-02T00:00:00Z".into());
        db.insert_repository(&synced).unwrap();
        let import = db
            .create_import_operation(repo_id, "admin", "imp", "fp")
            .unwrap();
        db.start_import_operation(repo_id, &import.id).unwrap();
        db.note_import_local(repo_id, &import.id, 4, SYNCED_GIT_SHA, 1, 1)
            .unwrap();
        db.begin_import_publication(repo_id, &import.id, "refs/heads/main", SYNCED_GIT_SHA)
            .unwrap();
        db.confirm_import_publication(repo_id, &import.id, SYNCED_GIT_SHA)
            .unwrap();
        db.complete_import_operation(repo_id, &import.id, 4, SYNCED_GIT_SHA)
            .unwrap();
        db.conn()
            .execute(
                "UPDATE repositories SET last_sync_at=?1 WHERE id=?2",
                params!["2026-01-02T00:00:00Z", repo_id],
            )
            .unwrap();
        let inbound_checkpoint = "inboundcheckpoint0123456789abcdef0123456789";
        let now = chrono::Utc::now().to_rfc3339();
        crate::echo_receipt_scope::write_scoped_last_git_sha_kv(
            &db.conn(),
            repo_id,
            inbound_checkpoint,
            &now,
        )
        .unwrap();
        assert_eq!(
            resolve_repo_import_baseline(&db, repo_id).unwrap(),
            RepoImportBaseline::Verified {
                svn_rev: 4,
                git_sha: SYNCED_GIT_SHA.into(),
            }
        );
        db.conn()
            .execute(
                "INSERT INTO commit_map (svn_rev, git_sha, direction, synced_at, svn_author, git_author, repo_id)
                 VALUES (4, ?1, 'svn_to_git', 't', 'a', 'b', ?2)",
                params![SYNCED_GIT_SHA, repo_id],
            )
            .unwrap();
        let RemovalAdvance::Cleanup { operation } =
            db.prepare_managed_remove(repo_id, "admin", "req").unwrap()
        else {
            panic!("expected cleanup");
        };
        crate::managed_remove::remove_owned_repo_tree(tempfile::tempdir().unwrap().path(), repo_id)
            .unwrap();
        db.complete_managed_remove(
            repo_id,
            &operation.id,
            &ManagedRemoveRemoteOutcome::untouched(),
        )
        .unwrap();
        assert_eq!(
            db.get_state(&format!("last_svn_rev_{repo_id}"))
                .unwrap()
                .as_deref(),
            Some("4")
        );

        let RestoreAdvance::Restored { repo: restored } =
            db.restore_managed_registration(repo_id).unwrap()
        else {
            panic!("expected restore");
        };
        assert!(!restored.enabled);
        assert_eq!(restored.last_svn_rev, 4);
        assert_eq!(restored.last_git_sha, SYNCED_GIT_SHA);
        assert_eq!(
            restored.last_sync_at.as_deref(),
            Some("2026-01-02T00:00:00Z")
        );
        assert_eq!(
            db.get_state(&format!("last_svn_rev_{repo_id}"))
                .unwrap()
                .as_deref(),
            Some("4")
        );
        assert_eq!(
            crate::echo_receipt_scope::read_scoped_last_git_sha_kv(&db, repo_id)
                .unwrap()
                .as_deref(),
            Some(inbound_checkpoint)
        );
        assert_eq!(
            resolve_repo_import_baseline(&db, repo_id).unwrap(),
            RepoImportBaseline::Verified {
                svn_rev: 4,
                git_sha: SYNCED_GIT_SHA.into(),
            }
        );
        assert!(db.latest_import_operation(repo_id).unwrap().is_some());

        let mut enabled = db.get_repository(repo_id).unwrap().unwrap();
        enabled.enabled = true;
        db.update_repository(&enabled).unwrap();
        assert_eq!(
            resolve_repo_import_baseline(&db, repo_id).unwrap(),
            RepoImportBaseline::Verified {
                svn_rev: 4,
                git_sha: SYNCED_GIT_SHA.into(),
            }
        );
    }

    #[test]
    fn remove_restore_remove_starts_fresh_operation() {
        let db = setup();
        let repo_id = "remove-twice";
        let r = repo(repo_id, "Twice", None);
        db.insert_repository(&r).unwrap();
        db.conn()
            .execute(
                "INSERT INTO commit_map (svn_rev, git_sha, direction, synced_at, svn_author, git_author, repo_id)
                 VALUES (1, 'abc', 'svn_to_git', 't', 'a', 'b', ?1)",
                [repo_id],
            )
            .unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data.path().join("repos").join(repo_id)).unwrap();

        let RemovalAdvance::Cleanup { operation: first } = db
            .prepare_managed_remove(repo_id, "admin", "req-1")
            .unwrap()
        else {
            panic!("expected cleanup");
        };
        crate::managed_remove::remove_owned_repo_tree(data.path(), repo_id).unwrap();
        db.complete_managed_remove(repo_id, &first.id, &ManagedRemoveRemoteOutcome::untouched())
            .unwrap();
        let first_id = first.id.clone();

        db.restore_managed_registration(repo_id).unwrap();
        let mut enabled = db.get_repository(repo_id).unwrap().unwrap();
        enabled.enabled = true;
        db.update_repository(&enabled).unwrap();

        let RemovalAdvance::Cleanup { operation: second } = db
            .prepare_managed_remove(repo_id, "admin", "req-2")
            .unwrap()
        else {
            panic!("expected second cleanup");
        };
        assert_ne!(second.id, first_id);
        crate::managed_remove::remove_owned_repo_tree(data.path(), repo_id).unwrap();
        let done = db
            .complete_managed_remove(
                repo_id,
                &second.id,
                &ManagedRemoveRemoteOutcome::untouched(),
            )
            .unwrap();
        assert_eq!(done.state, ManagedRemoveState::Completed);
        assert_ne!(done.id, first_id);
        assert!(db.get_repository(repo_id).unwrap().is_none());
    }

    #[test]
    fn restore_split_scoped_svn_cursor_stays_quarantined() {
        let db = setup();
        let repo_id = "split-restore";
        let mut split = repo(repo_id, "Split", None);
        split.last_svn_rev = 2;
        split.last_git_sha = SYNCED_GIT_SHA.into();
        split.last_sync_at = Some("2026-01-02T00:00:00Z".into());
        db.insert_repository(&split).unwrap();
        db.set_state(&format!("last_svn_rev_{repo_id}"), "3")
            .unwrap();
        assert!(matches!(
            resolve_repo_import_baseline(&db, repo_id).unwrap(),
            RepoImportBaseline::ReconciliationRequired {
                reason,
                ..
            } if reason == "conflicting_import_checkpoint"
        ));
        db.conn()
            .execute(
                "INSERT INTO commit_map (svn_rev, git_sha, direction, synced_at, svn_author, git_author, repo_id)
                 VALUES (1, 'abc', 'svn_to_git', 't', 'a', 'b', ?1)",
                [repo_id],
            )
            .unwrap();
        let RemovalAdvance::Cleanup { operation } =
            db.prepare_managed_remove(repo_id, "admin", "req").unwrap()
        else {
            panic!("expected cleanup");
        };
        crate::managed_remove::remove_owned_repo_tree(tempfile::tempdir().unwrap().path(), repo_id)
            .unwrap();
        db.complete_managed_remove(
            repo_id,
            &operation.id,
            &ManagedRemoveRemoteOutcome::untouched(),
        )
        .unwrap();

        let RestoreAdvance::Restored { repo: restored } =
            db.restore_managed_registration(repo_id).unwrap()
        else {
            panic!("expected restore");
        };
        assert_eq!(restored.last_svn_rev, 2);
        assert_eq!(restored.last_git_sha, SYNCED_GIT_SHA);
        assert_eq!(
            db.get_state(&format!("last_svn_rev_{repo_id}"))
                .unwrap()
                .as_deref(),
            Some("3")
        );
        assert!(matches!(
            resolve_repo_import_baseline(&db, repo_id).unwrap(),
            RepoImportBaseline::ReconciliationRequired {
                reason,
                ..
            } if reason == "conflicting_import_checkpoint"
        ));
    }

    #[test]
    fn restore_unproven_tombstone_cursor_does_not_adopt_baseline() {
        let db = setup();
        let repo_id = "unproven-restore";
        let mut unproven = repo(repo_id, "Unproven", None);
        unproven.last_svn_rev = 4;
        unproven.last_git_sha = SYNCED_GIT_SHA.into();
        db.insert_repository(&unproven).unwrap();
        db.conn()
            .execute(
                "INSERT INTO commit_map (svn_rev, git_sha, direction, synced_at, svn_author, git_author, repo_id)
                 VALUES (1, 'abc', 'svn_to_git', 't', 'a', 'b', ?1)",
                [repo_id],
            )
            .unwrap();
        let RemovalAdvance::Cleanup { operation } =
            db.prepare_managed_remove(repo_id, "admin", "req").unwrap()
        else {
            panic!("expected cleanup");
        };
        crate::managed_remove::remove_owned_repo_tree(tempfile::tempdir().unwrap().path(), repo_id)
            .unwrap();
        db.complete_managed_remove(
            repo_id,
            &operation.id,
            &ManagedRemoveRemoteOutcome::untouched(),
        )
        .unwrap();

        let RestoreAdvance::Restored { repo: restored } =
            db.restore_managed_registration(repo_id).unwrap()
        else {
            panic!("expected restore");
        };
        assert_eq!(restored.last_svn_rev, 0);
        assert!(restored.last_git_sha.is_empty());
        assert_eq!(
            db.get_state(&format!("last_svn_rev_{repo_id}")).unwrap(),
            None
        );
        assert_eq!(
            resolve_repo_import_baseline(&db, repo_id).unwrap(),
            RepoImportBaseline::Pending
        );
    }

    #[test]
    fn restore_missing_scoped_without_proof_stays_pending() {
        let db = setup();
        let repo_id = "missing-scoped";
        let mut row = repo(repo_id, "Missing scoped", None);
        row.last_svn_rev = 4;
        row.last_git_sha = SYNCED_GIT_SHA.into();
        db.insert_repository(&row).unwrap();
        assert_eq!(
            db.get_state(&format!("last_svn_rev_{repo_id}")).unwrap(),
            None
        );
        let RemovalAdvance::Cleanup { operation } =
            db.prepare_managed_remove(repo_id, "admin", "req").unwrap()
        else {
            panic!("expected cleanup");
        };
        crate::managed_remove::remove_owned_repo_tree(tempfile::tempdir().unwrap().path(), repo_id)
            .unwrap();
        db.complete_managed_remove(
            repo_id,
            &operation.id,
            &ManagedRemoveRemoteOutcome::untouched(),
        )
        .unwrap();

        let RestoreAdvance::Restored { repo: restored } =
            db.restore_managed_registration(repo_id).unwrap()
        else {
            panic!("expected restore");
        };
        assert_eq!(restored.last_svn_rev, 0);
        assert!(restored.last_git_sha.is_empty());
        assert_eq!(
            db.get_state(&format!("last_svn_rev_{repo_id}")).unwrap(),
            None
        );
        assert_eq!(
            resolve_repo_import_baseline(&db, repo_id).unwrap(),
            RepoImportBaseline::Pending
        );
    }

    #[test]
    fn remote_progress_survives_owned_cleanup_failure() {
        let db = setup();
        let repo_id = "remote-then-cleanup-fail";
        let r = repo(repo_id, "Remote fail", None);
        db.insert_repository(&r).unwrap();
        let data = tempfile::tempdir().unwrap();
        let repos_root = data.path().join("repos");
        std::fs::create_dir_all(&repos_root).unwrap();
        let real = data.path().join("real-tree");
        std::fs::create_dir_all(&real).unwrap();
        let owned = repos_root.join(repo_id);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &owned).unwrap();
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(&owned).unwrap();
            return;
        }

        let RemovalAdvance::Cleanup { operation } =
            db.prepare_managed_remove(repo_id, "admin", "req").unwrap()
        else {
            panic!("expected cleanup");
        };
        let remote = ManagedRemoveRemoteOutcome {
            remote_git: "deleted".into(),
            remote_svn: "untouched".into(),
        };
        db.record_managed_remove_remote_progress(repo_id, &operation.id, &remote)
            .unwrap();
        let cleanup = crate::managed_remove::remove_owned_repo_tree(data.path(), repo_id);
        let cleanup_err = cleanup.unwrap_err().to_string();
        assert!(!cleanup_err.is_empty());
        let failed = db
            .fail_managed_remove_with_remote(repo_id, &operation.id, &cleanup_err, Some(&remote))
            .unwrap();
        assert_eq!(failed.state, ManagedRemoveState::Failed);
        assert_eq!(failed.remote_git, "deleted");
        assert_eq!(failed.remote_svn, "untouched");
        assert!(db.get_repository(repo_id).unwrap().is_some());
    }

    #[test]
    fn record_remote_progress_does_not_downgrade_failed_to_untouched() {
        let db = setup();
        let repo_id = "retry-remote-failed";
        db.insert_repository(&repo(repo_id, "Retry failed", None))
            .unwrap();
        let RemovalAdvance::Cleanup { operation } =
            db.prepare_managed_remove(repo_id, "admin", "req").unwrap()
        else {
            panic!("expected cleanup");
        };
        let failed_remote = ManagedRemoveRemoteOutcome {
            remote_git: "failed".into(),
            remote_svn: "untouched".into(),
        };
        db.fail_managed_remove_with_remote(
            repo_id,
            &operation.id,
            "remote failed",
            Some(&failed_remote),
        )
        .unwrap();
        let untouched = ManagedRemoveRemoteOutcome {
            remote_git: "untouched".into(),
            remote_svn: "untouched".into(),
        };
        db.record_managed_remove_remote_progress(repo_id, &operation.id, &untouched)
            .unwrap();
        let loaded = db
            .managed_removal_operation(repo_id, &operation.id)
            .unwrap()
            .expect("operation");
        assert_eq!(loaded.remote_git, "failed");
        assert_eq!(loaded.remote_svn, "untouched");
    }

    #[test]
    fn retry_after_remote_deleted_does_not_downgrade_outcome() {
        let db = setup();
        let repo_id = "retry-remote-deleted";
        let r = repo(repo_id, "Retry", None);
        db.insert_repository(&r).unwrap();
        let RemovalAdvance::Cleanup { operation } =
            db.prepare_managed_remove(repo_id, "admin", "req").unwrap()
        else {
            panic!("expected cleanup");
        };
        let remote = ManagedRemoveRemoteOutcome {
            remote_git: "deleted".into(),
            remote_svn: "untouched".into(),
        };
        db.record_managed_remove_remote_progress(repo_id, &operation.id, &remote)
            .unwrap();
        let failed = db
            .fail_managed_remove_with_remote(
                repo_id,
                &operation.id,
                "cleanup failed",
                Some(&remote),
            )
            .unwrap();
        assert_eq!(failed.remote_git, "deleted");

        let RemovalAdvance::Cleanup { operation: retry } = db
            .prepare_managed_remove(repo_id, "admin", "req-retry")
            .unwrap()
        else {
            panic!("expected retry cleanup");
        };
        assert_eq!(retry.id, operation.id);
        assert_eq!(retry.remote_git, "deleted");

        let worse = ManagedRemoveRemoteOutcome {
            remote_git: "failed".into(),
            remote_svn: "untouched".into(),
        };
        let merged = db
            .fail_managed_remove_with_remote(repo_id, &retry.id, "would downgrade", Some(&worse))
            .unwrap();
        assert_eq!(merged.remote_git, "deleted");
    }

    #[test]
    fn managed_removal_operation_loads_document_by_id() {
        let db = setup();
        let repo_id = "op-by-id";
        db.insert_repository(&repo(repo_id, "Op", None)).unwrap();
        let RemovalAdvance::Cleanup { operation } =
            db.prepare_managed_remove(repo_id, "admin", "req").unwrap()
        else {
            panic!("expected cleanup");
        };
        db.fail_managed_remove(repo_id, &operation.id, "injected")
            .unwrap();
        let loaded = db
            .managed_removal_operation(repo_id, &operation.id)
            .unwrap()
            .expect("expected document");
        assert_eq!(loaded.id, operation.id);
        assert_eq!(loaded.state, ManagedRemoveState::Failed);
        assert!(db
            .managed_removal_operation(repo_id, "missing-op")
            .unwrap()
            .is_none());
    }

    #[test]
    fn record_remote_progress_merge_keeps_deleted_when_incoming_untouched() {
        let db = setup();
        let repo_id = "record-merge-deleted";
        db.insert_repository(&repo(repo_id, "Record merge", None))
            .unwrap();
        let RemovalAdvance::Cleanup { operation } =
            db.prepare_managed_remove(repo_id, "admin", "req").unwrap()
        else {
            panic!("expected cleanup");
        };
        db.record_managed_remove_remote_progress(
            repo_id,
            &operation.id,
            &ManagedRemoveRemoteOutcome {
                remote_git: "deleted".into(),
                remote_svn: "untouched".into(),
            },
        )
        .unwrap();
        db.record_managed_remove_remote_progress(
            repo_id,
            &operation.id,
            &ManagedRemoveRemoteOutcome::untouched(),
        )
        .unwrap();
        let op = db.managed_removal(repo_id).unwrap().unwrap();
        assert_eq!(op.remote_git, "deleted");
        assert_eq!(op.remote_svn, "untouched");
    }

    #[test]
    fn scoped_secret_capture_prefers_kv_revocation_over_stale_encrypted() {
        let db = setup();
        let repo_id = "revoke-over-enc";
        db.insert_repository(&repo(repo_id, "Revoke", None))
            .unwrap();
        let key = format!("secret_git_token_{repo_id}");
        db.set_state(&key, "").unwrap();
        let enc_key = crate::crypto::get_or_create_encryption_key(&db).unwrap();
        let (ct, nonce) = crate::crypto::encrypt_credential("stale-plain", &enc_key).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        db.conn()
            .execute(
                "INSERT INTO encrypted_secrets (key, ciphertext, nonce, updated_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![&key, ct, nonce, now],
            )
            .unwrap();
        let conn = db.conn();
        let snap = capture_one_scoped_secret(&conn, &key, &enc_key)
            .unwrap()
            .expect("expected snapshot");
        assert!(snap.revoked);
        assert!(snap.ciphertext.is_none());
    }

    #[test]
    fn restore_managed_registration_is_idempotent_and_disabled() {
        let db = setup();
        let r = repo("restore-me", "Restore", None);
        db.insert_repository(&r).unwrap();
        db.conn()
            .execute(
                "INSERT INTO commit_map (svn_rev, git_sha, direction, synced_at, svn_author, git_author, repo_id)
                 VALUES (1, 'abc', 'svn_to_git', 't', 'a', 'b', 'restore-me')",
                [],
            )
            .unwrap();
        let RemovalAdvance::Cleanup { operation } = db
            .prepare_managed_remove("restore-me", "admin", "req")
            .unwrap()
        else {
            panic!("expected cleanup");
        };
        crate::managed_remove::remove_owned_repo_tree(
            tempfile::tempdir().unwrap().path(),
            "restore-me",
        )
        .unwrap();
        db.complete_managed_remove(
            "restore-me",
            &operation.id,
            &ManagedRemoveRemoteOutcome::untouched(),
        )
        .unwrap();
        assert!(db.get_repository("restore-me").unwrap().is_none());
        let RestoreAdvance::Restored { repo: restored } =
            db.restore_managed_registration("restore-me").unwrap()
        else {
            panic!("expected restore");
        };
        assert!(!restored.enabled);
        assert_eq!(restored.name, "Restore");
        assert!(db.removal_tombstone("restore-me").unwrap().is_none());
        let again = db.restore_managed_registration("restore-me").unwrap();
        assert!(matches!(again, RestoreAdvance::AlreadyListed { .. }));
    }

    #[test]
    fn restore_rejects_while_removal_in_progress() {
        let db = setup();
        let r = repo("busy-restore", "Busy", None);
        db.insert_repository(&r).unwrap();
        db.create_import_operation("busy-restore", "admin", "imp", "fp")
            .unwrap();
        match db
            .prepare_managed_remove("busy-restore", "admin", "req")
            .unwrap()
        {
            RemovalAdvance::Waiting { .. } => {}
            other => panic!("expected waiting, got {other:?}"),
        };
        assert!(removal_in_progress(&db.conn(), "busy-restore").unwrap());
        let err = db
            .restore_managed_registration("busy-restore")
            .unwrap_err()
            .to_string();
        assert!(err.contains("in progress"), "{err}");
        let import = db.active_import_operation("busy-restore").unwrap().unwrap();
        db.finish_import_operation(
            "busy-restore",
            &import.id,
            ImportOperationState::Cancelled,
            "cancel",
        )
        .unwrap();
    }
}

/// Shared only by the two actual-reader unit-test tails. Completion is obtained
/// by the real producer after physical owned-path cleanup, never by setting a
/// terminal flag in fabricated JSON.
#[cfg(test)]
pub(crate) async fn native_completed_reader_fixture(
    version: u8,
) -> (Database, ManagedRemoveOperation, tempfile::TempDir) {
    let db = Database::in_memory().unwrap();
    db.initialize().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let id = format!("reader-{}", Uuid::new_v4());
    db.insert_repository(&tests::repo(&id, "Native reader fixture", None))
        .unwrap();
    let owned = tmp.path().join("repos").join(&id);
    std::fs::create_dir_all(&owned).unwrap();
    std::fs::write(owned.join("owned.txt"), "native cleanup fixture\n").unwrap();
    let done = if version == 2 {
        let plan = crate::managed_remove::reviewed::capture(
            &db,
            tmp.path(),
            &id,
            "reader-fixture",
            RemovalChoices::default(),
        )
        .await
        .unwrap();
        let op = crate::managed_remove::reviewed::begin(
            &db,
            tmp.path(),
            &id,
            "reader-fixture",
            RemovalChoices::default(),
            &plan.approval_digest,
            "reader-request",
        )
        .await
        .unwrap();
        crate::managed_remove::reviewed::run(&db, tmp.path(), &id, "reader-fixture", &op.id)
            .await
            .unwrap()
    } else {
        assert_eq!(version, 1);
        let RemovalAdvance::Cleanup { operation } = db
            .prepare_managed_remove(&id, "reader-fixture", "reader-request")
            .unwrap()
        else {
            panic!("quiet native v1 fixture")
        };
        crate::managed_remove::remove_owned_repo_tree(tmp.path(), &id).unwrap();
        db.complete_managed_remove(&id, &operation.id, &ManagedRemoveRemoteOutcome::untouched())
            .unwrap()
    };
    assert_eq!(done.state, ManagedRemoveState::Completed);
    assert!(!owned.exists());
    assert!(db.get_repository(&id).unwrap().is_none());
    (db, done, tmp)
}

#[cfg(test)]
pub(crate) fn reader_fixture_snapshot(conn: &Connection) -> Vec<(String, String, String)> {
    let mut stmt = conn
        .prepare("SELECT key,value,updated_at FROM kv_state ORDER BY key")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}
