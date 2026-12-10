//! Site-level cutover of an installed Team database. Every registered pair is
//! read, verified and enrolled together in the transaction that migrates the
//! original catalog, or nothing is written.
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::historical_enrollment::{is_installed, lower_hex, LegacyPairPins};
use super::historical_review_key::ReviewSessionKey;
use super::historical_transport::{read_site_pair_transport, RegisteredTransport};
use super::lineage_checkpoints;
use super::{offline_snapshot, Database};
use crate::errors::DatabaseError;
use crate::legacy_site_recovery::{SitePairOutcome, SiteRefusal, VerifiedSite};

const ACTION: &str = "historical_site_lineage_enrolled";
pub const REFUSED_PREFIX: &str = "legacy site verification refused: ";

fn refused(reason: SiteRefusal) -> DatabaseError {
    DatabaseError::Other(format!("{REFUSED_PREFIX}{reason}"))
}

/// One retained `sync_records` row. The installed release wrote one for every
/// revision it published in either direction, and its daemon deleted those
/// older than 90 days about every ten minutes. `commit_map` was never pruned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LegacySyncRecord {
    pub svn_rev: i64,
    pub git_sha: String,
    /// True for Git to SVN: the revision is the bridge's own commit.
    pub outbound: bool,
}

/// One registration of the stopped installation with everything it retained.
/// `pins.mappings` holds the full-import rows of `commit_map`, which may be
/// empty. `pins.storage_sha256` is unused here: the site digest binds storage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LegacySitePair {
    pub pins: LegacyPairPins,
    pub parent_id: Option<String>,
    pub records: Vec<LegacySyncRecord>,
    /// The Git to SVN cursor (`last_git_sha_<id>`), when the old bridge wrote one.
    pub inbound_git_sha: Option<String>,
    /// False for a registration that never published or stored a cursor.
    pub retained: bool,
    /// A stored-state reason this pair cannot be verified.
    pub blocked: Option<SiteRefusal>,
    /// The full-import rows that are not ascending SVN-to-Git mappings or
    /// that a retained sync record contradicts, each with what is wrong.
    pub import_issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LegacySitePins {
    pub pairs: Vec<LegacySitePair>,
    pub storage_sha256: String,
}

fn kv(conn: &Connection, key: &str) -> Result<Option<String>, DatabaseError> {
    Ok(conn
        .query_row("SELECT value FROM kv_state WHERE key=?1", [key], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten()
        .filter(|value| !value.is_empty()))
}

fn canonical_uuid(raw: &str) -> bool {
    uuid::Uuid::parse_str(raw).is_ok_and(|id| !id.is_nil() && id.to_string() == raw)
}

fn storage_digest(conn: &Connection) -> Result<String, DatabaseError> {
    let mut hash = Sha256::new();
    for sql in [
        "SELECT json_array(id,name,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,sync_mode,enabled,sync_status,created_at,updated_at,last_svn_rev,last_git_sha,parent_id,allowed_paths,blocked_patterns) FROM repositories ORDER BY id",
        "SELECT json_array(id,repo_id,svn_rev,git_sha,direction,synced_at,svn_author,git_author) FROM commit_map ORDER BY id",
        "SELECT json_array(id,repo_id,svn_rev,git_sha,direction,status,author,message,timestamp,synced_at) FROM sync_records ORDER BY id",
    ] {
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        hash.update([0]);
        while let Some(row) = rows.next()? {
            let value: String = row.get(0)?;
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value.as_bytes());
        }
    }
    Ok(hex::encode(hash.finalize()))
}

fn read_pair(
    conn: &Connection,
    mut pair: LegacySitePair,
    state: (String, bool, String, bool),
    installed: bool,
) -> Result<LegacySitePair, DatabaseError> {
    let id = pair.pins.repo_id.clone();
    let (mode, enabled, status, unfiltered) = state;
    let mut block = |reason| {
        pair.blocked.get_or_insert(reason);
    };
    if !canonical_uuid(&id) {
        block(SiteRefusal::Registration);
    }
    if mode != "direct" || !unfiltered {
        block(SiteRefusal::PairFilteredOrIndirect);
    }
    if !((!enabled && status == "idle") || status == "error_paused") {
        block(SiteRefusal::PairNotPaused);
    }
    let unfinished: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM conflicts WHERE repo_id=?1 AND status NOT IN ('resolved','dismissed'))
          OR EXISTS(SELECT 1 FROM import_progress WHERE repo_id=?1 AND phase NOT IN ('idle','completed'))",
        [&id],
        |r| r.get(0),
    )?;
    if unfinished {
        block(SiteRefusal::UnfinishedWork);
    }
    // The installed release never wrote a handled Git baseline or a
    // no-target receipt. Enrollment writes its own for this pair and does not
    // overwrite one it cannot account for, so the preview refuses it by name.
    if installed {
        let handled: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM kv_state WHERE key='handled_git_baseline_'||?1
                OR substr(key,1,length('handled_git_no_target_'||?1||'_'))='handled_git_no_target_'||?1||'_'
                OR substr(key,1,length('handled_svn_no_target_'||?1||'_'))='handled_svn_no_target_'||?1||'_')",
            [&id],
            |r| r.get(0),
        )?;
        if handled {
            block(SiteRefusal::HandledStatePresent);
        }
    }
    let mut stmt = conn.prepare(
        "SELECT svn_rev,git_sha,direction,status FROM sync_records WHERE repo_id=?1 ORDER BY svn_rev,id",
    )?;
    let rows = stmt.query_map([&id], |r| {
        Ok((
            r.get::<_, Option<i64>>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut records = Vec::new();
    for row in rows {
        match row? {
            (Some(svn_rev), Some(git_sha), Some(direction), Some(status))
                if svn_rev > 0
                    && lower_hex(&git_sha, 40)
                    && status == "applied"
                    && matches!(direction.as_str(), "svn_to_git" | "git_to_svn") =>
            {
                records.push(LegacySyncRecord {
                    svn_rev,
                    git_sha,
                    outbound: direction == "git_to_svn",
                })
            }
            _ => block(SiteRefusal::UnsupportedSyncRecord),
        }
    }
    let mut stmt = conn.prepare(
        "SELECT svn_rev,git_sha,direction FROM commit_map WHERE repo_id=?1 ORDER BY svn_rev,id",
    )?;
    let rows = stmt.query_map([&id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut import_issues = Vec::new();
    for row in rows {
        let (svn_rev, git_sha, direction) = row?;
        // The installed full import wrote each revision to both tables, and
        // maintenance later deleted the sync record. A mapping needs no
        // record: the verifier checks it against SVN and Git as they are. A
        // retained record of the same revision must still say the same.
        let contradicted = records
            .iter()
            .any(|r| r.svn_rev == svn_rev && (r.outbound || r.git_sha != git_sha));
        if direction != "svn_to_git" {
            import_issues.push(format!("r{svn_rev}: the mapping is not an SVN-to-Git row"));
        }
        if contradicted {
            import_issues.push(format!(
                "r{svn_rev}: a retained sync record gives this revision another commit or direction"
            ));
        }
        if pair
            .pins
            .mappings
            .last()
            .is_some_and(|(previous, _)| *previous >= svn_rev)
        {
            import_issues.push(format!("r{svn_rev}: the revision is mapped more than once"));
        }
        pair.pins.mappings.push((svn_rev, git_sha));
    }
    if !import_issues.is_empty() {
        block(SiteRefusal::ImportMappingMismatch);
    }
    if !installed {
        pair.pins.scope_uuid = conn
            .query_row(
                "SELECT scope_uuid FROM repositories WHERE id=?1",
                [&id],
                |r| r.get::<_, Option<String>>(0),
            )?
            .filter(|scope| canonical_uuid(scope))
            .ok_or_else(|| refused(SiteRefusal::Registration))?;
        pair.pins.generation = crate::echo_receipt_scope::repo_echo_generation_tx(conn, &id)?;
        if pair.pins.generation < 1 {
            return Err(refused(SiteRefusal::Registration));
        }
    }
    // Scope migration copies the Git cursor to its scoped key. Read the
    // logical value in either spelling; two spellings must agree.
    let mut inbound = kv(conn, &format!("last_git_sha_{id}"))?;
    if !pair.pins.scope_uuid.is_empty() {
        let scoped = kv(conn, &format!("last_git_sha_{}", pair.pins.scope_uuid))?;
        if inbound.is_some() && scoped.is_some() && inbound != scoped {
            block(SiteRefusal::CursorContradiction);
        }
        inbound = inbound.or(scoped);
    }
    if kv(conn, &format!("last_svn_rev_{id}"))?
        .is_some_and(|value| value != pair.pins.last_svn_rev.to_string())
    {
        // The current engine holds a pair whose two SVN cursor copies differ.
        block(SiteRefusal::CursorContradiction);
    }
    pair.retained = pair.pins.last_svn_rev != 0
        || !pair.pins.last_git_sha.is_empty()
        || !records.is_empty()
        || !pair.pins.mappings.is_empty()
        || inbound.is_some();
    pair.records = records;
    pair.import_issues = import_issues;
    pair.inbound_git_sha = inbound;
    super::ordinary_writer_windows::require_quiet_for_refresh(conn, &id, &pair.pins.scope_uuid)
        .map_err(|_| refused(SiteRefusal::DatabaseNotQuiet))?;
    Ok(pair)
}

fn read_site(conn: &Connection, installed: bool) -> Result<LegacySitePins, DatabaseError> {
    super::pair_refresh_operations::require_no_pair_refresh_hold(conn, None)
        .and_then(|()| super::pair_refresh_competing_journals::require_globally_quiet(conn))
        .map_err(|_| refused(SiteRefusal::DatabaseNotQuiet))?;
    if installed {
        // History that names no current registration, and records the
        // installed releases never wrote, cannot be assigned by guessing.
        let unattributed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM (
                 SELECT repo_id FROM commit_map UNION ALL SELECT repo_id FROM sync_records
                 UNION ALL SELECT repo_id FROM conflicts WHERE status NOT IN ('resolved','dismissed')
             ) h WHERE NOT EXISTS(SELECT 1 FROM repositories r WHERE r.id=h.repo_id))
             OR EXISTS(SELECT 1 FROM sync_state) OR EXISTS(SELECT 1 FROM pr_sync_log)
             OR EXISTS(SELECT 1 FROM kv_state WHERE key GLOB 'independently_established_svn_uuid:*'
                 OR key GLOB 'import_operation_*'
                 OR ((key GLOB 'last_git_sha_*' OR key GLOB 'last_svn_rev_*') AND value NOT IN ('','0')
                     AND NOT EXISTS(SELECT 1 FROM repositories r
                         WHERE key IN ('last_git_sha_'||r.id,'last_svn_rev_'||r.id))))",
            [],
            |r| r.get(0),
        )?;
        if unattributed {
            return Err(refused(SiteRefusal::UnattributedHistory));
        }
    }
    let mut stmt = conn.prepare(
        "SELECT id,svn_url,svn_branch,svn_username,git_provider,git_api_url,git_repo,git_branch,
                last_svn_rev,last_git_sha,parent_id,sync_mode,enabled,sync_status,
                COALESCE(allowed_paths,'[]')='[]' AND COALESCE(blocked_patterns,'[]')='[]'
         FROM repositories ORDER BY id",
    )?;
    let text = |r: &rusqlite::Row, i| -> rusqlite::Result<String> {
        Ok(r.get::<_, Option<String>>(i)?.unwrap_or_default())
    };
    let rows = stmt.query_map([], |r| {
        Ok((
            LegacySitePair {
                pins: LegacyPairPins {
                    repo_id: r.get(0)?,
                    svn_url: text(r, 1)?,
                    svn_branch: text(r, 2)?,
                    svn_username: text(r, 3)?,
                    git_provider: text(r, 4)?,
                    git_api_url: text(r, 5)?,
                    git_repo: text(r, 6)?,
                    git_branch: text(r, 7)?,
                    last_svn_rev: r.get(8)?,
                    last_git_sha: text(r, 9)?,
                    import_completion_svn_rev: None,
                    import_log_entry_count: None,
                    scope_uuid: String::new(),
                    generation: 0,
                    mappings: vec![],
                    storage_sha256: String::new(),
                },
                parent_id: r.get(10)?,
                records: vec![],
                inbound_git_sha: None,
                retained: false,
                blocked: None,
                import_issues: vec![],
            },
            (
                text(r, 11)?,
                r.get::<_, bool>(12)?,
                text(r, 13)?,
                r.get(14)?,
            ),
        ))
    })?;
    let mut pairs = Vec::new();
    for row in rows {
        let (pair, state) = row?;
        pairs.push(read_pair(conn, pair, state, installed)?);
    }
    if pairs.is_empty() {
        return Err(refused(SiteRefusal::NoRegisteredPairs));
    }
    // Two pairs on one Git branch, or on one SVN path or a path inside
    // another's, would each see the other's commits as team or company work.
    // No history of such pairs can be told apart.
    let endpoints: Vec<_> = pairs
        .iter()
        .map(|pair| {
            let pins = &pair.pins;
            (
                (
                    pins.git_api_url.clone(),
                    pins.git_repo.clone(),
                    pins.git_branch.clone(),
                ),
                pins.svn_url.trim_end_matches('/').to_owned(),
                // Ends with a slash, so that `trunk` is not inside `trunk-2`.
                // The repository root contains every path.
                match pins.svn_branch.trim_matches('/') {
                    "" => String::new(),
                    path => format!("{path}/"),
                },
            )
        })
        .collect();
    for (index, pair) in pairs.iter_mut().enumerate() {
        let (git, svn_root, svn_path) = &endpoints[index];
        let shared = endpoints.iter().enumerate().any(|(other, (g, r, p))| {
            other != index
                && (g == git
                    || (r == svn_root && (p.starts_with(svn_path) || svn_path.starts_with(p))))
        });
        if shared {
            pair.blocked.get_or_insert(SiteRefusal::PairsShareEndpoint);
        }
    }
    Ok(LegacySitePins {
        pairs,
        storage_sha256: storage_digest(conn)?,
    })
}

/// Read every registration of the original installed catalog.
pub fn read_legacy_site_pins(conn: &Connection) -> Result<LegacySitePins, DatabaseError> {
    if !is_installed(conn).map_err(|_| refused(SiteRefusal::NotOriginalInstall))? {
        return Err(refused(SiteRefusal::NotOriginalInstall));
    }
    read_site(conn, true)
}

/// The registered read credentials of every pair, in the order of the pins.
pub struct SiteTransport {
    pins: LegacySitePins,
    pairs: Vec<RegisteredTransport>,
}

impl SiteTransport {
    /// Verify the whole site with only the registered endpoints and credentials.
    pub async fn verify(
        &self,
        pins: &LegacySitePins,
        mirror: &Path,
        minimum_live_revision: Option<i64>,
    ) -> anyhow::Result<VerifiedSite> {
        anyhow::ensure!(
            pins == &self.pins,
            "the registered transport belongs to another observed state"
        );
        crate::legacy_site_recovery::verify_site(pins, &self.pairs, mirror, minimum_live_revision)
            .await
    }
}

fn read_site_transport(
    conn: &Connection,
    pins: &LegacySitePins,
    session: Option<&ReviewSessionKey>,
) -> Result<SiteTransport, DatabaseError> {
    let pairs = pins
        .pairs
        .iter()
        .map(|pair| read_site_pair_transport(conn, &pair.pins, session))
        .collect::<Result<_, _>>()?;
    Ok(SiteTransport {
        pins: pins.clone(),
        pairs,
    })
}

/// Read the site for a preview or pre-open check on a stopped installation.
pub fn read_offline_site_inputs(
    path: &Path,
    session: Option<&ReviewSessionKey>,
) -> Result<(LegacySitePins, SiteTransport), DatabaseError> {
    offline_snapshot::with_recovery_snapshot(path, |conn| {
        let pins = read_legacy_site_pins(conn)?;
        let transport = read_site_transport(conn, &pins, session)?;
        Ok((pins, transport))
    })
}

fn original_view(mut pins: LegacySitePins) -> LegacySitePins {
    for pair in &mut pins.pairs {
        pair.pins.scope_uuid.clear();
        pair.pins.generation = 0;
    }
    pins
}

/// Start one verified pair from the point the site run proved: the complete
/// SVN tree at the frontier equals the Git branch tip.
///
/// The SVN cursor becomes the frontier. Every branch revision at or below it
/// is contained in that tree, so the engine never reads one of them and
/// needs no record to recognize the old bridge's own commits among them.
///
/// The Git cursor, in both of its copies, becomes the branch tip. The engine
/// resumes Git from its handled cursor and replays every commit above it that
/// has no record. The installed bridge left that cursor below commits it
/// never carried and below commits whose records it later deleted. Replaying
/// one of those writes its files over SVN content that may be newer. With the
/// cursor on the tip nothing at or below it is replayed, which loses nothing:
/// the content of every such commit is in the SVN tree at the frontier.
///
/// The engine accepts a handled Git cursor only with evidence for that exact
/// commit. The evidence written here is the engine's own no-SVN-delta
/// receipt, which states what was proved: the paths the tip commit changed
/// are in SVN at the frontier revision with the same bytes and file kind.
fn start_from_proved_point(
    conn: &Connection,
    pins: &LegacyPairPins,
    proof: &crate::legacy_site_recovery::SitePairProof,
    canonical: &lineage_checkpoints::CanonicalLineage,
    now: &str,
) -> Result<(), DatabaseError> {
    let id = &pins.repo_id;
    let tip = &proof.git_tip;
    let updated = conn.execute(
        "UPDATE repositories SET last_svn_rev=?2,last_git_sha=?3 WHERE id=?1",
        params![id, proof.enrolled_svn_rev, tip],
    )?;
    if updated != 1 {
        return Err(refused(SiteRefusal::SourceChangedDuringReview));
    }
    let upsert = "INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,?3)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at";
    conn.execute(
        upsert,
        params![
            format!("last_svn_rev_{id}"),
            proof.enrolled_svn_rev.to_string(),
            now
        ],
    )?;
    // Both spellings of the handled Git cursor, so no copy disagrees.
    crate::echo_receipt_scope::write_scoped_last_git_sha_kv(conn, id, tip, now)?;
    conn.execute(upsert, params![format!("last_git_sha_{id}"), tip, now])?;
    let projection =
        json!({"allowed_paths": Vec::<String>::new(), "blocked_patterns": Vec::<String>::new()})
            .to_string();
    let mut receipt = if proof.tip_delta.is_empty() {
        json!({"version":1,"repo_id":id,"git_sha":tip,"outcome":"empty_commit",
            "projection":projection})
    } else {
        json!({"version":3,"repo_id":id,"git_sha":tip,"outcome":"no_svn_delta",
            "projection":projection,
            "target":{"svn_revision":proof.frontier_svn_rev,"svn_uuid":canonical.svn_uuid,
                "svn_url":canonical.svn_url,"paths":proof.tip_delta,
                "semantic_projection":"regular_file_bytes_no_properties_v1"}})
    };
    receipt["evidence"] = json!("legacy_site_enrollment");
    crate::echo_receipt_scope::attach_generation_to_receipt(&mut receipt, pins.generation);
    super::repo_scope_identity::attach_scope_uuid_to_receipt(&mut receipt, &pins.scope_uuid);
    if crate::echo_suppression::verify_no_target_receipt(
        &receipt,
        id,
        tip,
        &projection,
        pins.generation,
        Some(&pins.scope_uuid),
    ) != crate::echo_suppression::NoTargetReceiptVerdict::Accepted
    {
        return Err(refused(SiteRefusal::SourceChangedDuringReview));
    }
    crate::echo_receipt_scope::write_git_no_target_receipt_kv(
        conn,
        id,
        pins.generation,
        tip,
        &receipt.to_string(),
        now,
    )
}

fn persist(conn: &Connection, site: VerifiedSite) -> Result<usize, DatabaseError> {
    let stored = read_site(conn, false)?;
    if &original_view(stored.clone()) != site.pins() {
        return Err(refused(SiteRefusal::SourceChangedDuringReview));
    }
    let review = site
        .review_sha256()
        .ok_or_else(|| refused(SiteRefusal::SourceChangedDuringReview))?;
    let mut enrolled = 0;
    for (pair, report) in stored.pairs.iter().zip(site.reports()) {
        let proof = match &report.outcome {
            SitePairOutcome::Verified(proof) => proof,
            SitePairOutcome::NoHistory => continue,
            SitePairOutcome::Refused(reason) => return Err(refused(*reason)),
        };
        let pins = &pair.pins;
        let mut canonical = proof.lineage.clone();
        if canonical.repo_id != pins.repo_id
            || report.repo_id != pins.repo_id
            || canonical.git_ref.as_deref() != Some(pins.git_branch.as_str())
        {
            return Err(refused(SiteRefusal::SourceChangedDuringReview));
        }
        canonical.scope_uuid.clone_from(&pins.scope_uuid);
        canonical.generation = pins.generation;
        // The original catalog had no canonical tables, handled Git baseline
        // or no-target receipts. Any such row was not written by this cutover.
        let occupied: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM canonical_lineage WHERE scope_uuid=?1)
              OR EXISTS(SELECT 1 FROM canonical_checkpoints WHERE scope_uuid=?1)
              OR EXISTS(SELECT 1 FROM canonical_mapping_outcomes WHERE scope_uuid=?1)
              OR EXISTS(SELECT 1 FROM kv_state WHERE key=?2
                  OR key GLOB 'handled_git_no_target_'||?1||'_*'
                  OR key GLOB 'handled_git_no_target_'||?3||'_*'
                  OR key GLOB 'handled_svn_no_target_'||?1||'_*'
                  OR key GLOB 'handled_svn_no_target_'||?3||'_*')",
            params![
                pins.scope_uuid,
                format!("handled_git_baseline_{}", pins.repo_id),
                pins.repo_id
            ],
            |r| r.get(0),
        )?;
        if occupied || proof.git_tip.len() != 40 || proof.enrolled_svn_rev < pins.last_svn_rev {
            return Err(refused(SiteRefusal::SourceChangedDuringReview));
        }
        lineage_checkpoints::pin_canonical_lineage(conn, &canonical)?;
        let now = chrono::Utc::now().to_rfc3339();
        start_from_proved_point(conn, pins, proof, &canonical, &now)?;
        let audit = json!({"version":2,"profile":"legacy_site_v2","scope_uuid":pins.scope_uuid,
            "generation":pins.generation,
            "stored_cursors":{"last_svn_rev":pins.last_svn_rev,"last_git_sha":pins.last_git_sha,
                "git_to_svn_git_sha":pair.inbound_git_sha},
            "enrolled_cursors":{"last_svn_rev":proof.enrolled_svn_rev,"last_git_sha":proof.git_tip},
            "site_storage_sha256":stored.storage_sha256,"site_review_sha256":review,
            "canonical_lineage":canonical,"provenance":proof.provenance});
        conn.execute(
            "INSERT INTO audit_log (action,svn_rev,git_sha,details,created_at,success,repo_id)
             VALUES (?1,?2,?3,?4,?5,1,?6)",
            params![
                ACTION,
                proof.enrolled_svn_rev,
                proof.git_tip,
                audit.to_string(),
                now,
                pins.repo_id
            ],
        )?;
        enrolled += 1;
    }
    Ok(enrolled)
}

/// Verify and enroll every pair of a stopped original installation. The
/// catalog migration, each pair's canonical lineage and its audit receipt
/// commit together. Any refusal rolls all of it back. Returns the number of
/// pairs enrolled; every pair stays paused.
pub fn prepare_site_cutover<F>(
    data_dir: &Path,
    review_sha256: &str,
    review_key: Option<&ReviewSessionKey>,
    verify: F,
) -> Result<usize, DatabaseError>
where
    F: FnOnce(&LegacySitePins, &SiteTransport) -> Result<VerifiedSite, DatabaseError>,
{
    let (_owner, enrolled) = Database::open_existing_for_historical_enrollment(
        data_dir,
        |tx| {
            let pins = read_legacy_site_pins(tx)?;
            let transport = read_site_transport(tx, &pins, review_key)?;
            let site = verify(&pins, &transport)?;
            if site.pins() != &pins || site.review_sha256() != Some(review_sha256) {
                return Err(refused(SiteRefusal::SourceChangedDuringReview));
            }
            Ok(site)
        },
        persist,
    )?;
    Ok(enrolled)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRUNK: &str = "23bb65a0-df0b-4d69-b9f3-1f344c13e274";
    const BRANCH: &str = "17cec3c5-56f7-48f2-bba8-c1e59bdf6db7";
    const TIP: &str = "0123456789012345678901234567890123456789";

    fn installed() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../daemon/tests/fixtures/schema-v12.sql"
        )))
        .unwrap();
        conn.execute_batch(super::super::schema::installed_team::INSTALLED_V13)
            .unwrap();
        conn.execute_batch(super::super::schema::installed_team::INSTALLED_V14)
            .unwrap();
        conn.pragma_update(None, "user_version", 14).unwrap();
        for (id, branch, parent) in [(TRUNK, "trunk", None), (BRANCH, "branches/b", Some(TRUNK))] {
            conn.execute(
                "INSERT INTO repositories(id,name,svn_url,svn_branch,git_api_url,git_repo,git_branch,
                    enabled,created_at,updated_at,last_svn_rev,last_git_sha,parent_id)
                 VALUES(?1,?1,'file:///svn',?2,'file:///git','fixture/project',?2,0,'t','t',2,?3,?4)",
                params![id, branch, TIP, parent],
            )
            .unwrap();
        }
        record(&conn, "one", TRUNK, Some(2), "svn_to_git", "applied");
        conn.execute(
            "INSERT INTO commit_map(repo_id,svn_rev,git_sha,direction,synced_at) VALUES(?1,2,?2,'svn_to_git','t')",
            params![TRUNK, TIP],
        )
        .unwrap();
        conn
    }

    fn record(
        conn: &Connection,
        id: &str,
        repo: &str,
        rev: Option<i64>,
        direction: &str,
        status: &str,
    ) {
        conn.execute(
            "INSERT INTO sync_records(id,repo_id,svn_rev,git_sha,direction,timestamp,synced_at,status)
             VALUES(?1,?2,?3,?4,?5,'t','t',?6)",
            params![id, repo, rev, TIP, direction, status],
        )
        .unwrap();
    }

    fn blocked(conn: &Connection, id: &str) -> Option<SiteRefusal> {
        let pins = read_legacy_site_pins(conn).unwrap();
        pins.pairs
            .iter()
            .find(|p| p.pins.repo_id == id)
            .unwrap()
            .blocked
    }

    #[test]
    fn every_registration_is_read_with_its_parent_records_and_import() {
        let conn = installed();
        let pins = read_legacy_site_pins(&conn).unwrap();
        let [branch, trunk] = pins.pairs.as_slice() else {
            panic!("pairs are ordered by registration id")
        };
        assert_eq!(trunk.pins.mappings, [(2, TIP.to_owned())]);
        assert_eq!(trunk.records.len(), 1);
        assert!(trunk.retained && trunk.blocked.is_none() && trunk.parent_id.is_none());
        assert_eq!(branch.parent_id.as_deref(), Some(TRUNK));
        assert!(branch.retained && branch.records.is_empty() && branch.blocked.is_none());
        assert!(branch.pins.scope_uuid.is_empty() && branch.pins.generation == 0);
        // Any change to the retained rows changes the storage digest.
        record(&conn, "two", BRANCH, Some(3), "git_to_svn", "applied");
        let changed = read_legacy_site_pins(&conn).unwrap();
        assert_ne!(changed.storage_sha256, pins.storage_sha256);
        assert!(changed.pairs[0].records[0].outbound);
    }

    #[test]
    fn stored_state_that_cannot_be_verified_blocks_only_its_pair() {
        for (sql, reason) in [
            ("UPDATE repositories SET enabled=1 WHERE id=?1", SiteRefusal::PairNotPaused),
            ("UPDATE repositories SET allowed_paths='[\"src\"]' WHERE id=?1", SiteRefusal::PairFilteredOrIndirect),
            ("UPDATE repositories SET sync_mode='pr' WHERE id=?1", SiteRefusal::PairFilteredOrIndirect),
            ("INSERT INTO conflicts(id,repo_id,file_path,conflict_type,status,created_at) VALUES('c',?1,'a','content','detected','t')", SiteRefusal::UnfinishedWork),
            ("INSERT INTO sync_records(id,repo_id,svn_rev,git_sha,direction,timestamp,synced_at,status) VALUES('f',?1,3,'abc','svn_to_git','t','t','applied')", SiteRefusal::UnsupportedSyncRecord),
            ("INSERT INTO sync_records(id,repo_id,svn_rev,git_sha,direction,timestamp,synced_at,status) VALUES('f',?1,3,'0123456789012345678901234567890123456789','svn_to_git','t','t','failed')", SiteRefusal::UnsupportedSyncRecord),
            ("INSERT INTO commit_map(repo_id,svn_rev,git_sha,direction,synced_at) VALUES(?1,9,'0123456789012345678901234567890123456789','git_to_svn','t')", SiteRefusal::ImportMappingMismatch),
            ("INSERT INTO commit_map(repo_id,svn_rev,git_sha,direction,synced_at) VALUES(?1,9,'0123456789012345678901234567890123456789','svn_to_git','t'),(?1,9,'9876543210987654321098765432109876543210','svn_to_git','t')", SiteRefusal::ImportMappingMismatch),
            ("INSERT INTO commit_map(repo_id,svn_rev,git_sha,direction,synced_at) VALUES(?1,9,'0123456789012345678901234567890123456789','svn_to_git','t');
              INSERT INTO sync_records(id,repo_id,svn_rev,git_sha,direction,timestamp,synced_at,status) VALUES('f',?1,9,'9876543210987654321098765432109876543210','svn_to_git','t','t','applied')", SiteRefusal::ImportMappingMismatch),
            ("INSERT INTO kv_state(key,value,updated_at) VALUES('last_svn_rev_'||?1,'7','t')", SiteRefusal::CursorContradiction),
        ] {
            let conn = installed();
            conn.execute_batch(&sql.replace("?1", &format!("'{BRANCH}'")))
                .unwrap();
            assert_eq!(blocked(&conn, BRANCH), Some(reason), "{sql}");
            assert_eq!(blocked(&conn, TRUNK), None, "{sql}");
        }
    }

    #[test]
    fn an_import_mapping_needs_no_sync_record() {
        // The installed daemon deleted sync records after 90 days and kept
        // `commit_map`. The mapping is read without its record.
        let conn = installed();
        conn.execute_batch("DELETE FROM sync_records").unwrap();
        let pins = read_legacy_site_pins(&conn).unwrap();
        let trunk = pins.pairs.iter().find(|p| p.pins.repo_id == TRUNK).unwrap();
        assert_eq!(trunk.pins.mappings, [(2, TIP.to_owned())]);
        assert!(trunk.records.is_empty() && trunk.blocked.is_none() && trunk.retained);
    }

    #[test]
    fn pairs_that_share_a_git_branch_or_an_svn_path_are_both_blocked() {
        for (sql, pairs) in [
            ("UPDATE repositories SET git_branch='trunk'", true),
            ("UPDATE repositories SET svn_branch='trunk'", true),
            // One path inside the other.
            ("UPDATE repositories SET svn_branch='/trunk/sub/' WHERE svn_branch<>'trunk'", true),
            // The same names in another Git repository or SVN repository are other endpoints.
            ("UPDATE repositories SET git_branch='trunk',svn_branch='trunk';
              UPDATE repositories SET git_repo='fixture/other',svn_url='file:///other' WHERE parent_id IS NULL", false),
            ("UPDATE repositories SET svn_branch='trunk-2' WHERE svn_branch<>'trunk'", false),
        ] {
            let conn = installed();
            conn.execute_batch(sql).unwrap();
            let expected = pairs.then_some(SiteRefusal::PairsShareEndpoint);
            assert_eq!(blocked(&conn, BRANCH), expected, "{sql}");
            assert_eq!(blocked(&conn, TRUNK), expected, "{sql}");
        }
    }

    #[test]
    fn history_without_a_registration_or_a_converted_catalog_refuses_the_site() {
        let refused = |conn: &Connection| read_legacy_site_pins(conn).unwrap_err().to_string();
        let conn = installed();
        record(
            &conn,
            "orphan",
            "deleted-registration",
            Some(1),
            "svn_to_git",
            "applied",
        );
        assert!(refused(&conn).ends_with("unattributed_history"));
        for sql in [
            "INSERT INTO sync_records(id,svn_rev,git_sha,direction,timestamp,synced_at,status) VALUES('n',1,'a','svn_to_git','t','t','applied')",
            "INSERT INTO kv_state(key,value,updated_at) VALUES('last_git_sha_deleted','abc','t')",
            "INSERT INTO kv_state(key,value,updated_at) VALUES('independently_established_svn_uuid:x','u','t')",
        ] {
            let conn = installed();
            conn.execute_batch(sql).unwrap();
            assert!(refused(&conn).ends_with("unattributed_history"), "{sql}");
        }
        let conn = installed();
        conn.execute_batch(
            "DELETE FROM commit_map; DELETE FROM sync_records; DELETE FROM repositories",
        )
        .unwrap();
        assert!(refused(&conn).ends_with("no_registered_pairs"));
        let conn = installed();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        super::super::schema::installed_team::upgrade_on_claim(&conn).unwrap();
        assert!(refused(&conn).ends_with("not_original_install"));
    }
}
