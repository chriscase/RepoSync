//! Read-only verification of a whole legacy/team-install site: every pair in
//! the stopped database, against one SVN repository UUID at one pinned HEAD
//! revision and one complete Git mirror.
//!
//! The single-pair verifier replays a pure full import revision by revision
//! from a plain branch creation. A site that kept syncing has more history
//! than that, and branch pairs start at an `svn copy`. This verifier proves a
//! different, sufficient statement for each pair:
//!
//! 1. The registered SVN path is one unreplaced incarnation. Its creation is a
//!    plain add, or an unmodified copy of another registered pair's path at a
//!    revision inside that pair's own verified incarnation.
//! 2. Every retained record names a revision of that incarnation and a commit
//!    in the registered Git branch. The bridge's own SVN commits name their
//!    Git commits, and its own Git commits name their SVN revisions, with the
//!    installed release's markers.
//! 3. Nothing is unaccounted for up to a frontier revision, and the complete
//!    SVN tree at that frontier equals the Git branch tip.
//! 4. For a copy, the Git branch forks from the parent pair's branch at a
//!    commit whose tree equals the SVN branch at its creation, and none of the
//!    pair's records lies at or below that fork.
//! 5. A full import retained in `commit_map` still passes the single-pair
//!    revision-by-revision replay.
//!
//! Anything else is refused by name, and one refused pair refuses the site.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use anyhow::{ensure, Context, Result};
use git2::{Oid, Repository};
use serde::Serialize;
use serde_json::{json, Value};

use crate::db::historical_transport::RegisteredTransport;
use crate::db::legacy_site_enrollment::{LegacySitePair, LegacySitePins};
use crate::db::lineage_checkpoints::CanonicalLineage;
use crate::errors::SvnError;
use crate::legacy_svn_recovery::{
    branch_log_at, branch_url, digest, history_digest, mapped_trees, observe_svn, oid, open_mirror,
    registered_ref, BranchLog,
};
use crate::pair_refresh::svn_preparation::{verify_refresh_svn_tree, visible_checkout_properties};
use crate::pair_refresh::svn_visibility::{observe_subtree, require_empty_visible_ancestors};
use crate::svn::{SvnClient, SvnInfo};

const MARKER: &str = "[reposync]";

macro_rules! site_refusals {
    ($($variant:ident => $name:literal, $explain:literal;)*) => {
        /// A named reason the site, or one of its pairs, cannot be upgraded
        /// together. Names are stable; operators look them up in
        /// docs/troubleshooting.md.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum SiteRefusal { $($variant,)* }
        impl SiteRefusal {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];
            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $name,)* }
            }
            pub fn from_name(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$variant),)* _ => None }
            }
            pub fn explain(self) -> &'static str {
                match self { $(Self::$variant => $explain,)* }
            }
        }
    };
}

site_refusals! {
    NotOriginalInstall => "not_original_install",
        "The database is not an original, unmigrated legacy/team-install catalog.";
    DatabaseNotQuiet => "database_not_quiet",
        "The database records an unfinished writer window, refresh or import journal.";
    UnattributedHistory => "unattributed_history",
        "The database holds history, cursors or identity records that name no current registration.";
    NoRegisteredPairs => "no_registered_pairs",
        "The database has no registered pair.";
    SeveralRepositories => "several_repositories",
        "The pairs do not all use one SVN repository root and one Git repository.";
    GitMirrorUnusable => "git_mirror_unusable",
        "The supplied directory is not a complete, standalone bare Git mirror.";
    SourceChangedDuringReview => "source_changed_during_review",
        "SVN, Git or the database differs from the reviewed evidence, or changed while it was read.";
    Registration => "registration",
        "The registration's identifier, endpoints, branch names or credential context are not supported.";
    PairFilteredOrIndirect => "pair_filtered_or_indirect",
        "The pair is not a direct, unfiltered pair.";
    PairNotPaused => "pair_not_paused",
        "The pair is not paused.";
    UnfinishedWork => "unfinished_work",
        "The pair has an unresolved conflict or an unfinished import.";
    UnsupportedSyncRecord => "unsupported_sync_record",
        "A retained sync record is not a complete applied SVN-to-Git or Git-to-SVN mapping.";
    ImportMappingMismatch => "import_mapping_mismatch",
        "The retained full-import mappings and sync records disagree.";
    CursorContradiction => "cursor_contradiction",
        "Two stored copies of one cursor disagree.";
    CursorMissing => "cursor_missing",
        "The pair has retained history but no usable SVN revision and Git commit cursor.";
    SvnHistoryUnreadable => "svn_history_unreadable",
        "The registered SVN branch could not be read at the pinned revision of the one site repository.";
    SvnBranchReplaced => "svn_branch_replaced",
        "The SVN branch path, or one of its parent directories, was replaced, copied over or restored from its own history.";
    HistoryPredatesBranch => "history_predates_branch",
        "A retained cursor or mapping is older than the current SVN branch path, which was deleted and recreated or recorded against other history.";
    MappingOutsideBranchHistory => "mapping_outside_branch_history",
        "A retained mapping names a revision that did not change this SVN branch.";
    SyncRecordMismatch => "sync_record_mismatch",
        "The retained sync records contradict each other or the stored SVN cursor.";
    SvnHistoryMismatch => "svn_history_mismatch",
        "A revision recorded as the bridge's own commit does not name the recorded Git commit.";
    GitRefUnreadable => "git_ref_unreadable",
        "The registered Git branch could not be read, or the mirror and the registered repository disagree about its tip.";
    GitHistoryMismatch => "git_history_mismatch",
        "The Git branch does not contain the recorded commits, or they do not name their recorded SVN revisions.";
    UnsyncedGitCommits => "unsynced_git_commits",
        "The Git branch has commits the old bridge had not handled, or its stored Git cursor is not in the branch.";
    InterleavedPendingRevision => "interleaved_pending_revision",
        "An SVN revision the old bridge had not handled precedes one of its own commits.";
    GitCursorUnproven => "git_cursor_unproven",
        "The stored Git cursors are in a shape the current engine would hold as ambiguous_checkpoint.";
    ImportOnCopiedBranch => "import_on_copied_branch",
        "A full import was recorded for a branch whose SVN path began as a copy.";
    ImportHistoryMismatch => "import_history_mismatch",
        "The retained full import does not replay: an imported revision's tree and its Git commit differ, or the imported Git history is not linear.";
    ContentDiffers => "content_differs",
        "The files of the SVN branch at its verified frontier and of the Git branch tip differ.";
    SvnTreeUnsupported => "svn_tree_unsupported",
        "The SVN branch, or a directory above it, carries properties or entries this verification cannot compare with Git, such as svn:mergeinfo, svn:ignore, svn:eol-style, svn:keywords or svn:externals.";
    CopyModifiedAtCreation => "copy_modified_at_creation",
        "The revision that copied the SVN branch also changed files inside it.";
    CopySourceUnregistered => "copy_source_unregistered",
        "The SVN branch is a copy of a path that is not a registered pair.";
    CopySourceDiffersFromRecordedParent => "copy_source_differs_from_recorded_parent",
        "The SVN branch is a copy of a different pair's path than the parent the database recorded.";
    ParentWithoutCopy => "parent_without_copy",
        "The database records a parent pair, but the SVN branch was not created as a copy.";
    CopySourceOutsideParentHistory => "copy_source_outside_parent_history",
        "The SVN branch was copied from a revision older than the parent pair's current SVN path.";
    GitBranchUnrelatedToParent => "git_branch_unrelated_to_parent",
        "The Git branch does not fork from the parent pair's Git branch.";
    CopyPointDiffersFromGitFork => "copy_point_differs_from_git_fork",
        "The files of the SVN branch at its creation and of the Git commit where its branch forks from the parent differ.";
    ParentPairRefused => "parent_pair_refused",
        "The pair this branch was copied from was not verified.";
}

impl std::fmt::Display for SiteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for SiteRefusal {}

impl Serialize for SiteRefusal {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl SiteRefusal {
    /// VCS and SQLite errors may contain private locations or output. Only a
    /// fixed name crosses the proof boundary.
    pub fn classify(error: &anyhow::Error, fallback: Self) -> Self {
        error.downcast_ref::<Self>().copied().unwrap_or(fallback)
    }
}

/// What the site run established for one verified pair.
#[derive(Debug, Clone)]
pub struct SitePairProof {
    /// The identity to pin. Scope and generation are assigned at enrollment.
    pub lineage: CanonicalLineage,
    /// The registered pair whose SVN path this branch was copied from.
    pub lineage_parent: Option<String>,
    pub fork_git_sha: Option<String>,
    /// The last branch revision the old bridge had handled.
    pub frontier_svn_rev: i64,
    pub git_tip: String,
    /// Later SVN revisions, left for the resumed sync.
    pub pending_svn_revisions: usize,
    pub record_count: usize,
    /// Set when the pair only ever published from SVN to Git, so the old
    /// bridge wrote no handled Git cursor.
    pub handled_git_baseline: Option<(i64, String)>,
    pub provenance: Value,
}

#[derive(Debug, Clone)]
pub enum SitePairOutcome {
    Verified(Box<SitePairProof>),
    /// The registration never published. Nothing is enrolled for it.
    NoHistory,
    Refused(SiteRefusal),
}

#[derive(Debug, Clone)]
pub struct SitePairReport {
    pub repo_id: String,
    pub svn_branch: String,
    pub git_branch: String,
    pub outcome: SitePairOutcome,
}

#[derive(Debug)]
pub struct VerifiedSite {
    pins: LegacySitePins,
    svn_uuid: Option<String>,
    floor: i64,
    reports: Vec<SitePairReport>,
    review: Option<String>,
}

impl VerifiedSite {
    pub fn pins(&self) -> &LegacySitePins {
        &self.pins
    }
    pub fn reports(&self) -> &[SitePairReport] {
        &self.reports
    }
    pub fn svn_uuid(&self) -> Option<&str> {
        self.svn_uuid.as_deref()
    }
    /// The pinned SVN HEAD of a preview, or the reviewed lower bound at apply.
    pub fn reviewed_svn_floor(&self) -> i64 {
        self.floor
    }
    /// Present only when no pair was refused.
    pub fn review_sha256(&self) -> Option<&str> {
        self.review.as_deref()
    }
}

struct Observed<'a> {
    pair: &'a LegacySitePair,
    transport: &'a RegisteredTransport,
    client: SvnClient,
    /// The branch at the pinned site revision.
    info: SvnInfo,
    log: BranchLog,
    reference: String,
    tip: Oid,
}

struct Proved {
    created: i64,
    tip: Oid,
    frontier: i64,
    log_digest: String,
}

fn git_registration(transport: &RegisteredTransport) -> Result<(reqwest::Url, String)> {
    let pins = transport.pair();
    let expected = crate::git::derive_git_remote_url(&pins.git_api_url, None, &pins.git_repo);
    let url = reqwest::Url::parse(&expected)?;
    let plain = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    ensure!(
        transport.git_url() == expected
            && url.as_str() == expected
            && matches!(url.scheme(), "file" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && pins.git_repo.split('/').count() == 2
            && pins.git_repo.split('/').all(plain),
        "unsupported Git registration"
    );
    let remote = url.scheme() != "file" || !pins.svn_url.starts_with("file://");
    ensure!(
        !remote || transport.context_digest().is_some_and(|v| v.len() == 64),
        "remote credential context is not bound to this review"
    );
    let reference = format!("refs/heads/{}", pins.git_branch);
    ensure!(
        !pins.git_branch.starts_with("refs/") && git2::Reference::is_valid_name(&reference),
        "unsupported registered Git branch"
    );
    Ok((url, reference))
}

/// Read one pair's SVN incarnation at the pinned site revision and its Git tip.
async fn observe<'a>(
    pair: &'a LegacySitePair,
    transport: &'a RegisteredTransport,
    site: &mut Option<(i64, String)>,
    floor: Option<i64>,
    repo: &Repository,
) -> Result<Observed<'a>> {
    let pins = &pair.pins;
    let registration = (|| -> Result<_> {
        let url = branch_url(pins)?;
        let client = transport.svn_client()?;
        ensure!(
            client.url() == url
                && (pins.svn_url.starts_with("file://")
                    || client.source_username() == pins.svn_username),
            "SVN source differs from registration"
        );
        let (git_url, reference) = git_registration(transport)?;
        Ok((client, git_url, reference))
    })();
    let (client, git_url, reference) = registration.context(SiteRefusal::Registration)?;
    ensure!(
        pins.last_svn_rev >= 1 && oid(&pins.last_git_sha).is_ok(),
        SiteRefusal::CursorMissing
    );
    let live = client.info().await?;
    ensure!(
        live.root_url == pins.svn_url
            && live.url == client.url()
            && uuid::Uuid::parse_str(&live.uuid)
                .is_ok_and(|id| !id.is_nil() && id.to_string() == live.uuid),
        "SVN repository identity or location differs"
    );
    // One repository UUID and one HEAD revision for the whole site.
    let (head, uuid) = site.get_or_insert_with(|| (live.latest_rev, live.uuid.clone()));
    ensure!(
        live.uuid == *uuid && live.latest_rev >= *head,
        "SVN repository identity differs between pairs"
    );
    ensure!(
        floor.is_none_or(|floor| *head >= floor) && pins.last_svn_rev <= *head,
        SiteRefusal::SourceChangedDuringReview
    );
    let info = client.info_at_rev(*head).await?;
    ensure!(
        info.uuid == live.uuid
            && info.url == live.url
            && info.root_url == live.root_url
            && info.latest_rev == *head,
        "pinned SVN identity differs"
    );
    let log = branch_log_at(&client, &info, &pins.svn_branch, true).await?;
    let tip = repo
        .find_reference(&reference)
        .ok()
        .and_then(|r| r.target())
        .context(SiteRefusal::GitRefUnreadable)?;
    registered_ref(&git_url, &reference, tip, transport.git_token())
        .context(SiteRefusal::GitRefUnreadable)?;
    Ok(Observed {
        pair,
        transport,
        client,
        info,
        log,
        reference,
        tip,
    })
}

fn names_revision(message: &str, revision: i64) -> bool {
    let needle = format!("from SVN r{revision}");
    message.contains(MARKER)
        && message.match_indices(&needle).any(|(at, _)| {
            !message[at + needle.len()..]
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_digit())
        })
}

/// One complete pegged checkout compared with one Git tree: all bytes,
/// executable bits, directories and visible properties.
async fn snapshot_equals(
    seen: &Observed<'_>,
    revision: i64,
    mirror: &Path,
    tree: Oid,
) -> Result<Value> {
    let checkout = observe_subtree(&seen.client, revision).await?;
    let pinned = checkout.info();
    ensure!(
        pinned.uuid == seen.info.uuid
            && pinned.url == seen.info.url
            && pinned.root_url == seen.info.root_url,
        "pegged SVN snapshot identity differs"
    );
    require_empty_visible_ancestors(&seen.client, pinned).await?;
    let properties = visible_checkout_properties(&seen.client, checkout.path(), pinned).await?;
    verify_refresh_svn_tree(
        mirror,
        &tree.to_string(),
        checkout.path(),
        &properties,
        None,
        &format!("/{}", seen.pair.pins.svn_branch),
    )?;
    Ok(json!({"revision": revision, "git_tree": tree.to_string(),
        "nodes": checkout.node_count(), "properties_sha256": digest(&properties)?}))
}

/// Name why a snapshot comparison failed without passing on its text.
fn snapshot_refusal(error: anyhow::Error, differs: SiteRefusal) -> SiteRefusal {
    match error.downcast_ref::<SvnError>() {
        Some(SvnError::LineageRefused { detail, .. })
            if matches!(
                detail.as_str(),
                "SVN and Git tree paths differ"
                    | "SVN content differs from pinned Git tree"
                    | "SVN executable property differs from Git mode"
            ) =>
        {
            differs
        }
        Some(SvnError::LineageRefused { .. }) => SiteRefusal::SvnTreeUnsupported,
        _ => SiteRefusal::SvnHistoryUnreadable,
    }
}

fn first_parent_chain(repo: &Repository, tip: Oid) -> Result<Vec<Oid>> {
    let mut chain = Vec::new();
    let mut next = Some(tip);
    while let Some(id) = next {
        chain.push(id);
        next = repo.find_commit(id)?.parent_ids().next();
    }
    Ok(chain)
}

async fn prove(
    seen: &Observed<'_>,
    pairs: &[LegacySitePair],
    proved: &BTreeMap<String, Proved>,
    mirror: &Path,
    repo: &Repository,
) -> Result<(SitePairProof, Proved)> {
    let pair = seen.pair;
    let pins = &pair.pins;
    let entries = &seen.log.entries;
    let identity = &seen.log.identity;
    let created = entries[0].revision;
    let branch = format!("/{}", pins.svn_branch);
    let by_rev: BTreeMap<i64, _> = entries.iter().map(|e| (e.revision, e)).collect();
    let tip = seen.tip;
    let within = |descendant: Oid, id: Oid| -> Result<bool> {
        Ok(id == descendant || repo.graph_descendant_of(descendant, id)?)
    };

    // A path restored from its own earlier history is a replacement.
    ensure!(
        identity
            .copy_from_path
            .as_deref()
            .is_none_or(|source| source.trim_start_matches('/') != pins.svn_branch),
        SiteRefusal::SvnBranchReplaced
    );
    // The cursor and every mapping must belong to this incarnation. A path
    // that was deleted and recreated starts a new, later incarnation.
    ensure!(
        pins.last_svn_rev >= created
            && pair.records.iter().all(|r| r.svn_rev >= created)
            && pins.mappings.iter().all(|(rev, _)| *rev >= created),
        SiteRefusal::HistoryPredatesBranch
    );

    // Each record against both live histories.
    let mut revisions = BTreeSet::new();
    let mut emitted = HashSet::new();
    let mut commits = Vec::with_capacity(pair.records.len());
    let mut unchanged = 0;
    for record in &pair.records {
        ensure!(
            revisions.insert(record.svn_rev),
            SiteRefusal::SyncRecordMismatch
        );
        let entry = by_rev
            .get(&record.svn_rev)
            .context(SiteRefusal::MappingOutsideBranchHistory)?;
        let id = oid(&record.git_sha).context(SiteRefusal::GitHistoryMismatch)?;
        let commit = repo
            .find_commit(id)
            .ok()
            .context(SiteRefusal::GitHistoryMismatch)?;
        ensure!(
            within(tip, id).unwrap_or(false),
            SiteRefusal::GitHistoryMismatch
        );
        let mut named = record.outbound;
        if record.outbound {
            // The bridge's own SVN commit names the Git commit it carried.
            let named = format!("{MARKER} synced from Git {}", &record.git_sha[..8]);
            ensure!(
                record.svn_rev > created && entry.message.contains(&named),
                SiteRefusal::SvnHistoryMismatch
            );
        } else {
            // The bridge's own Git commit names the SVN revision it carried.
            ensure!(
                record.svn_rev <= pins.last_svn_rev,
                SiteRefusal::SyncRecordMismatch
            );
            // The installed release also recorded a revision that changed
            // nothing in Git, at the Git head of that moment. Such a commit
            // names no revision and is never counted as the bridge's own.
            if names_revision(
                &String::from_utf8_lossy(commit.message_bytes()),
                record.svn_rev,
            ) {
                emitted.insert(id);
                named = true;
            } else {
                unchanged += 1;
            }
        }
        commits.push((id, named));
    }

    // The frontier: the last branch revision the old bridge had handled.
    // After the SVN cursor only the bridge's own commits count as handled,
    // and an unhandled revision may not precede one of them.
    let mut frontier = created;
    let mut pending = 0;
    for entry in entries {
        let own = pair
            .records
            .iter()
            .any(|r| r.outbound && r.svn_rev == entry.revision);
        if entry.revision <= pins.last_svn_rev || own {
            ensure!(pending == 0, SiteRefusal::InterleavedPendingRevision);
            frontier = entry.revision;
        } else {
            pending += 1;
        }
    }

    // Git: the stored cursor is in the branch, and everything above it is the
    // bridge's own SVN-to-Git commit.
    let column = oid(&pins.last_git_sha).context(SiteRefusal::CursorMissing)?;
    ensure!(
        repo.find_commit(column).is_ok() && within(tip, column).unwrap_or(false),
        SiteRefusal::UnsyncedGitCommits
    );
    let mut walk = repo.revwalk()?;
    walk.push(tip)?;
    walk.hide(column)?;
    for id in walk {
        ensure!(emitted.contains(&id?), SiteRefusal::UnsyncedGitCommits);
    }

    // The stored Git cursor shapes the current engine accepts. Any other
    // shape would upgrade into an `ambiguous_checkpoint` hold.
    let outbound = |sha: &str| pair.records.iter().any(|r| r.outbound && r.git_sha == sha);
    let inbound = |sha: &str| {
        pair.records
            .iter()
            .rfind(|r| !r.outbound && r.git_sha == sha)
    };
    let any_outbound = pair.records.iter().any(|r| r.outbound);
    let mut handled_git_baseline = None;
    let accepted = match pair.inbound_git_sha.as_deref() {
        Some(handled) if handled == pins.last_git_sha => {
            outbound(handled) || (inbound(handled).is_some() && !any_outbound)
        }
        Some(handled) => {
            (outbound(handled) || inbound(handled).is_some())
                && inbound(&pins.last_git_sha).is_some()
                && oid(handled).is_ok_and(|id| within(column, id).unwrap_or(false))
        }
        None => match inbound(&pins.last_git_sha) {
            Some(record) if !any_outbound => {
                handled_git_baseline = Some((record.svn_rev, record.git_sha.clone()));
                true
            }
            Some(_) => false,
            None => pair.records.is_empty(),
        },
    };
    ensure!(accepted, SiteRefusal::GitCursorUnproven);

    // A retained full import keeps the single-pair proof: every imported
    // revision is checked out and compared with its linear Git commit.
    let mut import = Value::Null;
    if let Some((revision, sha)) = pins.mappings.last() {
        ensure!(
            identity.copy_from_path.is_none(),
            SiteRefusal::ImportOnCopiedBranch
        );
        let mut prefix = pins.clone();
        prefix.last_svn_rev = *revision;
        prefix.last_git_sha.clone_from(sha);
        let trees = mapped_trees(&prefix, mirror).context(SiteRefusal::ImportHistoryMismatch)?;
        let replay = observe_svn(&seen.client, &pins.svn_url, &prefix, mirror, &trees)
            .await
            .context(SiteRefusal::ImportHistoryMismatch)?;
        ensure!(
            replay.identity == *identity,
            SiteRefusal::ImportHistoryMismatch
        );
        import = json!({"through_revision": revision, "mapping_count": trees.len(),
            "branch_log_sha256": replay.log, "projected_trees_sha256": replay.snapshots});
    }

    // Content: complete SVN tree at the frontier equals the Git tip.
    let tip_tree = repo.find_commit(tip)?.tree_id();
    let frontier_snapshot = snapshot_equals(seen, frontier, mirror, tip_tree)
        .await
        .map_err(|e| snapshot_refusal(e, SiteRefusal::ContentDiffers))?;

    // Copy origin: source, revision, relation to the parent pair, Git fork.
    let mut lineage_parent = None;
    let mut fork = None;
    let mut copy_snapshot = Value::Null;
    match (&identity.copy_from_path, identity.copy_from_rev) {
        (Some(source), Some(revision)) => {
            let source = source.trim_start_matches('/');
            let prefix = format!("{branch}/");
            ensure!(
                !entries[0]
                    .changed_paths
                    .iter()
                    .any(|p| p.path.starts_with(&prefix)),
                SiteRefusal::CopyModifiedAtCreation
            );
            let parent = pairs
                .iter()
                .find(|p| p.pins.svn_branch == source)
                .context(SiteRefusal::CopySourceUnregistered)?;
            ensure!(
                pair.parent_id
                    .as_ref()
                    .is_none_or(|id| *id == parent.pins.repo_id),
                SiteRefusal::CopySourceDiffersFromRecordedParent
            );
            let verified = proved
                .get(&parent.pins.repo_id)
                .context(SiteRefusal::ParentPairRefused)?;
            // The parent's verified incarnation reaches back to its creation
            // without replacement, so the source at this revision is that
            // same path.
            ensure!(
                revision >= verified.created && revision < created,
                SiteRefusal::CopySourceOutsideParentHistory
            );
            let trunk: HashSet<Oid> = first_parent_chain(repo, verified.tip)?
                .into_iter()
                .collect();
            let base = first_parent_chain(repo, tip)?
                .into_iter()
                .find(|id| trunk.contains(id))
                .context(SiteRefusal::GitBranchUnrelatedToParent)?;
            // Work recorded for this pair lies above the fork. A record at
            // or below it would belong to the parent's history.
            for (id, named) in &commits {
                // A revision recorded as changing nothing may sit on the fork itself.
                ensure!(
                    (!named && *id == base) || !within(base, *id).unwrap_or(true),
                    SiteRefusal::GitHistoryMismatch
                );
            }
            copy_snapshot =
                snapshot_equals(seen, created, mirror, repo.find_commit(base)?.tree_id())
                    .await
                    .map_err(|e| snapshot_refusal(e, SiteRefusal::CopyPointDiffersFromGitFork))?;
            lineage_parent = Some(parent.pins.repo_id.clone());
            fork = Some(base.to_string());
        }
        _ => ensure!(pair.parent_id.is_none(), SiteRefusal::ParentWithoutCopy),
    }

    let through: Vec<_> = entries
        .iter()
        .filter(|e| e.revision <= frontier)
        .cloned()
        .collect();
    let log_digest = history_digest(&seen.log.xml, &through, frontier)?;
    let provenance = json!({
        "profile": "legacy_site_pair_v1",
        "source": "planned_cutover",
        "credential_context_sha256": seen.transport.context_digest(),
        "svn_uuid": identity.uuid,
        "svn_root_url": identity.root_url,
        "svn_branch": identity.branch_path,
        "creation_revision": created,
        "copy_from_path": identity.copy_from_path,
        "copy_from_revision": identity.copy_from_rev,
        "lineage_parent": lineage_parent,
        "git_fork_sha": fork,
        "copy_point": copy_snapshot,
        "git_url": seen.transport.git_url(),
        "git_ref": seen.reference,
        "git_tip": tip.to_string(),
        "last_svn_rev": pins.last_svn_rev,
        "last_git_sha": pins.last_git_sha,
        "handled_git_baseline": handled_git_baseline,
        "record_count": pair.records.len(),
        "unchanged_record_count": unchanged,
        "frontier": frontier_snapshot,
        "branch_log_sha256": log_digest,
        "import": import,
        "git_mirror_location_sha256": digest(&mirror)?,
    });
    let lineage = CanonicalLineage {
        scope_uuid: String::new(),
        generation: 0,
        repo_id: pins.repo_id.clone(),
        svn_uuid: identity.uuid.clone(),
        svn_root_url: identity.root_url.clone(),
        svn_url: identity.url.clone(),
        svn_branch_path: identity.branch_path.clone(),
        incarnation_created_rev: identity.incarnation_created_rev,
        copy_from_path: identity.copy_from_path.clone(),
        copy_from_rev: identity.copy_from_rev,
        git_baseline_sha: Some(pins.last_git_sha.clone()),
        git_ref: Some(pins.git_branch.clone()),
        projection_version: String::new(),
        policy_hash: String::new(),
    };
    Ok((
        SitePairProof {
            lineage,
            lineage_parent,
            fork_git_sha: fork,
            frontier_svn_rev: frontier,
            git_tip: tip.to_string(),
            pending_svn_revisions: pending,
            record_count: pair.records.len(),
            handled_git_baseline,
            provenance,
        },
        Proved {
            created,
            tip,
            frontier,
            log_digest,
        },
    ))
}

/// The same incarnation and Git tip must still be there after the review.
/// SVN HEAD may advance: later revisions wait for the resumed sync.
async fn still_current(
    seen: &Observed<'_>,
    proved: &Proved,
    head: i64,
    repo: &Repository,
) -> Result<()> {
    let after = seen.client.info().await?;
    ensure!(
        after.latest_rev >= head
            && after.uuid == seen.info.uuid
            && after.url == seen.info.url
            && after.root_url == seen.info.root_url,
        "SVN source changed during review"
    );
    let log = branch_log_at(&seen.client, &after, &seen.pair.pins.svn_branch, true).await?;
    let through: Vec<_> = log
        .entries
        .iter()
        .filter(|e| e.revision <= proved.frontier)
        .cloned()
        .collect();
    ensure!(
        log.identity == seen.log.identity
            && history_digest(&log.xml, &through, proved.frontier)? == proved.log_digest
            && repo.find_reference(&seen.reference)?.target() == Some(proved.tip),
        "history changed during review"
    );
    let (git_url, reference) = git_registration(seen.transport)?;
    registered_ref(&git_url, &reference, proved.tip, seen.transport.git_token())
}

pub(crate) async fn verify_site(
    pins: &LegacySitePins,
    transports: &[RegisteredTransport],
    mirror: &Path,
    minimum_live_revision: Option<i64>,
) -> Result<VerifiedSite> {
    ensure!(
        pins.pairs.len() == transports.len()
            && pins
                .pairs
                .iter()
                .zip(transports)
                .all(|(pair, transport)| &pair.pins == transport.pair()),
        "the registered transports belong to another observed state"
    );
    let first = &pins
        .pairs
        .first()
        .context(SiteRefusal::NoRegisteredPairs)?
        .pins;
    ensure!(
        pins.pairs.iter().all(|p| p.pins.svn_url == first.svn_url
            && p.pins.git_provider == first.git_provider
            && p.pins.git_api_url == first.git_api_url
            && p.pins.git_repo == first.git_repo),
        SiteRefusal::SeveralRepositories
    );
    let mirror = mirror
        .canonicalize()
        .ok()
        .context(SiteRefusal::GitMirrorUnusable)?;
    let repo = open_mirror(&mirror)
        .ok()
        .context(SiteRefusal::GitMirrorUnusable)?;

    let mut site = None;
    let mut outcomes: Vec<Option<SitePairOutcome>> = Vec::with_capacity(pins.pairs.len());
    let mut observed = Vec::new();
    for (index, (pair, transport)) in pins.pairs.iter().zip(transports).enumerate() {
        let outcome = if let Some(reason) = pair.blocked {
            Some(SitePairOutcome::Refused(reason))
        } else if !pair.retained {
            Some(SitePairOutcome::NoHistory)
        } else {
            match observe(pair, transport, &mut site, minimum_live_revision, &repo).await {
                Ok(seen) => {
                    observed.push((index, seen));
                    None
                }
                Err(error) => Some(SitePairOutcome::Refused(SiteRefusal::classify(
                    &error,
                    SiteRefusal::SvnHistoryUnreadable,
                ))),
            }
        };
        outcomes.push(outcome);
    }

    // A copy is always younger than its source, so creation order verifies
    // every parent before its children.
    observed.sort_by_key(|(_, seen)| seen.log.entries[0].revision);
    let head = site.as_ref().map(|(head, _)| *head);
    let mut proved = BTreeMap::new();
    for (index, seen) in &observed {
        outcomes[*index] = Some(
            match prove(seen, &pins.pairs, &proved, &mirror, &repo).await {
                Ok((proof, state)) => {
                    proved.insert(seen.pair.pins.repo_id.clone(), state);
                    SitePairOutcome::Verified(Box::new(proof))
                }
                Err(error) => SitePairOutcome::Refused(SiteRefusal::classify(
                    &error,
                    SiteRefusal::SvnHistoryUnreadable,
                )),
            },
        );
    }
    // After the last pair is read, every verified pair must still be as verified.
    for (index, seen) in &observed {
        if let Some(state) = proved.get(&seen.pair.pins.repo_id) {
            if still_current(seen, state, head.unwrap_or(0), &repo)
                .await
                .is_err()
            {
                outcomes[*index] = Some(SitePairOutcome::Refused(
                    SiteRefusal::SourceChangedDuringReview,
                ));
            }
        }
    }

    let reports: Vec<SitePairReport> = pins
        .pairs
        .iter()
        .zip(outcomes)
        .map(|(pair, outcome)| SitePairReport {
            repo_id: pair.pins.repo_id.clone(),
            svn_branch: pair.pins.svn_branch.clone(),
            git_branch: pair.pins.git_branch.clone(),
            outcome: outcome.unwrap_or(SitePairOutcome::Refused(SiteRefusal::SvnHistoryUnreadable)),
        })
        .collect();
    let floor = minimum_live_revision.or(head).unwrap_or(0);
    let svn_uuid = site.map(|(_, uuid)| uuid);
    let complete = !reports
        .iter()
        .any(|r| matches!(r.outcome, SitePairOutcome::Refused(_)));
    let review = if complete {
        let evidence: Vec<Value> = reports
            .iter()
            .map(|report| match &report.outcome {
                SitePairOutcome::Verified(proof) => proof.provenance.clone(),
                _ => Value::Null,
            })
            .collect();
        Some(digest(&(
            "legacy_site_review_v1",
            pins,
            floor,
            &svn_uuid,
            evidence,
        ))?)
    } else {
        None
    };
    Ok(VerifiedSite {
        pins: pins.clone(),
        svn_uuid,
        floor,
        reports,
        review,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_refusal_has_one_stable_name_and_an_operator_entry() {
        let guide = include_str!("../../../docs/troubleshooting.md");
        let mut names = BTreeSet::new();
        for refusal in SiteRefusal::ALL {
            let name = refusal.name();
            assert!(names.insert(name), "{name}");
            assert_eq!(SiteRefusal::from_name(name), Some(*refusal));
            assert_eq!(refusal.to_string(), name);
            assert!(
                name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{name}"
            );
            assert!(
                guide.contains(&format!("| `{name}` | {} |", refusal.explain())),
                "{name}"
            );
        }
        assert_eq!(SiteRefusal::from_name("content differs"), None);
    }

    #[test]
    fn a_bridge_commit_names_exactly_its_own_revision() {
        for message in [
            "work\n\n[reposync] synced from SVN r42",
            "work\n\n[reposync] imported from SVN r42\nSVN-Author: a\nSVN-Date: d",
        ] {
            assert!(names_revision(message, 42));
            assert!(!names_revision(message, 4));
            assert!(!names_revision(message, 421));
        }
        assert!(!names_revision("merged from SVN r42 by hand", 42));
        assert!(!names_revision(
            "work\n\n[reposync] synced from Git 0123abcd",
            42
        ));
    }
}
