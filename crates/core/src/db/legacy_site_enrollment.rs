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
use super::historical_transport::{read_registered_transport, RegisteredTransport};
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
/// revision it published in either direction.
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
    for row in rows {
        let (svn_rev, git_sha, direction) = row?;
        // The installed full import wrote each revision to both tables.
        let imported = LegacySyncRecord {
            svn_rev,
            git_sha,
            outbound: false,
        };
        if direction != "svn_to_git" || !records.contains(&imported) {
            block(SiteRefusal::ImportMappingMismatch);
        }
        pair.pins
            .mappings
            .push((imported.svn_rev, imported.git_sha));
    }
    if pair.pins.mappings.windows(2).any(|w| w[0].0 >= w[1].0) {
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
        .map(|pair| read_registered_transport(conn, &pair.pins, session))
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
        // The original catalog had no canonical tables. Any row here was not
        // written by this cutover.
        let occupied: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM canonical_lineage WHERE scope_uuid=?1)
              OR EXISTS(SELECT 1 FROM canonical_checkpoints WHERE scope_uuid=?1)
              OR EXISTS(SELECT 1 FROM canonical_mapping_outcomes WHERE scope_uuid=?1)
              OR EXISTS(SELECT 1 FROM kv_state WHERE key=?2)",
            params![
                pins.scope_uuid,
                format!("handled_git_baseline_{}", pins.repo_id)
            ],
            |r| r.get(0),
        )?;
        if occupied {
            return Err(refused(SiteRefusal::SourceChangedDuringReview));
        }
        lineage_checkpoints::pin_canonical_lineage(conn, &canonical)?;
        let now = chrono::Utc::now().to_rfc3339();
        if let Some((svn_rev, git_sha)) = &proof.handled_git_baseline {
            // The engine accepts an SVN-emitted Git tip as the handled Git
            // frontier only with this record. The site proof established the
            // same fact: the tip equals SVN at the verified frontier.
            let projection =
                json!({"allowed_paths": Vec::<String>::new(), "blocked_patterns": Vec::<String>::new()})
                    .to_string();
            let baseline = json!({"version":1,"repo_id":pins.repo_id,"git_sha":git_sha,
                "svn_rev":svn_rev,"projection":projection});
            conn.execute(
                "INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,?3)",
                params![
                    format!("handled_git_baseline_{}", pins.repo_id),
                    baseline.to_string(),
                    now
                ],
            )?;
        }
        let audit = json!({"version":1,"profile":"legacy_site_v1","scope_uuid":pins.scope_uuid,
            "generation":pins.generation,"last_svn_rev":pins.last_svn_rev,
            "site_storage_sha256":stored.storage_sha256,"site_review_sha256":review,
            "canonical_lineage":canonical,"provenance":proof.provenance});
        conn.execute(
            "INSERT INTO audit_log (action,svn_rev,git_sha,details,created_at,success,repo_id)
             VALUES (?1,?2,?3,?4,?5,1,?6)",
            params![
                ACTION,
                pins.last_svn_rev,
                pins.last_git_sha,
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
            ("INSERT INTO commit_map(repo_id,svn_rev,git_sha,direction,synced_at) VALUES(?1,9,'0123456789012345678901234567890123456789','svn_to_git','t')", SiteRefusal::ImportMappingMismatch),
            ("INSERT INTO kv_state(key,value,updated_at) VALUES('last_svn_rev_'||?1,'7','t')", SiteRefusal::CursorContradiction),
        ] {
            let conn = installed();
            conn.execute(sql, [BRANCH]).unwrap();
            assert_eq!(blocked(&conn, BRANCH), Some(reason), "{sql}");
            assert_eq!(blocked(&conn, TRUNK), None, "{sql}");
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
