//! Durable two-scope journal for the bounded refresh execution caller.
//!
//! This storage component does not authorize an API request or prove a remote
//! result. The execution caller must authenticate approval, prove live pins and
//! credentials, and use the independent publication observers. Admission must
//! also own the sorted process busy slots. Until every writer honors the guards
//! here, the execution API remains unavailable.
//!
//! Intent survives a lost remote response. An uncertain outcome retains both
//! holds; neither a dropped busy guard nor an absence observation releases them.

use std::collections::BTreeMap;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::Database;
use crate::errors::DatabaseError;
use crate::history_inspect::is_full_git_oid;
use crate::pair_refresh::preparation::PreparedCleanChildGit;
use crate::pair_refresh::publication::PinnedPushPolicy;
use crate::pair_refresh::svn_observation::SvnRefreshPublicationReceipt;
use crate::pair_refresh::svn_preparation::PreparedCleanChildSvn;

const PREFIX: &str = "pair_refresh_execution_v2:";
const FAMILY: &str = "pair_refresh_execution_";
const LOCAL_HOLD_PREFIX: &str = "pair_refresh_local_hold:";

#[path = "pair_refresh_authenticated.rs"]
mod authenticated;

pub(crate) use authenticated::approval_digest as authenticated_approval_digest;
pub(crate) use authenticated::noop_approval_digest as authenticated_noop_approval_digest;
pub(crate) use authenticated::VerifiedRecoveryCandidate;

#[derive(PartialEq, Eq)]
enum AdmissionValidation {
    Storage,
    Credentials,
    RegisteredSources,
}

fn refused(detail: &str) -> DatabaseError {
    DatabaseError::Other(format!("pair refresh journal: {detail}"))
}

fn key(kind: &str, id: &str) -> String {
    format!("{PREFIX}{kind}:{id}")
}

fn operation_key(version: u8, kind: &str, id: &str) -> String {
    format!("pair_refresh_execution_v{version}:{kind}:{id}")
}

fn operation_request_key(op: &PairRefreshOperation) -> Result<String, DatabaseError> {
    Ok(operation_key(
        op.version,
        "request",
        &digest(&(&op.initiator_id, &op.request_id, &op.pins.child.scope_uuid))?,
    ))
}

fn read(tx: &Connection, key: &str) -> Result<Option<String>, DatabaseError> {
    Ok(tx
        .query_row("SELECT value FROM kv_state WHERE key=?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

fn write(tx: &Connection, key: &str, value: &str) -> Result<(), DatabaseError> {
    tx.execute(
        "INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,?3)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",
        params![key, value, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

fn digest(value: &impl Serialize) -> Result<String, DatabaseError> {
    Ok(hex::encode(Sha256::digest(
        serde_json::to_vec(value).map_err(|error| refused(&error.to_string()))?,
    )))
}

fn full_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn canonical_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

/// A registration incarnation and its independently pinned echo counter.
/// The scope UUID, rather than the human ID or echo counter, identifies the
/// registration. Configuration and checkpoint drift invalidate this snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshRegistrationPin {
    pub repo_id: String,
    pub scope_uuid: String,
    pub configuration_digest: String,
    pub echo_generation: i64,
    pub last_git_sha: String,
    pub last_svn_rev: i64,
    pub scoped_git_checkpoint: Option<String>,
    pub scoped_svn_checkpoint: Option<String>,
}

/// Capture an already established durable identity. Never synthesize a UUID or
/// adopt a legacy human-ID checkpoint while admitting a refresh.
pub fn capture_refresh_registration(
    tx: &Connection,
    repo_id: &str,
) -> Result<RefreshRegistrationPin, DatabaseError> {
    let (scope, configuration, last_git_sha, last_svn_rev): (Option<String>, String, String, i64) =
        tx.query_row(
            "SELECT scope_uuid,json_object(
                'id',id,'parent_id',parent_id,'svn_url',svn_url,'svn_branch',svn_branch,
                'svn_username',svn_username,'git_provider',git_provider,'git_api_url',git_api_url,
                'git_repo',git_repo,'git_branch',git_branch,'sync_mode',sync_mode,
                'poll_interval_secs',poll_interval_secs,'lfs_threshold_mb',lfs_threshold_mb,
                'auto_merge',auto_merge,'enabled',enabled,'allowed_paths',allowed_paths,
                'blocked_patterns',blocked_patterns),last_git_sha,last_svn_rev
             FROM repositories WHERE id=?1",
            [repo_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .ok_or_else(|| refused("registration is missing"))?;
    let scope_uuid = scope
        .filter(|id| canonical_uuid(id))
        .ok_or_else(|| refused("registration lacks a canonical durable scope UUID"))?;
    let echo_raw = read(
        tx,
        &super::repo_scope_identity::repo_echo_generation_kv_key(&scope_uuid),
    )?;
    let echo_generation = match echo_raw {
        None => 1,
        Some(raw) => raw
            .parse::<i64>()
            .ok()
            .filter(|value| *value > 0 && value.to_string() == raw)
            .ok_or_else(|| refused("echo generation is corrupt"))?,
    };
    let scoped_git_checkpoint = read(
        tx,
        &super::repo_scope_identity::last_git_sha_kv_key(&scope_uuid),
    )?;
    let scoped_svn_checkpoint = read(tx, &format!("last_svn_rev_{repo_id}"))?;
    if scoped_git_checkpoint
        .as_deref()
        .is_some_and(|value| value != last_git_sha)
        || (!last_git_sha.is_empty() && scoped_git_checkpoint.is_none())
        || scoped_svn_checkpoint
            .as_deref()
            .is_some_and(|value| value != last_svn_rev.to_string())
        || (last_svn_rev > 0 && scoped_svn_checkpoint.is_none())
    {
        return Err(refused(
            "column and scoped checkpoint copies differ or are missing",
        ));
    }
    Ok(RefreshRegistrationPin {
        repo_id: repo_id.into(),
        scoped_git_checkpoint,
        scoped_svn_checkpoint,
        scope_uuid,
        configuration_digest: digest(&configuration)?,
        echo_generation,
        last_git_sha,
        last_svn_rev,
    })
}

/// Complete durable preparation evidence. No raw credential is stored here.
/// `credential_context_digest` is an authenticated caller's revision/context
/// pin, not permission to use or revive a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshJobPins {
    pub child: RefreshRegistrationPin,
    pub parent: RefreshRegistrationPin,
    pub git: PreparedCleanChildGit,
    pub svn: PreparedCleanChildSvn,
    pub git_remote_url: String,
    pub git_branch: String,
    pub transport_policy: PinnedPushPolicy,
    pub credential_context_digest: String,
}

impl RefreshJobPins {
    pub fn approval_digest(&self) -> Result<String, DatabaseError> {
        digest(&(2_u8, "update_pair_from_parent", self))
    }

    fn validate(&self) -> Result<(), DatabaseError> {
        crate::pair_refresh::lineage::validate_stored_refresh_proof(&self.svn.pins.lineage)
            .map_err(|_| refused("missing or contradictory stored lineage proof"))?;
        let lineage = &self.svn.pins.lineage.pins;
        let expected_mergeinfo = crate::pair_refresh::svn_preparation::expected_refresh_mergeinfo(
            &lineage.child.parent_path,
            lineage.child.parent_baseline_revision,
            lineage.parent_revision,
            self.svn.pins.previous_mergeinfo.as_deref(),
        )
        .map_err(|_| refused("invalid stored mergeinfo range"))?;
        if self.svn.mergeinfo != expected_mergeinfo {
            return Err(refused("stored mergeinfo differs from the approved range"));
        }
        let child = &self.child;
        let parent = &self.parent;
        let svn = &self.svn.pins.lineage.pins;
        let copy = &self.svn.pins.lineage.child_copy;
        if child.repo_id.is_empty()
            || parent.repo_id.is_empty()
            || child.repo_id == parent.repo_id
            || !canonical_uuid(&child.scope_uuid)
            || !canonical_uuid(&parent.scope_uuid)
            || child.scope_uuid == parent.scope_uuid
            || !full_digest(&child.configuration_digest)
            || !full_digest(&parent.configuration_digest)
            || !full_digest(&self.credential_context_digest)
            || child.echo_generation < 1
            || parent.echo_generation < 1
            || child.last_svn_rev < 1
            || parent.last_svn_rev < 1
            || child.scoped_git_checkpoint.as_deref() != Some(child.last_git_sha.as_str())
            || parent.scoped_git_checkpoint.as_deref() != Some(parent.last_git_sha.as_str())
            || child.scoped_svn_checkpoint.as_deref()
                != Some(child.last_svn_rev.to_string().as_str())
            || parent.scoped_svn_checkpoint.as_deref()
                != Some(parent.last_svn_rev.to_string().as_str())
            || !is_full_git_oid(&child.last_git_sha)
            || !is_full_git_oid(&parent.last_git_sha)
            || self.git.operation_id.is_nil()
            || self.git.operation_id != self.svn.operation_id
            || self.git.prepared_at < 0
            || self.git.parent_advance_commits == 0
            || !is_full_git_oid(&self.git.prepared_sha)
            || !is_full_git_oid(&self.git.tree_sha)
            || !is_full_git_oid(&self.git.pins.parent_baseline_tip)
            || self.git.prepared_sha == child.last_git_sha
            || self.git.pins.child_tip != child.last_git_sha
            || self.git.pins.parent_tip != parent.last_git_sha
            || self.git.tree_sha != self.svn.result_git_tree
            || self.git.tree_sha != self.svn.pins.parent_git_tree
            || svn.child.child_mapping_revision != child.last_svn_rev
            || svn.child.child_revision != child.last_svn_rev
            || svn.parent_revision != parent.last_svn_rev
            || svn.parent_revision <= svn.child.parent_baseline_revision
            || copy.repository_uuid != svn.child.repository_uuid
            || copy.child_path != svn.child.child_path
            || copy.parent_path != svn.child.parent_path
            || copy.inspected_revision != svn.child.child_revision
            || copy.created_revision < 1
            || copy.created_revision > svn.child.child_revision
            || self
                .svn
                .result_properties
                .get("")
                .and_then(|props| props.get("svn:mergeinfo"))
                != Some(&self.svn.mergeinfo)
            || self.git_branch.is_empty()
            || !git2::Reference::is_valid_name(&format!("refs/heads/{}", self.git_branch))
            || self.svn.working_copy.as_os_str().is_empty()
        {
            return Err(refused("invalid or inconsistent preparation pins"));
        }
        let endpoint = crate::pair_refresh::publication::canonical_url(&self.git_remote_url)
            .map_err(|_| refused("invalid Git endpoint"))?;
        let scheme = match self.transport_policy {
            PinnedPushPolicy::GitProtocolV1 => "git",
            PinnedPushPolicy::SmartHttpV1 => "https",
        };
        if endpoint.scheme() != scheme {
            return Err(refused("endpoint differs from pinned transport policy"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairRefreshPhase {
    Prepared,
    SvnIntent,
    SvnObserved,
    GitIntent,
    GitObserved,
    Completed,
    CancelledBeforePublication,
}

impl PairRefreshPhase {
    fn holds_scopes(self) -> bool {
        !matches!(self, Self::Completed | Self::CancelledBeforePublication)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairRefreshOperation {
    pub version: u8,
    pub id: Uuid,
    pub initiator_id: String,
    pub request_id: String,
    pub approval_digest: String,
    pub admitted_writer_epoch: u64,
    pub created_at: String,
    pub updated_at: String,
    pub pins: RefreshJobPins,
    pub phase: PairRefreshPhase,
    pub svn_receipt: Option<SvnRefreshPublicationReceipt>,
    pub git_receipt_sha: Option<String>,
    /// An uncertainty diagnostic preserves the publication phase and both holds.
    pub reconciliation_detail: Option<String>,
}

fn request_key(initiator: &str, request: &str, child_scope: &str) -> Result<String, DatabaseError> {
    Ok(key("request", &digest(&(initiator, request, child_scope))?))
}

fn validate_svn_receipt(
    op: &PairRefreshOperation,
    receipt: &SvnRefreshPublicationReceipt,
) -> Result<(), DatabaseError> {
    let prepared = &op.pins.svn;
    let mut expected_copy = prepared.pins.lineage.child_copy.clone();
    expected_copy.inspected_revision = receipt.revision;
    if receipt.operation_id != op.id
        || receipt.revision <= op.pins.child.last_svn_rev
        || receipt.child_url != prepared.pins.lineage.pins.child_url
        || receipt.child_copy != expected_copy
        || receipt.git_tree != op.pins.git.tree_sha
        || receipt.mergeinfo != prepared.mergeinfo
        || receipt.properties != prepared.result_properties
    {
        return Err(refused("SVN receipt differs from durable intent"));
    }
    Ok(())
}

fn validate(op: &PairRefreshOperation) -> Result<(), DatabaseError> {
    op.pins.validate()?;
    if !matches!(op.version, 2 | 3)
        || op.id != op.pins.git.operation_id
        || op.initiator_id.is_empty()
        || op.request_id.is_empty()
        || op.request_id.len() > 256
        || op.admitted_writer_epoch == 0
        || (op.version == 2 && op.approval_digest != op.pins.approval_digest()?)
        || !full_digest(&op.approval_digest)
        || chrono::DateTime::parse_from_rfc3339(&op.created_at).is_err()
        || chrono::DateTime::parse_from_rfc3339(&op.updated_at).is_err()
    {
        return Err(refused("invalid operation document"));
    }
    let needs_svn = matches!(
        op.phase,
        PairRefreshPhase::SvnObserved
            | PairRefreshPhase::GitIntent
            | PairRefreshPhase::GitObserved
            | PairRefreshPhase::Completed
    );
    let needs_git = matches!(
        op.phase,
        PairRefreshPhase::GitObserved | PairRefreshPhase::Completed
    );
    if needs_svn != op.svn_receipt.is_some()
        || needs_git != op.git_receipt_sha.is_some()
        || op
            .git_receipt_sha
            .as_ref()
            .is_some_and(|sha| sha != &op.pins.git.prepared_sha)
        || (!op.phase.holds_scopes() && op.reconciliation_detail.is_some())
        || op
            .reconciliation_detail
            .as_ref()
            .is_some_and(|detail| detail.is_empty())
    {
        return Err(refused(
            "receipt or hold state differs from publication phase",
        ));
    }
    if let Some(receipt) = &op.svn_receipt {
        validate_svn_receipt(op, receipt)?;
    }
    Ok(())
}

fn parse(raw: &str) -> Result<PairRefreshOperation, DatabaseError> {
    let op: PairRefreshOperation =
        serde_json::from_str(raw).map_err(|_| refused("corrupt operation document"))?;
    validate(&op)?;
    // Documents are emitted canonically. Refuse unknown nested fields, duplicate
    // keys or ambiguous alternate encodings rather than dropping evidence.
    if serde_json::to_string(&op).map_err(|error| refused(&error.to_string()))? != raw {
        return Err(refused("noncanonical operation document"));
    }
    Ok(op)
}

fn write_op(tx: &Connection, op: &PairRefreshOperation) -> Result<(), DatabaseError> {
    if op.version != 2 {
        return Err(refused(
            "legacy mutation cannot write authenticated operation",
        ));
    }
    validate(op)?;
    write(
        tx,
        &key("document", &op.id.to_string()),
        &serde_json::to_string(op).map_err(|error| refused(&error.to_string()))?,
    )
}

/// The initial copy is the first baseline. A later baseline needs the exact
/// completed child receipt, not caller-supplied mergeinfo or equal file bytes.
fn require_baseline_provenance(
    pins: &RefreshJobPins,
    operations: &[PairRefreshOperation],
) -> Result<(), DatabaseError> {
    let lineage = &pins.svn.pins.lineage;
    let baseline = lineage.pins.child.parent_baseline_revision;
    let mut candidates = operations.iter().filter(|op| {
        op.phase == PairRefreshPhase::Completed
            && op.pins.child.scope_uuid == pins.child.scope_uuid
            && (op.pins.git.prepared_sha == pins.child.last_git_sha
                || op
                    .svn_receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.revision == pins.child.last_svn_rev))
    });
    let Some(prior) = candidates.next() else {
        return if pins.svn.pins.previous_mergeinfo.is_none()
            && lineage.child_copy.copy_from_revision == baseline
        {
            Ok(())
        } else {
            Err(refused(
                "advanced baseline lacks a completed refresh receipt",
            ))
        };
    };
    if candidates.next().is_some() {
        return Err(refused("ambiguous completed child receipt"));
    }
    let receipt = prior
        .svn_receipt
        .as_ref()
        .ok_or_else(|| refused("completed child receipt is missing"))?;
    if prior.pins.git.prepared_sha != pins.child.last_git_sha
        || receipt.revision != pins.child.last_svn_rev
    {
        return Err(refused(
            "child checkpoints partially match a completed receipt",
        ));
    }
    let same_registration = |a: &RefreshRegistrationPin, b: &RefreshRegistrationPin| {
        a.repo_id == b.repo_id
            && a.scope_uuid == b.scope_uuid
            && a.configuration_digest == b.configuration_digest
            && a.echo_generation == b.echo_generation
    };
    let mut expected_copy = receipt.child_copy.clone();
    expected_copy.inspected_revision = lineage.child_copy.inspected_revision;
    let prior_lineage = &prior.pins.svn.pins.lineage;
    if prior.id == pins.git.operation_id
        || !same_registration(&prior.pins.child, &pins.child)
        || !same_registration(&prior.pins.parent, &pins.parent)
        || pins.git.pins.parent_baseline_tip != prior.pins.parent.last_git_sha
        || baseline != prior.pins.parent.last_svn_rev
        || pins.svn.pins.baseline_git_tree != receipt.git_tree
        || pins.svn.pins.previous_mergeinfo.as_ref() != Some(&receipt.mergeinfo)
        || lineage.child_copy != expected_copy
        || lineage.parent_originating_revision != prior_lineage.parent_originating_revision
        || lineage.pins.repository_root_url != prior_lineage.pins.repository_root_url
        || lineage.pins.child_url != prior_lineage.pins.child_url
        || lineage.pins.parent_url != prior_lineage.pins.parent_url
        || pins.git_remote_url != prior.pins.git_remote_url
        || pins.git_branch != prior.pins.git_branch
        || pins.transport_policy != prior.pins.transport_policy
    {
        return Err(refused(
            "advanced baseline differs from completed refresh evidence",
        ));
    }
    Ok(())
}

/// Validate the complete journal/hold relationship, including orphan documents
/// or pointers. Unknown versions and corrupt evidence fail closed for every
/// writer, even when the damaged entry mentions another repository.
fn journal(tx: &Connection) -> Result<Vec<PairRefreshOperation>, DatabaseError> {
    let mut query =
        tx.prepare("SELECT key,value FROM kv_state WHERE substr(key,1,?1)=?2 ORDER BY key")?;
    let rows = query
        .query_map(params![FAMILY.len(), FAMILY], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let mut operations = Vec::new();
    let mut expected = BTreeMap::new();
    let mut requests = std::collections::BTreeSet::new();
    let mut held_scopes = std::collections::BTreeSet::new();
    for (name, raw) in &rows {
        if [2, 3]
            .iter()
            .any(|version| name.starts_with(&operation_key(*version, "document", "")))
        {
            let op = parse(raw)?;
            if name != &operation_key(op.version, "document", &op.id.to_string())
                || operations
                    .iter()
                    .any(|prior: &PairRefreshOperation| prior.id == op.id)
            {
                return Err(refused("document key differs from operation identity"));
            }
            expected.insert(name.clone(), raw.clone());
            if !requests.insert((
                op.initiator_id.clone(),
                op.request_id.clone(),
                op.pins.child.scope_uuid.clone(),
            )) {
                return Err(refused("duplicate request ownership"));
            }
            expected.insert(operation_request_key(&op)?, op.id.to_string());
            if op.version == 3 {
                let name = operation_key(3, "authority", &op.id.to_string());
                let raw = rows
                    .get(&name)
                    .ok_or_else(|| refused("authenticated authority is missing"))?;
                authenticated::verify(tx, &op, raw)?;
                expected.insert(name, raw.clone());
            }
            if op.phase.holds_scopes() {
                for scope in [&op.pins.child.scope_uuid, &op.pins.parent.scope_uuid] {
                    if !held_scopes.insert(scope.to_owned()) {
                        return Err(refused("duplicate durable scope ownership"));
                    }
                    expected.insert(operation_key(op.version, "hold", scope), op.id.to_string());
                }
            }
            operations.push(op);
        }
    }
    if rows != expected {
        return Err(refused(
            "unknown journal version, orphan or missing hold/request pointer",
        ));
    }
    authenticated::require_key_matches_journal(tx, &operations)?;
    let mut completed_receipts = std::collections::BTreeSet::new();
    for op in &operations {
        if op.phase == PairRefreshPhase::Completed {
            let receipt = op
                .svn_receipt
                .as_ref()
                .ok_or_else(|| refused("completed child receipt is missing"))?;
            if !completed_receipts.insert((
                &op.pins.child.scope_uuid,
                &op.pins.git.prepared_sha,
                receipt.revision,
            )) {
                return Err(refused("duplicate completed child receipt"));
            }
        }
        require_baseline_provenance(&op.pins, &operations)?;
    }
    Ok(operations)
}

/// Shared guard for all production writer entrances. A global writer without a
/// registered repository ID refuses while any refresh owns either scope.
pub(crate) fn require_no_versioned_pair_refresh_hold(
    tx: &Connection,
    repo_id: Option<&str>,
) -> Result<(), DatabaseError> {
    let held = journal(tx)?.into_iter().any(|op| {
        op.phase.holds_scopes()
            && (op.version == 3
                || repo_id
                    .is_none_or(|id| id == op.pins.child.repo_id || id == op.pins.parent.repo_id))
    });
    if held {
        return Err(refused("a durable pair refresh owns this writer scope"));
    }
    Ok(())
}

pub fn require_no_pair_refresh_hold(
    tx: &Connection,
    repo_id: Option<&str>,
) -> Result<(), DatabaseError> {
    require_no_versioned_pair_refresh_hold(tx, repo_id)?;
    if local_hold_blocks(tx, repo_id)? {
        return Err(refused("a durable pair refresh owns this writer scope"));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct LocalHold {
    child: String,
    parent: String,
    request_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    operation_id: String,
}

fn local_holds(tx: &Connection) -> Result<Vec<LocalHold>, DatabaseError> {
    let mut stmt =
        tx.prepare("SELECT value FROM kv_state WHERE substr(key, 1, ?1) = ?2 ORDER BY key")?;
    let rows = stmt.query_map(params![LOCAL_HOLD_PREFIX.len(), LOCAL_HOLD_PREFIX], |row| {
        row.get::<_, String>(0)
    })?;
    let mut holds = Vec::new();
    for row in rows {
        let raw = row?;
        let hold: LocalHold = serde_json::from_str(&raw)
            .map_err(|_| refused("durable local reservation is unreadable"))?;
        holds.push(hold);
    }
    Ok(holds)
}

fn local_hold_blocks(tx: &Connection, repo_id: Option<&str>) -> Result<bool, DatabaseError> {
    Ok(local_holds(tx)?
        .into_iter()
        .any(|hold| repo_id.is_none_or(|id| id == hold.child || id == hold.parent)))
}

/// The request that owns the local reservation may continue. Every other
/// request that overlaps either repository is refused.
pub(crate) fn require_no_foreign_local_hold(
    tx: &Connection,
    child: &str,
    parent: &str,
    request_id: &str,
) -> Result<(), DatabaseError> {
    for hold in local_holds(tx)? {
        let same_owner =
            hold.request_id == request_id && hold.child == child && hold.parent == parent;
        let overlaps = hold.child == child
            || hold.parent == child
            || hold.child == parent
            || hold.parent == parent;
        if overlaps && !same_owner {
            return Err(refused("a durable pair refresh owns this writer scope"));
        }
    }
    Ok(())
}

/// Keep a released lease from reusing an epoch while an authenticated refresh
/// still owns durable scopes. Completed history and legacy clean release keep
/// their established epoch behavior.
pub(crate) fn authenticated_refresh_epoch_floor(tx: &Connection) -> Result<u64, DatabaseError> {
    let mut floor = 0;
    for operation in journal(tx)? {
        if operation.version == 3 && operation.phase.holds_scopes() {
            floor = floor.max(authenticated::effective_writer_epoch(tx, &operation)?);
        }
    }
    Ok(floor)
}

/// Ordinary startup must not mutate retained authenticated work before native
/// recovery. This read also rejects corrupt/orphan execution evidence. Legacy
/// databases without the journal table remain eligible for ordinary migration.
pub(crate) fn require_no_authenticated_startup_hold(tx: &Connection) -> Result<(), DatabaseError> {
    let has_kv: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='kv_state')",
        [],
        |row| row.get(0),
    )?;
    if !has_kv {
        return Ok(());
    }
    let has_evidence: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM kv_state WHERE substr(key,1,?1)=?2)",
        params![FAMILY.len(), FAMILY],
        |row| row.get(0),
    )?;
    if has_evidence
        && journal(tx)?
            .iter()
            .any(|op| op.version == 3 && op.phase.holds_scopes())
    {
        return Err(refused(
            "ordinary startup refuses a retained authenticated job; use pair-refresh recovery",
        ));
    }
    Ok(())
}

/// Existing personal-mode journals have no managed registration identity and
/// must be treated as global writers for refresh exclusion.
pub fn require_no_pair_refresh_hold_for_writer(
    tx: &Connection,
    repo_id: &str,
) -> Result<(), DatabaseError> {
    let scope = (repo_id != super::personal_scope::PERSONAL_SCOPE_KEY).then_some(repo_id);
    require_no_pair_refresh_hold(tx, scope)
}

/// Registration and credential mutations must also exclude ancestors of either
/// held registration. Changing an ancestor can change inherited credentials or
/// their resolution chain even when it has no refresh hold of its own.
pub fn require_no_pair_refresh_registration_mutation(
    tx: &Connection,
    repo_id: &str,
) -> Result<(), DatabaseError> {
    for op in journal(tx)? {
        if !op.phase.holds_scopes() {
            continue;
        }
        if op.version == 3 {
            return Err(refused(
                "an authenticated pair refresh owns the global writer barrier",
            ));
        }
        for pin in [&op.pins.child, &op.pins.parent] {
            let mut current = Some(pin.repo_id.clone());
            let mut seen = std::collections::BTreeSet::new();
            while let Some(id) = current {
                if !seen.insert(id.clone()) {
                    return Err(refused("held registration has a cyclic ancestry"));
                }
                if id == repo_id {
                    return Err(refused(
                        "a durable pair refresh owns this registration chain",
                    ));
                }
                current = tx
                    .query_row(
                        "SELECT parent_id FROM repositories WHERE id=?1",
                        [&id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .ok_or_else(|| refused("held registration ancestry is missing"))?;
            }
        }
    }
    Ok(())
}

/// Classify credential state writes. Generic KV is also used by internal
/// diagnostics and fault injection; typed checkpoint writers have their own
/// transaction guards. The caller must retain the transaction
/// containing this read through its mutation, so admission cannot race it.
pub fn require_no_pair_refresh_state_mutation(
    tx: &Connection,
    state_key: &str,
) -> Result<(), DatabaseError> {
    for prefix in [
        "secret_git_token",
        "secret_svn_password",
        "git_token",
        "svn_password",
    ] {
        if state_key == prefix {
            return require_no_pair_refresh_hold(tx, None);
        }
        if let Some(id) = state_key.strip_prefix(&format!("{prefix}_")) {
            return require_no_pair_refresh_registration_mutation(tx, id);
        }
    }
    if matches!(
        state_key,
        "encryption_key" | "last_git_hash" | "last_svn_rev"
    ) || state_key == super::repo_scope_identity::LEGACY_REPO_ID_KV_READS_KEY
    {
        return require_no_pair_refresh_hold(tx, None);
    }
    Ok(())
}

fn require_pins_current(tx: &Connection, pins: &RefreshJobPins) -> Result<(), DatabaseError> {
    for pin in [&pins.child, &pins.parent] {
        if capture_refresh_registration(tx, &pin.repo_id)? != *pin {
            return Err(refused(
                "registration, configuration, echo generation or checkpoint drift",
            ));
        }
    }
    let parent: Option<String> = tx.query_row(
        "SELECT parent_id FROM repositories WHERE id=?1",
        [&pins.child.repo_id],
        |row| row.get(0),
    )?;
    if parent.as_deref() != Some(&pins.parent.repo_id) {
        return Err(refused("child no longer belongs to the pinned parent"));
    }
    Ok(())
}

fn require_credentials_current(
    tx: &Connection,
    pins: &RefreshJobPins,
) -> Result<super::pair_refresh_credentials::RefreshCredentials, DatabaseError> {
    use subtle::ConstantTimeEq;
    let credentials = super::pair_refresh_credentials::resolve_refresh_credentials(
        tx,
        &pins.child.repo_id,
        &pins.parent.repo_id,
    )?;
    if !bool::from(
        credentials
            .context_digest()
            .as_bytes()
            .ct_eq(pins.credential_context_digest.as_bytes()),
    ) {
        return Err(refused("credential context differs from approval"));
    }
    Ok(credentials)
}

fn require_execution_conflicts_quiet(
    tx: &Connection,
    pins: &RefreshJobPins,
) -> Result<(), DatabaseError> {
    let blocking: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM conflicts WHERE status NOT IN ('resolved','dismissed') AND
         (repo_id IS NULL OR repo_id='' OR repo_id=?1 OR repo_id=?2 OR repo_id=?3 OR repo_id=?4))",
        params![
            pins.child.repo_id,
            pins.parent.repo_id,
            super::personal_scope::PERSONAL_SCOPE_KEY,
            super::personal_scope::LEGACY_PERSONAL_REPO_ID
        ],
        |row| row.get(0),
    )?;
    if blocking {
        return Err(refused("unresolved conflict prevents execution"));
    }
    Ok(())
}

fn require_other_journals_quiet(tx: &Connection, repo_id: &str) -> Result<(), DatabaseError> {
    for prefix in [
        "import_operation_v1",
        "git_to_svn_commit_v1",
        "svn_to_git_push_v1",
        "team_cycle_mapping_v1",
        "late_pair_publish_v1",
        "managed_remove_v1",
    ] {
        if read(tx, &format!("{prefix}:active:{repo_id}"))?.is_some() {
            return Err(refused("another operation owns the repository"));
        }
        if let Some(id) = read(tx, &format!("{prefix}:latest:{repo_id}"))? {
            let raw = read(tx, &format!("{prefix}:document:{id}"))?
                .ok_or_else(|| refused("another journal's latest document is missing"))?;
            macro_rules! completed {
                ($module:ident, $document:ident, $owner:ident, $kind:expr) => {{
                    let op: super::$module::$document = serde_json::from_str(&raw)
                        .map_err(|_| refused("another journal's latest document is corrupt"))?;
                    op.version == 1
                        && op.id == id
                        && op.$owner == repo_id
                        && $kind.contains(&op.operation_type.as_str())
                        && serde_json::to_value(&op.state)
                            .map_err(|_| refused("invalid prior operation state"))?
                            == "completed"
                }};
            }
            let completed = match prefix {
                "import_operation_v1" => completed!(
                    import_operations,
                    ImportOperation,
                    repo_id,
                    ["full_import", "snapshot_import"]
                ),
                "git_to_svn_commit_v1" => completed!(
                    svn_commit_operations,
                    SvnCommitOperation,
                    repo_id,
                    ["git_to_svn_commit"]
                ),
                "svn_to_git_push_v1" => completed!(
                    git_push_operations,
                    GitPushOperation,
                    repo_id,
                    ["svn_to_git_push"]
                ),
                "team_cycle_mapping_v1" => completed!(
                    team_cycle_mapping_operations,
                    TeamCycleMappingOperation,
                    repo_id,
                    ["team_cycle_mapping"]
                ),
                "late_pair_publish_v1" => {
                    super::late_pair_publish_operations::completed_for_foreign_journal(
                        &raw, &id, repo_id,
                    )?
                }
                "managed_remove_v1" => {
                    super::managed_remove::completed_for_foreign_journal(&raw, &id, repo_id)?
                }
                _ => return Err(refused("unsupported competing journal")),
            };
            if !completed {
                return Err(refused(
                    "another journal has an unfinished or uncertain latest operation",
                ));
            }
        }
    }
    if super::managed_remove::new_work_blocked(tx, repo_id)? {
        return Err(refused("managed removal owns the repository"));
    }
    Ok(())
}

fn lookup_operation(
    tx: &Connection,
    operation_id: Uuid,
) -> Result<PairRefreshOperation, DatabaseError> {
    journal(tx)?
        .into_iter()
        .find(|op| op.id == operation_id)
        .ok_or_else(|| refused("operation not found"))
}

fn owned_operation(
    tx: &Connection,
    operation_id: Uuid,
) -> Result<PairRefreshOperation, DatabaseError> {
    let op = lookup_operation(tx, operation_id)?;
    if op.version != 2 {
        return Err(refused(
            "authenticated operation requires its actor capability",
        ));
    }
    Ok(op)
}

fn release(tx: &Connection, op: &PairRefreshOperation) -> Result<(), DatabaseError> {
    for scope in [&op.pins.child.scope_uuid, &op.pins.parent.scope_uuid] {
        if tx.execute(
            "DELETE FROM kv_state WHERE key=?1 AND value=?2",
            params![key("hold", scope), op.id.to_string()],
        )? != 1
        {
            return Err(refused("lost durable hold during completion"));
        }
    }
    Ok(())
}

fn require_held_execution_inputs(
    tx: &Connection,
    id: Uuid,
    busy: &crate::busy::PairBusyGuard,
) -> Result<PairRefreshOperation, DatabaseError> {
    crate::writer_fence::require_owned_current(tx)?;
    let op = owned_operation(tx, id)?;
    if !op.phase.holds_scopes() || !busy.owns_pair(&op.pins.child.repo_id, &op.pins.parent.repo_id)
    {
        return Err(refused("execution does not own both held process scopes"));
    }
    require_pins_current(tx, &op.pins)?;
    require_execution_conflicts_quiet(tx, &op.pins)?;
    for pin in [&op.pins.child, &op.pins.parent] {
        require_other_journals_quiet(tx, &pin.repo_id)?;
        super::ordinary_writer_windows::require_quiet_for_refresh(
            tx,
            &pin.repo_id,
            &pin.scope_uuid,
        )?;
    }
    for id in super::personal_scope::personal_repo_ids_for_journal_read() {
        require_other_journals_quiet(tx, id)?;
    }
    Ok(op)
}

impl Database {
    /// Internal worker cleanup proof. Complete authenticated history is checked
    /// even if the request's session was revoked during a refused action.
    pub(crate) fn verified_refresh_job_holds(&self, id: Uuid) -> Result<bool, DatabaseError> {
        self.immediate_transaction(|tx| {
            Ok(journal(tx)?
                .iter()
                .any(|op| op.id == id && op.phase.holds_scopes()))
        })
    }

    pub(crate) fn authenticated_refresh_request(
        &self,
        engine: &crate::sync_engine::SyncEngine,
        actor: &crate::pair_refresh::actor_policy::LiveRefreshActorPolicy<'_>,
        request: &str,
        child_scope: &str,
    ) -> Result<Option<PairRefreshOperation>, DatabaseError> {
        self.immediate_transaction(|tx| {
            actor.require_current_in_reserved_transaction(engine, tx)?;
            Ok(journal(tx)?.into_iter().find(|operation| {
                operation.version == 3
                    && operation.initiator_id == actor.pin().actor_id
                    && operation.request_id == request
                    && operation.pins.child.scope_uuid == child_scope
            }))
        })
    }

    /// Validate newly prepared local evidence without enrolling a request.
    /// Remote proof and actor authorization come from the separate caller.
    pub fn require_registered_pair_refresh_preparation(
        &self,
        configuration: &crate::pair_refresh::execution_configuration::LiveExecutionConfiguration,
        pins: &RefreshJobPins,
    ) -> Result<(), DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        let current =
            crate::pair_refresh::execution_configuration::capture_execution_configuration(
                &tx,
                &configuration.pin().child.repo_id,
            )?;
        if current.pin() != configuration.pin() {
            return Err(refused("registered inputs changed during preparation"));
        }
        current.require_job_configuration(pins)?;
        pins.validate()?;
        let operations = journal(&tx)?;
        require_no_pair_refresh_hold(&tx, Some(&pins.child.repo_id))?;
        require_no_pair_refresh_hold(&tx, Some(&pins.parent.repo_id))?;
        require_baseline_provenance(pins, &operations)?;
        require_execution_conflicts_quiet(&tx, pins)?;
        for pin in [&pins.child, &pins.parent] {
            require_other_journals_quiet(&tx, &pin.repo_id)?;
            super::ordinary_writer_windows::require_quiet_for_refresh(
                &tx,
                &pin.repo_id,
                &pin.scope_uuid,
            )?;
        }
        for id in super::personal_scope::personal_repo_ids_for_journal_read() {
            require_other_journals_quiet(&tx, id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The ordinary engine may inspect its exact pre-refresh checkout after
    /// signed completion. This is not preparation for another refresh: current
    /// transient local diagnostics must still be checked by normal inspection,
    /// and the parent is free to advance after completion.
    pub(crate) fn completed_refresh_for_engine_checkout(
        &self,
        child_id: &str,
    ) -> Result<Option<PairRefreshOperation>, DatabaseError> {
        self.transaction(|tx| {
            require_no_pair_refresh_hold(tx, None)?;
            let child = capture_refresh_registration(tx, child_id)?;
            let operations = journal(tx)?;
            let mut matching = operations.into_iter().filter(|op| {
                op.version == 3
                    && op.phase == PairRefreshPhase::Completed
                    && op.pins.child.repo_id == child.repo_id
                    && op.pins.child.scope_uuid == child.scope_uuid
                    && op.pins.child.configuration_digest == child.configuration_digest
                    && op.pins.child.echo_generation == child.echo_generation
                    && op.pins.git.prepared_sha == child.last_git_sha
                    && op
                        .svn_receipt
                        .as_ref()
                        .is_some_and(|r| r.revision == child.last_svn_rev)
            });
            let result = matching.next();
            if matching.next().is_some() {
                return Err(refused("ambiguous completed checkout receipt"));
            }
            Ok(result)
        })
    }

    /// Read the unique completed receipt for the current child checkpoints.
    /// None means that the first-copy baseline still needs independent proof.
    /// A changed child after an earlier refresh cannot fall back to that case.
    /// This read-only storage evidence does not prove current remote state or
    /// authorize a new request; admission must revalidate the preparation.
    pub fn capture_completed_pair_refresh_baseline(
        &self,
        configuration: &crate::pair_refresh::execution_configuration::LiveExecutionConfiguration,
    ) -> Result<Option<PairRefreshOperation>, DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        let current =
            crate::pair_refresh::execution_configuration::capture_execution_configuration(
                &tx,
                &configuration.pin().child.repo_id,
            )?;
        if current.pin() != configuration.pin() {
            return Err(refused(
                "registered inputs changed before baseline selection",
            ));
        }
        let pin = current.pin();
        let operations = journal(&tx)?;
        if operations.iter().any(|op| {
            op.phase.holds_scopes()
                && [&op.pins.child.repo_id, &op.pins.parent.repo_id]
                    .iter()
                    .any(|id| **id == pin.child.repo_id || **id == pin.parent.repo_id)
        }) {
            return Err(refused("a held refresh cannot select a new baseline"));
        }
        let prior = operations
            .iter()
            .filter(|op| {
                op.phase == PairRefreshPhase::Completed
                    && op.pins.child.scope_uuid == pin.child.scope_uuid
            })
            .collect::<Vec<_>>();
        if prior.is_empty() {
            tx.commit()?;
            return Ok(None);
        }
        let mut matches = prior.into_iter().filter(|op| {
            op.pins.git.prepared_sha == pin.child.last_git_sha
                || op
                    .svn_receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.revision == pin.child.last_svn_rev)
        });
        let completed = matches
            .next()
            .ok_or_else(|| refused("current child has no matching completed refresh baseline"))?;
        if matches.next().is_some() {
            return Err(refused("ambiguous completed refresh baseline"));
        }
        let receipt = completed
            .svn_receipt
            .as_ref()
            .ok_or_else(|| refused("completed refresh baseline has no SVN receipt"))?;
        let same_registration = |a: &RefreshRegistrationPin, b: &RefreshRegistrationPin| {
            a.repo_id == b.repo_id
                && a.scope_uuid == b.scope_uuid
                && a.configuration_digest == b.configuration_digest
                && a.echo_generation == b.echo_generation
        };
        if completed.pins.git.prepared_sha != pin.child.last_git_sha
            || receipt.revision != pin.child.last_svn_rev
            || !same_registration(&completed.pins.child, &pin.child)
            || !same_registration(&completed.pins.parent, &pin.parent)
            || completed.pins.git_remote_url != pin.git_remote_url
            || completed.pins.git_branch != pin.child_git_branch
            || completed.pins.transport_policy != pin.transport_policy
            || completed.pins.svn.pins.lineage.pins.child_url != pin.child_svn_url
            || completed.pins.svn.pins.lineage.pins.parent_url != pin.parent_svn_url
        {
            return Err(refused(
                "completed refresh baseline differs from current registration",
            ));
        }
        let result = completed.clone();
        tx.commit()?;
        Ok(Some(result))
    }

    pub fn pair_refresh_operation(
        &self,
        operation_id: Uuid,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        lookup_operation(&self.conn(), operation_id)
    }

    pub fn pair_refresh_request(
        &self,
        initiator: &str,
        request: &str,
        child_scope: &str,
    ) -> Result<Option<PairRefreshOperation>, DatabaseError> {
        Ok(journal(&self.conn())?.into_iter().find(|op| {
            op.initiator_id == initiator
                && op.request_id == request
                && op.pins.child.scope_uuid == child_scope
        }))
    }

    /// Atomically enroll one request and both durable holds. A repeated request
    /// must present the identical durable intent; it never creates another job.
    pub fn admit_pair_refresh(
        &self,
        initiator: &str,
        request: &str,
        approved_digest: &str,
        pins: RefreshJobPins,
        busy: &crate::busy::PairBusyGuard,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.admit_pair_refresh_guarded(
            initiator,
            request,
            approved_digest,
            pins,
            busy,
            AdmissionValidation::Storage,
        )
    }

    /// The execution caller must authenticate the initiator and independently
    /// prove live remote pins. This variant also resolves revocation and binds
    /// current credential context inside the transaction creating both holds.
    pub fn admit_pair_refresh_with_current_credentials(
        &self,
        initiator: &str,
        request: &str,
        approved_digest: &str,
        pins: RefreshJobPins,
        busy: &crate::busy::PairBusyGuard,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.admit_pair_refresh_guarded(
            initiator,
            request,
            approved_digest,
            pins,
            busy,
            AdmissionValidation::Credentials,
        )
    }

    /// Bind registered endpoints/branches and strict credentials in the same
    /// transaction creating both holds. The caller must still authenticate the
    /// actor and independently prove live remotes, correspondence and approval.
    pub fn admit_pair_refresh_with_registered_sources(
        &self,
        initiator: &str,
        request: &str,
        approved_digest: &str,
        pins: RefreshJobPins,
        busy: &crate::busy::PairBusyGuard,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.admit_pair_refresh_guarded(
            initiator,
            request,
            approved_digest,
            pins,
            busy,
            AdmissionValidation::RegisteredSources,
        )
    }

    fn admit_pair_refresh_guarded(
        &self,
        initiator: &str,
        request: &str,
        approved_digest: &str,
        pins: RefreshJobPins,
        busy: &crate::busy::PairBusyGuard,
        validation: AdmissionValidation,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.transaction(|tx| {
            crate::writer_fence::require_owned_current_readonly(tx)?;
            pins.validate()?;
            if validation != AdmissionValidation::Storage {
                require_credentials_current(tx, &pins)?;
                require_execution_conflicts_quiet(tx, &pins)?;
            }
            if validation == AdmissionValidation::RegisteredSources {
                crate::pair_refresh::execution_configuration::capture_execution_configuration(
                    tx,
                    &pins.child.repo_id,
                )?
                .require_job_configuration(&pins)?;
            }
            if !busy.owns_pair(&pins.child.repo_id, &pins.parent.repo_id) {
                return Err(refused("admission does not own both process busy slots"));
            }
            if pins.approval_digest()? != approved_digest
                || initiator.is_empty()
                || request.is_empty()
                || request.len() > 256
            {
                return Err(refused("approval or request identity mismatch"));
            }
            let operations = journal(tx)?;
            if let Some(op) = operations.iter().find(|op| {
                op.initiator_id == initiator
                    && op.request_id == request
                    && op.pins.child.scope_uuid == pins.child.scope_uuid
            }) {
                if op.version != 2 {
                    return Err(refused("authenticated request cannot use legacy admission"));
                }
                if op.pins != pins || op.approval_digest != approved_digest {
                    return Err(refused(
                        "request ID was already bound to a different intent",
                    ));
                }
                return Ok(op.clone());
            }
            if operations.iter().any(|op| op.id == pins.git.operation_id) {
                return Err(refused("operation identity was reused"));
            }
            let epoch = crate::writer_fence::require_owned_current(tx)?;
            require_baseline_provenance(&pins, &operations)?;
            require_pins_current(tx, &pins)?;
            for id in [&pins.child.repo_id, &pins.parent.repo_id] {
                require_no_pair_refresh_hold(tx, Some(id))?;
                require_other_journals_quiet(tx, id)?;
            }
            // Legacy config imports share global checkpoints and prepare a
            // global Git workdir before their engine worker starts.
            for id in super::personal_scope::personal_repo_ids_for_journal_read() {
                require_other_journals_quiet(tx, id)?;
            }
            for pin in [&pins.child, &pins.parent] {
                super::ordinary_writer_windows::require_quiet_for_refresh(
                    tx,
                    &pin.repo_id,
                    &pin.scope_uuid,
                )?;
            }
            let now = Utc::now().to_rfc3339();
            let op = PairRefreshOperation {
                version: 2,
                id: pins.git.operation_id,
                initiator_id: initiator.into(),
                request_id: request.into(),
                approval_digest: approved_digest.into(),
                admitted_writer_epoch: epoch,
                created_at: now.clone(),
                updated_at: now,
                pins,
                phase: PairRefreshPhase::Prepared,
                svn_receipt: None,
                git_receipt_sha: None,
                reconciliation_detail: None,
            };
            write_op(tx, &op)?;
            write(
                tx,
                &request_key(initiator, request, &op.pins.child.scope_uuid)?,
                &op.id.to_string(),
            )?;
            for scope in [&op.pins.child.scope_uuid, &op.pins.parent.scope_uuid] {
                write(tx, &key("hold", scope), &op.id.to_string())?;
            }
            Ok(op)
        })
    }

    /// Revalidate local inputs and resolve fresh credentials before each remote
    /// observation/publication. New daemon epochs can observe a retained job;
    /// its intent phase never becomes permission to repeat an uncertain write.
    /// The caller still must check live SVN/Git evidence before the next intent.
    pub fn require_current_pair_refresh_execution(
        &self,
        id: Uuid,
        busy: &crate::busy::PairBusyGuard,
    ) -> Result<super::pair_refresh_credentials::RefreshCredentials, DatabaseError> {
        self.transaction(|tx| {
            let op = require_held_execution_inputs(tx, id, busy)?;
            require_credentials_current(tx, &op.pins)
        })
    }

    /// Resolve explicit clients only from current held registrations. This is
    /// local input proof; fresh independent remote evidence remains required.
    pub fn require_registered_pair_refresh_execution(
        &self,
        id: Uuid,
        busy: &crate::busy::PairBusyGuard,
    ) -> Result<
        crate::pair_refresh::execution_configuration::LiveExecutionConfiguration,
        DatabaseError,
    > {
        self.transaction(|tx| {
            let op = require_held_execution_inputs(tx, id, busy)?;
            let configuration =
                crate::pair_refresh::execution_configuration::capture_execution_configuration(
                    tx,
                    &op.pins.child.repo_id,
                )?;
            configuration.require_job_configuration(&op.pins)?;
            Ok(configuration)
        })
    }

    fn record_registered_refresh_intent(
        &self,
        id: Uuid,
        expected: PairRefreshPhase,
        next: PairRefreshPhase,
        busy: &crate::busy::PairBusyGuard,
    ) -> Result<
        (
            PairRefreshOperation,
            crate::pair_refresh::execution_configuration::LiveExecutionConfiguration,
        ),
        DatabaseError,
    > {
        self.transaction(|tx| {
            let mut op = require_held_execution_inputs(tx, id, busy)?;
            if op.phase != expected || op.reconciliation_detail.is_some() {
                return Err(refused(
                    "publication phase changed or requires reconciliation",
                ));
            }
            let configuration =
                crate::pair_refresh::execution_configuration::capture_execution_configuration(
                    tx,
                    &op.pins.child.repo_id,
                )?;
            configuration.require_job_configuration(&op.pins)?;
            op.phase = next;
            op.updated_at = Utc::now().to_rfc3339();
            write_op(tx, &op)?;
            Ok((op, configuration))
        })
    }

    /// Persist the first SVN intent with current local inputs and busy ownership.
    /// The caller must prove fresh remote pins before calling this method.
    pub fn record_pair_refresh_svn_intent_with_registered_sources(
        &self,
        id: Uuid,
        busy: &crate::busy::PairBusyGuard,
    ) -> Result<
        (
            PairRefreshOperation,
            crate::pair_refresh::execution_configuration::LiveExecutionConfiguration,
        ),
        DatabaseError,
    > {
        self.record_registered_refresh_intent(
            id,
            PairRefreshPhase::Prepared,
            PairRefreshPhase::SvnIntent,
            busy,
        )
    }

    /// Persist the first Git intent after independent SVN receipt observation.
    /// An existing intent or reconciliation hold never authorizes a retry.
    pub fn record_pair_refresh_git_intent_with_registered_sources(
        &self,
        id: Uuid,
        busy: &crate::busy::PairBusyGuard,
    ) -> Result<
        (
            PairRefreshOperation,
            crate::pair_refresh::execution_configuration::LiveExecutionConfiguration,
        ),
        DatabaseError,
    > {
        self.record_registered_refresh_intent(
            id,
            PairRefreshPhase::SvnObserved,
            PairRefreshPhase::GitIntent,
            busy,
        )
    }

    fn advance_refresh(
        &self,
        id: Uuid,
        expected: PairRefreshPhase,
        phase: PairRefreshPhase,
        receipt: Option<SvnRefreshPublicationReceipt>,
        git_sha: Option<&str>,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.transaction(|tx| {
            crate::writer_fence::require_owned_current(tx)?;
            let mut op = owned_operation(tx, id)?;
            if op.phase != expected
                || (op.reconciliation_detail.is_some() && receipt.is_none() && git_sha.is_none())
            {
                return Err(refused(
                    "publication phase changed or requires reconciliation",
                ));
            }
            require_pins_current(tx, &op.pins)?;
            op.phase = phase;
            if let Some(receipt) = receipt {
                op.svn_receipt = Some(receipt);
            }
            if let Some(sha) = git_sha {
                op.git_receipt_sha = Some(sha.into());
            }
            // An independently observed exact receipt can reconcile a lost
            // response at this intent phase. Invalid proof rolls this change
            // back; uncertainty alone never permits another publication.
            op.reconciliation_detail = None;
            op.updated_at = Utc::now().to_rfc3339();
            write_op(tx, &op)?;
            Ok(op)
        })
    }

    pub fn record_pair_refresh_svn_intent(
        &self,
        id: Uuid,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.advance_refresh(
            id,
            PairRefreshPhase::Prepared,
            PairRefreshPhase::SvnIntent,
            None,
            None,
        )
    }
    pub fn record_pair_refresh_svn_receipt(
        &self,
        id: Uuid,
        receipt: SvnRefreshPublicationReceipt,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.advance_refresh(
            id,
            PairRefreshPhase::SvnIntent,
            PairRefreshPhase::SvnObserved,
            Some(receipt),
            None,
        )
    }
    pub fn record_pair_refresh_git_intent(
        &self,
        id: Uuid,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.advance_refresh(
            id,
            PairRefreshPhase::SvnObserved,
            PairRefreshPhase::GitIntent,
            None,
            None,
        )
    }
    pub fn record_pair_refresh_git_receipt(
        &self,
        id: Uuid,
        sha: &str,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.advance_refresh(
            id,
            PairRefreshPhase::GitIntent,
            PairRefreshPhase::GitObserved,
            None,
            Some(sha),
        )
    }

    /// Retain the last intent/receipt phase and both holds, including after input
    /// drift. Only the current writer may record this diagnostic. There is no
    /// automatic retry authorization or hold-release API for uncertain work.
    pub fn hold_pair_refresh_reconciliation(
        &self,
        id: Uuid,
        detail: &str,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.transaction(|tx| {
            crate::writer_fence::require_owned_current(tx)?;
            let mut op = owned_operation(tx, id)?;
            if !op.phase.holds_scopes() || detail.is_empty() {
                return Err(refused("invalid reconciliation hold"));
            }
            op.reconciliation_detail = Some(detail.into());
            op.updated_at = Utc::now().to_rfc3339();
            write_op(tx, &op)?;
            Ok(op)
        })
    }

    pub fn cancel_unpublished_pair_refresh(
        &self,
        id: Uuid,
    ) -> Result<PairRefreshOperation, DatabaseError> {
        self.transaction(|tx| {
            crate::writer_fence::require_owned_current(tx)?;
            let mut op = owned_operation(tx, id)?;
            if op.phase != PairRefreshPhase::Prepared || op.reconciliation_detail.is_some() {
                return Err(refused(
                    "publication intent or uncertainty prevents cancellation",
                ));
            }
            release(tx, &op)?;
            op.phase = PairRefreshPhase::CancelledBeforePublication;
            op.updated_at = Utc::now().to_rfc3339();
            write_op(tx, &op)?;
            Ok(op)
        })
    }

    /// Commit the child correspondence, both cursor copies, completion receipt
    /// and two hold releases in one SQLite transaction. Parent state and both
    /// echo generations remain unchanged. Caller supplies fresh remote proof.
    pub fn finalize_pair_refresh(&self, id: Uuid) -> Result<PairRefreshOperation, DatabaseError> {
        self.transaction(|tx| {
            crate::writer_fence::require_owned_current(tx)?;
            let mut op = owned_operation(tx, id)?;
            if op.phase == PairRefreshPhase::Completed { return Ok(op); }
            if op.phase != PairRefreshPhase::GitObserved || op.reconciliation_detail.is_some() { return Err(refused("both publications are not confirmed")); }
            require_pins_current(tx, &op.pins)?;
            let receipt = op.svn_receipt.as_ref().ok_or_else(|| refused("missing SVN receipt"))?;
            let child = &op.pins.child;
            let sha = &op.pins.git.prepared_sha;
            let conflict: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM sync_records WHERE (repo_id=?1 OR repo_id IS NULL OR repo_id='') AND (git_sha=?2 OR svn_rev=?3))", params![child.repo_id, sha, receipt.revision], |row| row.get(0))?;
            if conflict { return Err(refused("publication already has correspondence outside this job")); }
            let conflicting_map: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM commit_map WHERE (git_sha=?2 OR svn_rev=?3) AND ((repo_id=?1 AND NOT (git_sha=?2 AND svn_rev=?3 AND direction='git_to_svn')) OR repo_id IS NULL OR repo_id=''))", params![child.repo_id, sha, receipt.revision], |row| row.get(0))?;
            if conflicting_map { return Err(refused("publication has contradictory commit correspondence")); }
            let now = Utc::now().to_rfc3339();
            tx.execute("INSERT INTO commit_map(repo_id,svn_rev,git_sha,direction,synced_at,svn_author,git_author) SELECT ?1,?2,?3,'git_to_svn',?4,'RepoSync','RepoSync' WHERE NOT EXISTS(SELECT 1 FROM commit_map WHERE repo_id=?1 AND svn_rev=?2 AND git_sha=?3 AND direction='git_to_svn')", params![child.repo_id, receipt.revision, sha, now])?;
            tx.execute("INSERT INTO sync_records(id,repo_id,svn_rev,git_sha,direction,author,message,timestamp,synced_at,status) VALUES(?1,?2,?3,?4,'git_to_svn','RepoSync','Update pair from parent',?5,?5,'applied')", params![op.id.to_string(), child.repo_id, receipt.revision, sha, now])?;
            if tx.execute("UPDATE repositories SET last_git_sha=?1,last_svn_rev=?2,last_sync_at=?3,total_syncs=total_syncs+1,updated_at=?3 WHERE id=?4 AND scope_uuid=?5", params![sha, receipt.revision, now, child.repo_id, child.scope_uuid])? != 1 { return Err(refused("child registration disappeared during completion")); }
            crate::echo_receipt_scope::write_scoped_last_git_sha_kv(tx, &child.repo_id, sha, &now)?;
            write(tx, &format!("last_svn_rev_{}", child.repo_id), &receipt.revision.to_string())?;
            release(tx, &op)?;
            op.phase = PairRefreshPhase::Completed;
            op.updated_at = now;
            write_op(tx, &op)?;
            Ok(op)
        })
    }
}

/// Read-only, authenticated *stored history* plus a current registration
/// snapshot. Private construction is deliberately not a baseline-applicability,
/// current-mapping, actor-approval, resource or publication capability. In
/// particular, historical parent and integrated-child anchors remain distinct.
/// This type has no Deserialize/Serialize/Clone implementation or public fields.
pub struct ChangedChildProvenanceReview {
    historical: PairRefreshOperation,
    historical_document: String,
    historical_authority_digest: String,
    historical_child_revision: i64,
    current: crate::pair_refresh::execution_configuration::ExecutionConfigurationPin,
    snapshot_digest: String,
}

impl ChangedChildProvenanceReview {
    pub fn historical_operation(&self) -> &PairRefreshOperation {
        &self.historical
    }

    /// Exact original document bytes, not a rewritten/deserialized substitute.
    pub fn historical_document(&self) -> &str {
        &self.historical_document
    }

    pub fn historical_authority_digest(&self) -> &str {
        &self.historical_authority_digest
    }

    /// The prior parent's P1 anchor, not the child's integration commit R.
    pub fn historical_parent_anchor(&self) -> (&str, i64) {
        (
            &self.historical.pins.parent.last_git_sha,
            self.historical.pins.parent.last_svn_rev,
        )
    }

    /// The prior integrated child's R anchor and its observed SVN receipt.
    pub fn historical_child_anchor(&self) -> (&str, i64) {
        (
            &self.historical.pins.git.prepared_sha,
            self.historical_child_revision,
        )
    }

    pub fn current_configuration(
        &self,
    ) -> &crate::pair_refresh::execution_configuration::ExecutionConfigurationPin {
        &self.current
    }

    /// Unkeyed identity of this captured review, not an execution approval.
    pub fn snapshot_digest(&self) -> &str {
        &self.snapshot_digest
    }

    pub fn execution_eligible(&self) -> bool {
        false
    }

    pub fn unverified_gates(&self) -> &'static [&'static str] {
        &[
            "historical_baseline_applicability",
            "live_git_graphs_and_remote_freshness",
            "current_mapping_provenance",
            "live_svn_tree_property_mergeinfo_correspondence",
            "current_actor_session_authorization",
            "authenticated_resolution_freshness",
            "exclusive_changed_child_execution_admission",
        ]
    }
}

impl Database {
    /// Capture one explicitly named, authenticated completed operation and the
    /// expected current registration in one read transaction. The selector is
    /// never a claim that this operation is the applicable live baseline.
    /// Current checkpoints may differ from historical receipt checkpoints; no
    /// ancestry, synchronization or correspondence is inferred from that fact.
    /// Existing execution readers/writers and their strict equality stay intact.
    pub fn capture_changed_child_provenance_review(
        &self,
        expected: &crate::pair_refresh::execution_configuration::LiveExecutionConfiguration,
        historical_id: Uuid,
    ) -> Result<ChangedChildProvenanceReview, DatabaseError> {
        if historical_id.is_nil() {
            return Err(refused(
                "historical review requires an explicit operation ID",
            ));
        }
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        let current =
            crate::pair_refresh::execution_configuration::capture_execution_configuration(
                &tx,
                &expected.pin().child.repo_id,
            )?;
        if current.pin() != expected.pin() {
            return Err(refused("current provenance-review context changed"));
        }

        // This validates *all* documents, authority MACs/storage identity,
        // duplicate/orphan ownership, receipt consistency and key history.
        // Do not replace with deserialization of the selected raw document.
        let operations = journal(&tx)?;
        let mut selected = operations.iter().filter(|op| op.id == historical_id);
        let historical = selected
            .next()
            .ok_or_else(|| refused("historical review operation is missing"))?;
        if selected.next().is_some()
            || historical.version != 3
            || historical.phase != PairRefreshPhase::Completed
            || historical.reconciliation_detail.is_some()
        {
            return Err(refused(
                "historical review requires one authenticated completed receipt",
            ));
        }
        let receipt = historical
            .svn_receipt
            .as_ref()
            .ok_or_else(|| refused("historical review SVN receipt is missing"))?;
        if historical.git_receipt_sha.as_deref() != Some(historical.pins.git.prepared_sha.as_str())
        {
            return Err(refused(
                "historical review Git receipt is missing or differs",
            ));
        }
        let pin = current.pin();
        let same_incarnation = |a: &RefreshRegistrationPin, b: &RefreshRegistrationPin| {
            a.repo_id == b.repo_id
                && a.scope_uuid == b.scope_uuid
                && a.configuration_digest == b.configuration_digest
                && a.echo_generation == b.echo_generation
        };
        let lineage = &historical.pins.svn.pins.lineage.pins;
        if !same_incarnation(&historical.pins.child, &pin.child)
            || !same_incarnation(&historical.pins.parent, &pin.parent)
            || historical.pins.git_remote_url != pin.git_remote_url
            || historical.pins.git_branch != pin.child_git_branch
            || historical.pins.transport_policy != pin.transport_policy
            || lineage.child_url != pin.child_svn_url
            || lineage.parent_url != pin.parent_svn_url
        {
            return Err(refused(
                "historical review belongs to another registration or policy",
            ));
        }
        // Current credential chains were independently resolved above. A valid
        // rotation must not revive historical credentials or invalidate a signed
        // receipt: retain old/current context digests separately, never adopt one.
        for registration in [&pin.child, &pin.parent] {
            require_no_pair_refresh_hold(&tx, Some(&registration.repo_id))?;
            require_other_journals_quiet(&tx, &registration.repo_id)?;
            super::ordinary_writer_windows::require_quiet_for_refresh(
                &tx,
                &registration.repo_id,
                &registration.scope_uuid,
            )?;
        }
        require_execution_conflicts_quiet(&tx, &historical.pins)?;
        for id in super::personal_scope::personal_repo_ids_for_journal_read() {
            require_other_journals_quiet(&tx, id)?;
        }
        let document = read(
            &tx,
            &operation_key(3, "document", &historical_id.to_string()),
        )?
        .ok_or_else(|| refused("historical review document disappeared"))?;
        let authority = read(
            &tx,
            &operation_key(3, "authority", &historical_id.to_string()),
        )?
        .ok_or_else(|| refused("historical review authority disappeared"))?;
        let authority_digest = hex::encode(Sha256::digest(authority.as_bytes()));
        let snapshot_digest = digest(&(
            "changed_child_provenance_review_v1",
            historical_id,
            pin,
            &document,
            &authority_digest,
        ))?;
        let snapshot = ChangedChildProvenanceReview {
            historical: historical.clone(),
            historical_document: document,
            historical_authority_digest: authority_digest,
            historical_child_revision: receipt.revision,
            current: pin.clone(),
            snapshot_digest,
        };
        tx.commit()?;
        Ok(snapshot)
    }
}

/// Conservative stored-candidate closure for review, not semantic baseline
/// applicability. Construction authenticates the entire journal and requires
/// exactly one same-incarnation completed v3 receipt. No caller selects its ID.
/// Private fields and no Deserialize/Clone prevent caller-minted proof values.
pub struct ChangedChildBaselineCandidateReview {
    selected: ChangedChildProvenanceReview,
    candidate_set_digest: String,
}

impl ChangedChildBaselineCandidateReview {
    pub fn selected_review(&self) -> &ChangedChildProvenanceReview {
        &self.selected
    }

    /// Unkeyed capture identity, not a signature or an execution capability.
    pub fn candidate_set_digest(&self) -> &str {
        &self.candidate_set_digest
    }

    pub fn execution_eligible(&self) -> bool {
        false
    }
}

impl Database {
    /// Read-only supported subset: one authenticated completed receipt matching
    /// both current incarnations/endpoints/policy. Legitimate multi-receipt
    /// chains are refused too; there is no newest/ancestry/equal-tree tie-break.
    pub fn capture_changed_child_baseline_candidate_review(
        &self,
        expected: &crate::pair_refresh::execution_configuration::LiveExecutionConfiguration,
    ) -> Result<ChangedChildBaselineCandidateReview, DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        let current =
            crate::pair_refresh::execution_configuration::capture_execution_configuration(
                &tx,
                &expected.pin().child.repo_id,
            )?;
        if current.pin() != expected.pin() {
            return Err(refused("baseline candidate current context changed"));
        }
        // Global integrity validation is mandatory even for unrelated or
        // otherwise ineligible entries. Never read a filtered raw SQL journal.
        let operations = journal(&tx)?;
        let pin = current.pin();
        let same_incarnation = |a: &RefreshRegistrationPin, b: &RefreshRegistrationPin| {
            a.repo_id == b.repo_id
                && a.scope_uuid == b.scope_uuid
                && a.configuration_digest == b.configuration_digest
                && a.echo_generation == b.echo_generation
        };
        let candidates = operations
            .iter()
            .filter(|op| {
                let lineage = &op.pins.svn.pins.lineage.pins;
                op.version == 3
                    && op.phase == PairRefreshPhase::Completed
                    && op.reconciliation_detail.is_none()
                    && same_incarnation(&op.pins.child, &pin.child)
                    && same_incarnation(&op.pins.parent, &pin.parent)
                    && op.pins.git_remote_url == pin.git_remote_url
                    && op.pins.git_branch == pin.child_git_branch
                    && op.pins.transport_policy == pin.transport_policy
                    && lineage.child_url == pin.child_svn_url
                    && lineage.parent_url == pin.parent_svn_url
            })
            .collect::<Vec<_>>();
        let historical = match candidates.as_slice() {
            [only] => *only,
            [] => {
                return Err(refused(
                    "no authenticated same-incarnation receipt candidate",
                ))
            }
            _ => return Err(refused("ambiguous authenticated receipt candidates")),
        };
        for registration in [&pin.child, &pin.parent] {
            require_no_pair_refresh_hold(&tx, Some(&registration.repo_id))?;
            require_other_journals_quiet(&tx, &registration.repo_id)?;
            super::ordinary_writer_windows::require_quiet_for_refresh(
                &tx,
                &registration.repo_id,
                &registration.scope_uuid,
            )?;
        }
        require_execution_conflicts_quiet(&tx, &historical.pins)?;
        for id in super::personal_scope::personal_repo_ids_for_journal_read() {
            require_other_journals_quiet(&tx, id)?;
        }
        let document = read(
            &tx,
            &operation_key(3, "document", &historical.id.to_string()),
        )?
        .ok_or_else(|| refused("baseline candidate document disappeared"))?;
        let authority = read(
            &tx,
            &operation_key(3, "authority", &historical.id.to_string()),
        )?
        .ok_or_else(|| refused("baseline candidate authority disappeared"))?;
        let authority_digest = hex::encode(Sha256::digest(authority.as_bytes()));
        let receipt = historical
            .svn_receipt
            .as_ref()
            .ok_or_else(|| refused("baseline candidate SVN receipt is missing"))?;
        let snapshot_digest = digest(&(
            "changed_child_provenance_review_v1",
            historical.id,
            pin,
            &document,
            &authority_digest,
        ))?;
        // Count is explicit; successful construction has inspected the entire
        // authenticated journal, not just this document. Current credentials
        // are independently resolved, never compared to historical secrets.
        let candidate_set_digest = digest(&(
            "changed_child_baseline_candidate_set_v1",
            pin,
            candidates.len(),
            historical.id,
            &document,
            &authority_digest,
        ))?;
        let result = ChangedChildBaselineCandidateReview {
            selected: ChangedChildProvenanceReview {
                historical: historical.clone(),
                historical_document: document,
                historical_authority_digest: authority_digest,
                historical_child_revision: receipt.revision,
                current: pin.clone(),
                snapshot_digest,
            },
            candidate_set_digest,
        };
        tx.commit()?;
        Ok(result)
    }
}

// Scoped applied rows are existing storage provenance, not signed receipts.
// Keep every original column in the snapshot identity; no recency tie-break.
#[derive(Serialize)]
struct ChangedChildAppliedRow {
    id: String,
    repo_id: Option<String>,
    svn_revision: Option<i64>,
    git_sha: Option<String>,
    direction: String,
    author: String,
    message: String,
    timestamp: String,
    synced_at: String,
    status: String,
}

/// Transaction-local applied correspondence plus current registration and an
/// authenticated singleton-candidate identity. Private construction does not
/// make legacy sync_records MAC-authenticated or prove live SVN content.
pub struct ChangedChildMappingReview {
    current: crate::pair_refresh::execution_configuration::ExecutionConfigurationPin,
    candidate_set_digest: String,
    child_rows: Vec<ChangedChildAppliedRow>,
    parent_rows: Vec<ChangedChildAppliedRow>,
    snapshot_digest: String,
}

impl ChangedChildMappingReview {
    pub fn current_configuration(
        &self,
    ) -> &crate::pair_refresh::execution_configuration::ExecutionConfigurationPin {
        &self.current
    }

    pub fn candidate_set_digest(&self) -> &str {
        &self.candidate_set_digest
    }

    pub fn mapping_row_counts(&self) -> [usize; 2] {
        [self.child_rows.len(), self.parent_rows.len()]
    }

    pub fn snapshot_digest(&self) -> &str {
        &self.snapshot_digest
    }

    pub fn execution_eligible(&self) -> bool {
        false
    }
}

fn changed_child_applied_rows(
    tx: &Connection,
    registration: &RefreshRegistrationPin,
) -> Result<Vec<ChangedChildAppliedRow>, DatabaseError> {
    // An unscoped row with either coordinate is ambiguous, never adoptable.
    // Other repositories' rows cannot supply this registration's evidence.
    let mut query = tx.prepare(
        "SELECT id,repo_id,svn_rev,git_sha,direction,author,message,timestamp,synced_at,status
         FROM sync_records WHERE (repo_id=?1 OR repo_id IS NULL OR repo_id='')
         AND (git_sha=?2 OR svn_rev=?3) ORDER BY id",
    )?;
    let rows = query
        .query_map(
            params![
                registration.repo_id,
                registration.last_git_sha,
                registration.last_svn_rev
            ],
            |row| {
                Ok(ChangedChildAppliedRow {
                    id: row.get(0)?,
                    repo_id: row.get(1)?,
                    svn_revision: row.get(2)?,
                    git_sha: row.get(3)?,
                    direction: row.get(4)?,
                    author: row.get(5)?,
                    message: row.get(6)?,
                    timestamp: row.get(7)?,
                    synced_at: row.get(8)?,
                    status: row.get(9)?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.is_empty() {
        return Err(refused("current scoped applied correspondence is missing"));
    }
    for row in &rows {
        if row.id.is_empty()
            || row.repo_id.as_deref() != Some(registration.repo_id.as_str())
            || row.git_sha.as_deref() != Some(registration.last_git_sha.as_str())
            || row.svn_revision != Some(registration.last_svn_rev)
            || !matches!(row.direction.as_str(), "svn_to_git" | "git_to_svn")
            || row.status != "applied"
            || chrono::DateTime::parse_from_rfc3339(&row.timestamp).is_err()
            || chrono::DateTime::parse_from_rfc3339(&row.synced_at).is_err()
        {
            return Err(refused(
                "current applied correspondence is foreign or contradictory",
            ));
        }
    }
    Ok(rows)
}

impl Database {
    /// Read current scoped correspondence in one transaction, tied to the
    /// actual registration and opaque M2c candidate. Never establish a key,
    /// adopt a checkpoint, infer an import completion or repair a mapping.
    pub fn capture_changed_child_mapping_review(
        &self,
        expected: &crate::pair_refresh::execution_configuration::LiveExecutionConfiguration,
        candidate: &ChangedChildBaselineCandidateReview,
    ) -> Result<ChangedChildMappingReview, DatabaseError> {
        let conn = self.conn();
        let tx = super::write_transaction(&conn)?;
        let current =
            crate::pair_refresh::execution_configuration::capture_execution_configuration(
                &tx,
                &expected.pin().child.repo_id,
            )?;
        let pin = current.pin();
        if pin != expected.pin() || pin != candidate.selected.current_configuration() {
            return Err(refused("current mapping-review registration changed"));
        }
        let operations = journal(&tx)?;
        let same_incarnation = |a: &RefreshRegistrationPin, b: &RefreshRegistrationPin| {
            a.repo_id == b.repo_id
                && a.scope_uuid == b.scope_uuid
                && a.configuration_digest == b.configuration_digest
                && a.echo_generation == b.echo_generation
        };
        let candidates = operations
            .iter()
            .filter(|op| {
                let lineage = &op.pins.svn.pins.lineage.pins;
                op.version == 3
                    && op.phase == PairRefreshPhase::Completed
                    && op.reconciliation_detail.is_none()
                    && same_incarnation(&op.pins.child, &pin.child)
                    && same_incarnation(&op.pins.parent, &pin.parent)
                    && op.pins.git_remote_url == pin.git_remote_url
                    && op.pins.git_branch == pin.child_git_branch
                    && op.pins.transport_policy == pin.transport_policy
                    && lineage.child_url == pin.child_svn_url
                    && lineage.parent_url == pin.parent_svn_url
            })
            .collect::<Vec<_>>();
        let historical = match candidates.as_slice() {
            [only] if only.id == candidate.selected.historical.id => *only,
            _ => return Err(refused("mapping-review candidate closure changed")),
        };
        let document = read(
            &tx,
            &operation_key(3, "document", &historical.id.to_string()),
        )?
        .ok_or_else(|| refused("mapping-review candidate document disappeared"))?;
        let authority = read(
            &tx,
            &operation_key(3, "authority", &historical.id.to_string()),
        )?
        .ok_or_else(|| refused("mapping-review candidate authority disappeared"))?;
        let authority_digest = hex::encode(Sha256::digest(authority.as_bytes()));
        let candidate_digest = digest(&(
            "changed_child_baseline_candidate_set_v1",
            pin,
            candidates.len(),
            historical.id,
            &document,
            &authority_digest,
        ))?;
        if candidate_digest != candidate.candidate_set_digest {
            return Err(refused("mapping-review candidate identity changed"));
        }
        for registration in [&pin.child, &pin.parent] {
            require_no_pair_refresh_hold(&tx, Some(&registration.repo_id))?;
            require_other_journals_quiet(&tx, &registration.repo_id)?;
            super::ordinary_writer_windows::require_quiet_for_refresh(
                &tx,
                &registration.repo_id,
                &registration.scope_uuid,
            )?;
        }
        require_execution_conflicts_quiet(&tx, &historical.pins)?;
        for id in super::personal_scope::personal_repo_ids_for_journal_read() {
            require_other_journals_quiet(&tx, id)?;
        }
        let child_rows = changed_child_applied_rows(&tx, &pin.child)?;
        let parent_rows = changed_child_applied_rows(&tx, &pin.parent)?;
        let snapshot_digest = digest(&(
            "changed_child_mapping_review_v1",
            pin,
            &candidate_digest,
            &child_rows,
            &parent_rows,
        ))?;
        let result = ChangedChildMappingReview {
            current: pin.clone(),
            candidate_set_digest: candidate_digest,
            child_rows,
            parent_rows,
            snapshot_digest,
        };
        tx.commit()?;
        Ok(result)
    }
}

#[cfg(test)]
mod rs65_foreign_reader_tests {
    use super::*;
    use crate::db::managed_remove::{native_completed_reader_fixture, reader_fixture_snapshot};

    fn read_only(db: &Database, repo: &str, quiet: bool) {
        let conn = db.conn();
        let before = reader_fixture_snapshot(&conn);
        let result = require_other_journals_quiet(&conn, repo);
        assert_eq!(result.is_ok(), quiet, "{result:?}");
        assert_eq!(
            reader_fixture_snapshot(&conn),
            before,
            "local quiet reader must not repair, adopt or delete evidence"
        );
    }

    #[tokio::test]
    async fn rs65_local_reader_preserves_native_tombstone_hold_and_allows_supported_restore() {
        for version in [1, 2] {
            let (db, op, _owned) = native_completed_reader_fixture(version).await;
            let raw = db
                .get_state(&format!("managed_remove_v1:document:{}", op.id))
                .unwrap()
                .unwrap();
            read_only(&db, &op.repo_id, false);
            let refusal = require_other_journals_quiet(&db.conn(), &op.repo_id)
                .unwrap_err()
                .to_string();
            assert!(refusal.contains("managed removal owns the repository"),"the valid native document passes its family decoder before the independent tombstone hold: {refusal}");
            assert_eq!(
                db.get_state(&format!("managed_remove_v1:document:{}", op.id))
                    .unwrap()
                    .unwrap(),
                raw
            );
            assert!(db.get_repository(&op.repo_id).unwrap().is_none());
            db.restore_managed_registration(&op.repo_id).unwrap();
            assert!(!db.get_repository(&op.repo_id).unwrap().unwrap().enabled);
            read_only(&db, &op.repo_id, true);
            assert_eq!(
                db.get_state(&format!("managed_remove_v1:document:{}", op.id))
                    .unwrap()
                    .unwrap(),
                raw,
                "supported restore retains the original completed native evidence"
            );
        }
    }

    #[tokio::test]
    async fn rs65_local_reader_refuses_corrupt_identity_active_and_partial_evidence() {
        let (db, op, _owned) = native_completed_reader_fixture(2).await;
        let key = format!("managed_remove_v1:document:{}", op.id);
        let original = db.get_state(&key).unwrap().unwrap();
        let mut future = op.clone();
        future.version = 3;
        let mut blended = op.clone();
        blended.version = 1;
        let mut partial = op.clone();
        partial.reviewed.as_mut().unwrap().cleanup_completed = false;
        let mut wrong_owner = op.clone();
        wrong_owner.repo_id = "foreign-owner".into();
        let mut wrong_type = op.clone();
        wrong_type.operation_type = "foreign_operation".into();
        for raw in ["{malformed".into(),serde_json::to_string(&future).unwrap(),serde_json::to_string(&blended).unwrap(),serde_json::to_string(&partial).unwrap(),serde_json::to_string(&wrong_owner).unwrap(),serde_json::to_string(&wrong_type).unwrap(),original.replacen("\"policy\":","\"unrecognized_nested\":true,\"policy\":",1),original.replacen("\"policy\":\"reviewed_managed_removal_v2\"","\"policy\":\"reviewed_managed_removal_v2\",\"policy\":\"reviewed_managed_removal_v2\"",1),original.replacen("\"version\":2","\"version\":2,\"unrecognized\":true",1)] {
            db.set_state(&key,&raw).unwrap();read_only(&db,&op.repo_id,false);
        }
        db.set_state(&key, &original).unwrap();
        let active = format!("managed_remove_v1:active:{}", op.repo_id);
        db.set_state(&active, &op.id).unwrap();
        read_only(&db, &op.repo_id, false);
        db.conn()
            .execute("DELETE FROM kv_state WHERE key=?1", [&active])
            .unwrap();
        let latest = format!("managed_remove_v1:latest:{}", op.repo_id);
        db.set_state(&latest, "missing-document").unwrap();
        read_only(&db, &op.repo_id, false);
        db.set_state("managed_remove_v1:document:foreign-key", &original)
            .unwrap();
        db.set_state(&latest, "foreign-key").unwrap();
        read_only(&db, &op.repo_id, false);
        db.set_state(&latest, &op.id).unwrap();
        read_only(&db, &op.repo_id, false);
        db.conn()
            .execute(
                "DELETE FROM kv_state WHERE key='managed_remove_v1:document:foreign-key'",
                [],
            )
            .unwrap();
        db.restore_managed_registration(&op.repo_id).unwrap();
        read_only(&db, &op.repo_id, true);
    }
}
