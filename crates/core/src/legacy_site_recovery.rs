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
//!    installed release's markers. The installed daemon deleted sync records
//!    older than 90 days, so a missing record proves nothing: a bridge commit
//!    without one is recognized by its marker, checked against the named
//!    counterpart in this pair's own SVN path or Git branch.
//! 3. The complete SVN tree at a frontier revision equals the Git branch
//!    tip: the same paths, each a file or a link on both sides, with the
//!    bytes SVN stores equal to the bytes Git holds (`legacy_site_tree`).
//!    A keyword the installed import left expanded in Git is a difference.
//!    The frontier is the last branch revision that is at or below the
//!    stored SVN cursor or is the bridge's own commit. Every later revision
//!    is company work the bridge had not read, and none of those precedes
//!    the frontier. Every commit above the stored Git cursor is the bridge's
//!    own. Commits at or below it are counted by kind; one that is neither
//!    the bridge's own nor carried by it is accounted for by the equal trees
//!    alone and is reported.
//! 4. For a copy, the Git branch and the parent pair's branch share a commit
//!    whose tree equals the SVN branch at its creation, and none of the
//!    pair's records lies at or below that commit. It is the fork. A later
//!    fast-forward or merge between the two branches does not move it. The
//!    fork is history: there, and only there, a keyword in expanded form is
//!    accepted and listed.
//! 5. Every full-import row retained in `commit_map` names a revision of
//!    this incarnation and a commit of the Git branch that names that
//!    revision, in the order of the revisions. The imported revisions are
//!    not replayed: see `import_evidence`.
//!
//! Enrollment then starts every pair from the proved point: the SVN cursor
//! is the frontier and the handled Git cursor is the branch tip, with a
//! no-SVN-delta receipt for the tip. The engine never reads a revision or a
//! commit at or below them, so it needs no pruned record and replays nothing
//! whose content the other side already holds.
//!
//! Anything else is refused by name, and one refused pair refuses the site.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use git2::{Oid, Repository};
use serde::Serialize;
use serde_json::{json, Value};

use crate::db::historical_enrollment::LegacyPairPins;
use crate::db::historical_transport::RegisteredTransport;
use crate::db::legacy_site_enrollment::{LegacySitePair, LegacySitePins};
use crate::db::lineage_checkpoints::CanonicalLineage;
use crate::legacy_site_tree::{
    read_auto_props, read_svn_snapshot, ExpandedKeywords, GitFingerprints, PathList, SvnSnapshot,
    TreeRefusal,
};
use crate::legacy_svn_recovery::{
    branch_log_at, branch_url, digest, history_digest, oid, open_mirror, registered_ref, BranchLog,
};
use crate::svn::{SvnClient, SvnInfo, SvnLogEntry};

const MARKER: &str = "[reposync]";
/// How many shared commits the fork search tries between two progress lines.
const FORK_PROGRESS_EVERY: usize = 1000;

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
    PairsShareEndpoint => "pairs_share_endpoint",
        "Two registered pairs use the same Git branch, or the same or nested SVN paths.";
    UnsupportedSyncRecord => "unsupported_sync_record",
        "A retained sync record is not a complete applied SVN-to-Git or Git-to-SVN mapping.";
    ImportMappingMismatch => "import_mapping_mismatch",
        "A retained full-import mapping does not belong to this pair's SVN branch and Git branch, or a retained sync record contradicts it.";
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
        "The Git branch has commits above the stored Git cursor that are not the old bridge's own, or that cursor is not in the branch.";
    InterleavedPendingRevision => "interleaved_pending_revision",
        "An SVN revision the old bridge had not handled precedes one of its own commits.";
    UnprovenBridgeRevision => "unproven_bridge_revision",
        "An SVN revision above the stored SVN cursor carries the old bridge's marker, but no retained record and no single commit of the Git branch proves it is the bridge's own.";
    GitCursorUnproven => "git_cursor_unproven",
        "The stored Git-to-SVN cursor is not a commit of the Git branch at or below the stored Git cursor.";
    ImportOnCopiedBranch => "import_on_copied_branch",
        "A full import was recorded for a branch whose SVN path began as a copy.";
    ContentDiffers => "content_differs",
        "The files of the SVN branch at its verified frontier and of the Git branch tip differ.";
    ExecutableBitDiffers => "executable_bit_differs",
        "The newest Git commit changed a file that is executable on one side only.";
    SvnExternalsPresent => "svn_externals_present",
        "The SVN branch carries svn:externals, which the current engine does not sync.";
    PathNameUnsupported => "path_name_unsupported",
        "The SVN branch holds a name the current engine does not write to Git.";
    GitEntryUnsupported => "git_entry_unsupported",
        "The Git branch holds a submodule or a name the current engine does not write to SVN.";
    SvnTreeIncomplete => "svn_tree_incomplete",
        "The SVN branch could not be checked out completely with the registered credential.";
    HandledStatePresent => "handled_state_present",
        "The old database already holds handled-commit records for this pair that the installed release never wrote.";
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
        error
            .downcast_ref::<TreeRefusal>()
            .map(|refusal| refusal.reason)
            .or_else(|| error.downcast_ref::<Self>().copied())
            .unwrap_or(fallback)
    }

    /// The paths a refusal is about, when it names any.
    pub fn paths(error: &anyhow::Error) -> PathList {
        error
            .downcast_ref::<TreeRefusal>()
            .map(|refusal| refusal.paths.clone())
            .unwrap_or_default()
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
    /// The SVN cursor enrollment stores: the frontier, or the stored cursor
    /// when no branch revision lies between them.
    pub enrolled_svn_rev: i64,
    /// Every commit of the pair's own Git history, by how it is accounted for.
    pub git_commits: GitAccounting,
    /// Bridge commits recognized by their marker because no record is retained.
    pub marker_proved: usize,
    /// The paths the tip commit itself changed, in the form of the engine's
    /// no-SVN-delta receipt. Empty when the tip changed no file.
    pub tip_delta: serde_json::Map<String, Value>,
    /// Files with equal bytes that are executable on one side only, each
    /// with the side. The engine changes the bit only where a change decides
    /// it, so these stay as they are.
    pub executable_only: PathList,
    /// Directories of the SVN branch that hold no file. Git has no such
    /// thing and the engine does not look at them.
    pub svn_only_directories: PathList,
    /// How many nodes of the SVN branch carry each property. They stay in SVN.
    pub svn_properties: BTreeMap<String, usize>,
    /// Each `svn:auto-props` rule in force for the branch at the pinned
    /// revision, with the directory that carries it, above the branch or in
    /// it. SVN applies them to a file the engine adds from Git.
    pub svn_auto_props: PathList,
    /// Files of a copied branch that the Git fork commit holds with keywords
    /// in expanded form, as the installed import wrote them. The tip holds
    /// none: there it is a refusal.
    pub fork_keyword_expanded: PathList,
    pub provenance: Value,
}

/// How the commits of one pair's own Git history are accounted for. For a
/// copied branch that history starts above the fork from its parent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GitAccounting {
    /// The old bridge's own commits, each naming a revision of the SVN branch.
    pub emitted: usize,
    /// Team commits the old bridge carried to SVN.
    pub applied: usize,
    /// Commits the old bridge neither wrote nor carried. Their content is in
    /// SVN only by the equality of the frontier tree and the Git tip.
    pub content_only: usize,
    /// The newest of those, at most twenty.
    pub content_only_sample: Vec<String>,
    /// Commits above the fork that the parent pair's branch also holds: they
    /// came in by a merge or a fast-forward and are the parent's history.
    pub shared_with_parent: usize,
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
    /// The paths a refusal is about, each with its class. Empty for a
    /// refusal that is not about files.
    pub refused_paths: PathList,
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

/// The revision a Git commit written by the installed bridge names in its
/// trailer: `[reposync] synced from SVN r<N>` or `[reposync] imported from
/// SVN r<N>`. The trailer is the last such text of the message.
fn marker_revision(message: &str) -> Option<i64> {
    ["synced", "imported"]
        .iter()
        .filter_map(|verb| {
            let needle = format!("{MARKER} {verb} from SVN r");
            let at = message.rfind(&needle)? + needle.len();
            let digits = message[at..].bytes().take_while(u8::is_ascii_digit).count();
            let revision = message[at..at + digits].parse::<i64>().ok()?;
            Some((at, revision))
        })
        .max()
        .map(|(_, revision)| revision)
}

/// The abbreviated Git commit an SVN revision written by the installed bridge
/// names in its trailer: `[reposync] synced from Git <8 hex digits>`.
fn marker_commit(message: &str) -> Option<&str> {
    let needle = format!("{MARKER} synced from Git ");
    let rest = &message[message.rfind(&needle)? + needle.len()..];
    let hex = rest
        .bytes()
        .take_while(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        .count();
    (hex == 8).then(|| &rest[..8])
}

/// What the tip commit itself changed, as the paths of the engine's
/// no-SVN-delta receipt: a content hash and file kind for each added or
/// changed path, null for each deleted one.
fn tip_delta(repo: &Repository, tip: Oid) -> Result<serde_json::Map<String, Value>> {
    use sha2::{Digest, Sha256};
    let commit = repo.find_commit(tip)?;
    let parent = match commit.parent_ids().next() {
        Some(id) => Some(repo.find_commit(id)?.tree()?),
        None => None,
    };
    let diff = repo.diff_tree_to_tree(parent.as_ref(), Some(&commit.tree()?), None)?;
    let mut paths = serde_json::Map::new();
    let mut unsupported = Vec::new();
    for delta in diff.deltas() {
        let path = |file: git2::DiffFile| -> Result<String> {
            Ok(std::str::from_utf8(file.path_bytes().context("unnamed Git path")?)?.to_owned())
        };
        let new = delta.new_file();
        if delta.status() == git2::Delta::Deleted {
            paths.insert(path(delta.old_file())?, Value::Null);
            continue;
        }
        let (git_mode, kind, flag) = match new.mode() {
            // Git stores a group-writable file as it stores any plain file,
            // and the tree comparison reads it as one.
            git2::FileMode::Blob | git2::FileMode::BlobGroupWritable => {
                (33188, "svn_executable", false)
            }
            git2::FileMode::BlobExecutable => (33261, "svn_executable", true),
            git2::FileMode::Link => (40960, "svn_special", true),
            // Git has entries, such as submodules, that SVN cannot hold.
            _ => {
                unsupported.push(path(new)?);
                continue;
            }
        };
        let sha256 = hex::encode(Sha256::digest(repo.find_blob(new.id())?.content()));
        let entry = json!({"sha256": sha256, "git_mode": git_mode, kind: flag});
        paths.insert(path(new)?, entry);
    }
    if !unsupported.is_empty() {
        unsupported.sort();
        return Err(anyhow::Error::new(TreeRefusal {
            reason: SiteRefusal::GitEntryUnsupported,
            paths: PathList::of(unsupported),
        }));
    }
    Ok(paths)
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

/// The evidence one equal snapshot leaves in the review.
fn snapshot_evidence(
    snapshot: &SvnSnapshot,
    tree: Oid,
    matched: &crate::legacy_site_tree::TreeMatch,
) -> Result<Value> {
    Ok(
        json!({"revision": snapshot.revision(), "git_tree": tree.to_string(),
        "comparison": "stored_form_paths_kinds_bytes_v1",
        "nodes": snapshot.node_count(), "files": matched.files,
        "svn_properties": snapshot.properties(),
        "keyword_expanded_sha256": digest(&matched.keyword_expanded)?,
        "executable_only_sha256": digest(&matched.executable_only)?,
        "svn_only_directories_sha256": digest(&snapshot.empty_directories())?}),
    )
}

/// A refusal that names the revisions or records it is about.
fn listed(reason: SiteRefusal, items: impl IntoIterator<Item = String>) -> anyhow::Error {
    anyhow::Error::new(TreeRefusal {
        reason,
        paths: PathList::of(items),
    })
}

/// The retained full import. `commit_map` was never pruned, so every trunk
/// the installed release imported still carries one row for each imported
/// revision, and those revisions are the years of SVN history from before
/// the bridge.
///
/// The imported revisions are not checked out and compared with their Git
/// commits. Nothing that is written or done after the upgrade depends on
/// what an imported revision held:
///
/// * Enrollment writes the SVN cursor (the frontier), the Git cursors (the
///   branch tip), the receipt for the tip and the canonical lineage. The
///   lineage is the branch's identity as the SVN log gives it. The cursors
///   and the receipt rest on the comparison of the complete SVN tree at the
///   frontier with the Git tip. None of them is taken from an imported
///   revision or its tree.
/// * The engine reads SVN revisions above the frontier and Git commits
///   above the tip. For a Team pair a sync cycle never looks a revision or
///   a commit up in `commit_map`: it only asks whether the pair has any row
///   at all, when it pins a lineage. One other reader does look a row up:
///   pair removal (`tombstone_baseline_proven`) asks for the exact row of
///   the pair's current cursors. An import row can equal those only when it
///   maps the frontier revision to the tip, which is the equality the tree
///   comparison proves. Its own-commit checks read `sync_records`, and
///   every retained record, an import's included, is checked in `prove`.
/// * What a replay could add is that Git held what SVN held at each old
///   revision. Sync resumes from one state only, the frontier and the tip,
///   and there the two trees are compared completely. An old difference
///   that is still present is found there, with its paths. One that is gone
///   changes nothing the engine will read. The installed import did differ
///   from SVN's stored form: it wrote keywords expanded, applied diffs, and
///   left files out by policy. A replay refuses such a trunk for good.
///
/// What is kept is the proof that the rows are this pair's own, which
/// guards against a database recorded against other history: each row
/// names a revision of this incarnation of the SVN path that the bridge had
/// read, and a commit of the registered Git branch whose trailer names that
/// revision, and the commits follow each other in the order of their
/// revisions. That a retained sync record agrees with its mapping, and that
/// the rows are ascending SVN-to-Git rows, is checked where they are read.
fn import_evidence(
    pins: &LegacyPairPins,
    by_rev: &BTreeMap<i64, &SvnLogEntry>,
    in_branch: &HashSet<Oid>,
    repo: &Repository,
) -> Result<Value> {
    let mut wrong = Vec::new();
    let mut previous: Option<Oid> = None;
    for (revision, sha) in &pins.mappings {
        let commit = oid(sha).ok().filter(|id| in_branch.contains(id));
        let problem = if !by_rev.contains_key(revision) {
            Some("is not a revision of this SVN branch")
        } else if *revision > pins.last_svn_rev {
            Some("is above the stored SVN cursor")
        } else if let Some(id) = commit {
            let message = repo.find_commit(id)?;
            let message = String::from_utf8_lossy(message.message_bytes());
            if !names_revision(&message, *revision) {
                Some("names a commit whose message does not name this revision")
            } else if previous.is_some_and(|earlier| {
                earlier == id || !repo.graph_descendant_of(id, earlier).unwrap_or(false)
            }) {
                Some("names a commit that does not come after the commit of the revision before it")
            } else {
                None
            }
        } else {
            Some("names a commit that is not in the Git branch")
        };
        if let Some(problem) = problem {
            let short = sha
                .get(..8)
                .filter(|short| short.bytes().all(|b| b.is_ascii_hexdigit()))
                .unwrap_or("?");
            wrong.push(format!("r{revision} -> {short}: {problem}"));
        }
        previous = commit.or(previous);
    }
    if !wrong.is_empty() {
        return Err(listed(SiteRefusal::ImportMappingMismatch, wrong));
    }
    Ok(json!({
        "profile": "import_mappings_v1",
        "through_revision": pins.mappings.last().map(|(revision, _)| revision),
        "mapping_count": pins.mappings.len(),
        "mappings_sha256": digest(&pins.mappings)?,
    }))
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
    let older: Vec<String> = (pins.last_svn_rev < created)
        .then(|| format!("stored SVN cursor r{}", pins.last_svn_rev))
        .into_iter()
        .chain(
            pair.records
                .iter()
                .filter(|r| r.svn_rev < created)
                .map(|r| format!("sync record r{}", r.svn_rev)),
        )
        .chain(
            pins.mappings
                .iter()
                .filter(|(rev, _)| *rev < created)
                .map(|(rev, _)| format!("full-import mapping r{rev}")),
        )
        .collect();
    if !older.is_empty() {
        return Err(listed(
            SiteRefusal::HistoryPredatesBranch,
            std::iter::once(format!("the SVN branch path was created at r{created}")).chain(older),
        ));
    }

    // The Git branch as it is: every commit by abbreviated name, whether
    // its message carries the bridge's marker, and how many commits name
    // each SVN revision in a bridge trailer. The installed bridge never
    // carried a commit with the marker to SVN, and it wrote one commit for
    // a revision. A cherry-pick of a bridge commit keeps the trailer.
    let mut by_prefix: HashMap<String, Vec<Oid>> = HashMap::new();
    let mut in_branch = HashSet::new();
    let mut marked = HashSet::new();
    let mut trailers: HashMap<i64, usize> = HashMap::new();
    let mut walk = repo.revwalk()?;
    walk.push(tip)?;
    for id in walk {
        let id = id?;
        in_branch.insert(id);
        by_prefix
            .entry(id.to_string()[..8].to_owned())
            .or_default()
            .push(id);
        let commit = repo.find_commit(id)?;
        let message = commit.message_bytes();
        if message
            .windows(MARKER.len())
            .any(|w| w == MARKER.as_bytes())
        {
            marked.insert(id);
            if let Some(revision) = marker_revision(&String::from_utf8_lossy(message)) {
                *trailers.entry(revision).or_default() += 1;
            }
        }
    }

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

    // The bridge's own SVN commits. A retained Git-to-SVN record names one
    // and was checked above. Records older than 90 days were deleted, so a
    // revision of this path after its creation is also the bridge's own when
    // its trailer names exactly one commit of the Git branch and that commit
    // is not itself one the bridge wrote.
    let recorded_own: HashSet<i64> = pair
        .records
        .iter()
        .filter(|r| r.outbound)
        .map(|r| r.svn_rev)
        .collect();
    let mut carried: HashSet<Oid> = pair
        .records
        .iter()
        .filter(|r| r.outbound)
        .filter_map(|r| oid(&r.git_sha).ok())
        .collect();
    let mut marker_proved = 0;
    let mut own_by_marker = HashSet::new();
    for entry in entries {
        if entry.revision == created || recorded_own.contains(&entry.revision) {
            continue;
        }
        let named = marker_commit(&entry.message).and_then(|prefix| by_prefix.get(prefix));
        if let Some([id]) = named.map(Vec::as_slice) {
            if !marked.contains(id) {
                own_by_marker.insert(entry.revision);
                carried.insert(*id);
                commits.push((*id, true));
                marker_proved += 1;
            }
        }
    }

    // The frontier: the last branch revision the old bridge had handled.
    // After the SVN cursor only the bridge's own commits count as handled,
    // and an unhandled revision may not precede one of them. A later
    // revision is company work for the resumed sync. One that carries the
    // bridge's marker without proof is not accepted as company work: the
    // engine would apply the bridge's own older commit to Git again.
    let mut frontier = created;
    let mut pending = 0;
    for entry in entries {
        let own = recorded_own.contains(&entry.revision) || own_by_marker.contains(&entry.revision);
        if entry.revision <= pins.last_svn_rev || own {
            ensure!(pending == 0, SiteRefusal::InterleavedPendingRevision);
            frontier = entry.revision;
        } else {
            ensure!(
                !entry.message.contains(MARKER),
                SiteRefusal::UnprovenBridgeRevision
            );
            pending += 1;
        }
    }

    // The bridge's own Git commits. A retained SVN-to-Git record names one
    // and was checked above. Without a record, the commit's trailer must
    // name a revision of this SVN path that the bridge had read and that is
    // not the bridge's own commit. No retained record may give that revision
    // to another commit, and no other commit of the branch may name it: of
    // two commits with one trailer nothing tells which the bridge wrote. A
    // copy's creation revision is its parent's content and was never
    // published by this pair.
    let first_published = created + i64::from(identity.copy_from_path.is_some());
    let recorded_inbound: HashSet<i64> = pair
        .records
        .iter()
        .filter(|r| !r.outbound)
        .map(|r| r.svn_rev)
        .collect();
    let bridge_commit = |id: Oid| -> Result<bool> {
        if emitted.contains(&id) {
            return Ok(true);
        }
        let commit = repo.find_commit(id)?;
        let message = String::from_utf8_lossy(commit.message_bytes());
        Ok(marker_revision(&message).is_some_and(|revision| {
            revision >= first_published
                && revision <= pins.last_svn_rev
                && !recorded_inbound.contains(&revision)
                && trailers.get(&revision) == Some(&1)
                && by_rev
                    .get(&revision)
                    .is_some_and(|entry| !entry.message.contains(MARKER))
        }))
    };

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
        let id = id?;
        if !emitted.contains(&id) {
            ensure!(bridge_commit(id)?, SiteRefusal::UnsyncedGitCommits);
            marker_proved += 1;
        }
    }

    // The installed bridge wrote its Git-to-SVN cursor together with the
    // stored Git cursor, and afterwards moved only the latter, forward. Which
    // records back either copy no longer matters: enrollment replaces both
    // with the verified tip. A cursor that is not in the branch at or below
    // the stored one was not left by the installed bridge.
    if let Some(handled) = pair.inbound_git_sha.as_deref() {
        ensure!(
            oid(handled).is_ok_and(|id| within(column, id).unwrap_or(false)),
            SiteRefusal::GitCursorUnproven
        );
    }

    let import = if pins.mappings.is_empty() {
        Value::Null
    } else {
        if let (Some(source), Some(revision)) = (&identity.copy_from_path, identity.copy_from_rev) {
            let mapped = |at: Option<&(i64, String)>| at.map_or(0, |(revision, _)| *revision);
            return Err(listed(
                SiteRefusal::ImportOnCopiedBranch,
                [
                    format!(
                        "the SVN branch was created at r{created} as a copy of {source}@{revision}"
                    ),
                    format!(
                        "{} full-import mappings, r{} to r{}",
                        pins.mappings.len(),
                        mapped(pins.mappings.first()),
                        mapped(pins.mappings.last())
                    ),
                ],
            ));
        }
        import_evidence(pins, &by_rev, &in_branch, repo)?
    };

    // Content: complete SVN tree at the frontier equals the Git tip. A file
    // the installed import left in Git with expanded keywords is a
    // difference here, under its own class: the two sides hold other bytes.
    let tip_tree = repo.find_commit(tip)?.tree_id();
    let at_frontier = read_svn_snapshot(&seen.client, &seen.info, frontier).await?;
    let matched = at_frontier.compare(
        repo,
        tip_tree,
        SiteRefusal::ContentDiffers,
        true,
        ExpandedKeywords::Differ,
    )?;
    let frontier_snapshot = snapshot_evidence(&at_frontier, tip_tree, &matched)?;
    // The receipt enrollment writes for the tip states, for each path the
    // tip commit changed, that SVN holds it with Git's bytes and Git's
    // executable bit. It cannot say so for a file whose bit differs.
    let tip_delta = tip_delta(repo, tip)?;
    let undecided: Vec<String> = matched
        .executable_only
        .iter()
        .filter(|(path, _)| tip_delta.contains_key(path))
        .map(|(path, side)| format!("{side}: {path}"))
        .collect();
    if !undecided.is_empty() {
        return Err(anyhow::Error::new(TreeRefusal {
            reason: SiteRefusal::ExecutableBitDiffers,
            paths: PathList::of(undecided),
        }));
    }

    // Copy origin: source, revision, relation to the parent pair, Git fork.
    let mut lineage_parent = None;
    let mut parent_history = HashSet::new();
    let mut fork = None;
    let mut copy_snapshot = Value::Null;
    let mut fork_keyword_expanded = PathList::default();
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
            // The fork: a commit both branches hold whose tree is the SVN
            // branch at its creation, with all of this pair's recorded work
            // above it. The first commit the two first-parent lines share is
            // tried first. A fast-forward or a merge between the branches
            // moves that commit and leaves the fork where it was, so every
            // other shared commit is tried after it, newest first.
            //
            // The fork is an old commit. Where the parent was imported by
            // the installed release, it holds keyword files in expanded
            // form, and no one can change that now. Such a file is accepted
            // here and listed. The fork only says where the Git branch left
            // its parent: nothing is enrolled from its content, and the
            // content sync resumes from is compared at the tip, where an
            // expanded keyword is a difference.
            //
            // A branch that often merges from its parent shares thousands
            // of commits with it. A tree whose fingerprint differs from the
            // SVN branch's cannot be equal and is passed over without a
            // comparison. The fingerprints are kept for each directory, so
            // one more commit costs the directories it changed.
            parent_history = {
                let mut walk = repo.revwalk()?;
                walk.push(verified.tip)?;
                walk.collect::<Result<HashSet<Oid>, _>>()?
            };
            let at_creation = read_svn_snapshot(&seen.client, &seen.info, created).await?;
            let direct = first_parent_chain(repo, tip)?
                .into_iter()
                .find(|id| parent_history.contains(id));
            let mut walk = repo.revwalk()?;
            walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::TIME)?;
            walk.push(tip)?;
            let mut trees: HashMap<Oid, bool> = HashMap::new();
            let mut first_difference = None;
            let mut below_records = false;
            let mut found = None;
            let mut fingerprints = GitFingerprints::default();
            let started = std::time::Instant::now();
            // A commit that cannot be read is an error, not a commit to pass over.
            let shared =
                walk.filter(|id| id.as_ref().map_or(true, |id| parent_history.contains(id)));
            for (tried, id) in direct.map(Ok).into_iter().chain(shared).enumerate() {
                let id = id?;
                if tried > 0 && tried % FORK_PROGRESS_EVERY == 0 {
                    tracing::info!(
                        shared_commits_tried = tried,
                        distinct_trees = trees.len(),
                        elapsed_seconds = started.elapsed().as_secs(),
                        "Searching the Git fork of a copied branch"
                    );
                }
                let tree = repo.find_commit(id)?.tree_id();
                let equal = match trees.get(&tree) {
                    Some(equal) => *equal,
                    None => {
                        // One full comparison is always made, so that a
                        // refusal can name the paths that differ.
                        let certain_difference = (first_difference.is_some() || below_records)
                            && !at_creation.may_equal(repo, tree, &mut fingerprints)?;
                        let equal = !certain_difference
                            && match at_creation.compare(
                                repo,
                                tree,
                                SiteRefusal::CopyPointDiffersFromGitFork,
                                false,
                                ExpandedKeywords::Accept,
                            ) {
                                Ok(_) => true,
                                Err(error) => {
                                    first_difference.get_or_insert(error);
                                    false
                                }
                            };
                        trees.insert(tree, equal);
                        equal
                    }
                };
                if !equal {
                    continue;
                }
                // Work recorded for this pair lies above the fork. A record
                // at or below it would belong to the parent's history. A
                // revision recorded as changing nothing may sit on the fork.
                if commits.iter().all(|(commit, named)| {
                    (!named && *commit == id) || !within(id, *commit).unwrap_or(true)
                }) {
                    found = Some(id);
                    break;
                }
                below_records = true;
            }
            let base = match (found, first_difference) {
                (Some(base), _) => base,
                (None, _) if below_records => bail!(SiteRefusal::GitHistoryMismatch),
                (None, Some(difference)) => return Err(difference),
                (None, None) => bail!(SiteRefusal::GitBranchUnrelatedToParent),
            };
            // The chosen commit once more, byte for byte.
            let tree = repo.find_commit(base)?.tree_id();
            let matched = at_creation.compare(
                repo,
                tree,
                SiteRefusal::CopyPointDiffersFromGitFork,
                true,
                ExpandedKeywords::Accept,
            )?;
            copy_snapshot = snapshot_evidence(&at_creation, tree, &matched)?;
            fork_keyword_expanded = PathList::of(matched.keyword_expanded.iter().cloned());
            lineage_parent = Some(parent.pins.repo_id.clone());
            fork = Some(base.to_string());
        }
        _ => ensure!(pair.parent_id.is_none(), SiteRefusal::ParentWithoutCopy),
    }

    // Every commit of the pair's own Git history, by how it is accounted
    // for. Nothing is refused here: the equal trees cover a commit of any
    // kind. The count of commits the bridge neither wrote nor carried is
    // shown to the operator before anything is written.
    let mut git_commits = GitAccounting::default();
    let mut walk = repo.revwalk()?;
    walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::TIME)?;
    walk.push(tip)?;
    if let Some(base) = &fork {
        walk.hide(oid(base)?)?;
    }
    for id in walk {
        let id = id?;
        if bridge_commit(id)? {
            git_commits.emitted += 1;
        } else if carried.contains(&id) {
            git_commits.applied += 1;
        } else if parent_history.contains(&id) {
            git_commits.shared_with_parent += 1;
        } else {
            git_commits.content_only += 1;
            if git_commits.content_only_sample.len() < 20 {
                git_commits.content_only_sample.push(id.to_string());
            }
        }
    }
    let enrolled_svn_rev = pins.last_svn_rev.max(frontier);
    // The rules SVN applies to a file that is new in SVN, as they are at
    // the pinned revision: these are the ones in force when sync resumes.
    // They are shown to the operator and are not part of the reviewed
    // evidence, which holds nothing above the frontier.
    let svn_auto_props = if seen.info.latest_rev == frontier {
        at_frontier.auto_props().to_vec()
    } else {
        read_auto_props(&seen.client, &seen.info, seen.info.latest_rev).await?
    };

    let through: Vec<_> = entries
        .iter()
        .filter(|e| e.revision <= frontier)
        .cloned()
        .collect();
    let log_digest = history_digest(&seen.log.xml, &through, frontier)?;
    let provenance = json!({
        "profile": "legacy_site_pair_v3",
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
        "enrolled_svn_rev": enrolled_svn_rev,
        "enrolled_git_sha": tip.to_string(),
        "git_commits": git_commits,
        "marker_proved": marker_proved,
        "tip_delta_sha256": digest(&tip_delta)?,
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
        git_baseline_sha: Some(tip.to_string()),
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
            enrolled_svn_rev,
            git_commits,
            marker_proved,
            tip_delta,
            executable_only: PathList::of(
                matched
                    .executable_only
                    .iter()
                    .map(|(path, side)| format!("{side}: {path}")),
            ),
            svn_only_directories: PathList::of(at_frontier.empty_directories().iter().cloned()),
            svn_properties: at_frontier.properties().clone(),
            svn_auto_props: PathList::of(svn_auto_props),
            fork_keyword_expanded,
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
    let mut refused_paths: HashMap<usize, PathList> = HashMap::new();
    let mut observed = Vec::new();
    for (index, (pair, transport)) in pins.pairs.iter().zip(transports).enumerate() {
        let outcome = if let Some(reason) = pair.blocked {
            if reason == SiteRefusal::ImportMappingMismatch {
                refused_paths.insert(index, PathList::of(pair.import_issues.iter().cloned()));
            }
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
                Err(error) => {
                    refused_paths.insert(*index, SiteRefusal::paths(&error));
                    SitePairOutcome::Refused(SiteRefusal::classify(
                        &error,
                        SiteRefusal::SvnHistoryUnreadable,
                    ))
                }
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
                refused_paths.remove(index);
            }
        }
    }

    let reports: Vec<SitePairReport> = pins
        .pairs
        .iter()
        .zip(outcomes)
        .enumerate()
        .map(|(index, (pair, outcome))| SitePairReport {
            refused_paths: refused_paths.remove(&index).unwrap_or_default(),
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

    #[test]
    fn a_trailer_is_read_from_the_end_of_the_message_as_the_installed_bridge_wrote_it() {
        assert_eq!(
            marker_revision("work\n\n[reposync] synced from SVN r42"),
            Some(42)
        );
        assert_eq!(
            marker_revision("w\n\n[reposync] imported from SVN r7\nSVN-Author: a\nSVN-Date: d"),
            Some(7)
        );
        // The company's own text may mention another revision. The bridge's
        // trailer is the last one.
        assert_eq!(
            marker_revision(
                "port of [reposync] synced from SVN r3\n\n[reposync] synced from SVN r42"
            ),
            Some(42)
        );
        for message in [
            "merged from SVN r42 by hand",
            "work\n\n[reposync] synced from SVN r",
            "work\n\n[reposync] synced from Git 0123abcd",
        ] {
            assert_eq!(marker_revision(message), None, "{message}");
        }
        assert_eq!(
            marker_commit("team work\n\n[reposync] synced from Git 0123abcd"),
            Some("0123abcd")
        );
        assert_eq!(
            marker_commit(
                "x [reposync] synced from Git aaaaaaaa\n\n[reposync] synced from Git 0123abcd\n"
            ),
            Some("0123abcd")
        );
        for message in [
            "team work\n\nsynced from Git 0123abcd",
            "team work\n\n[reposync] synced from Git 0123abc",
            "team work\n\n[reposync] synced from Git 0123abcd9",
            "team work\n\n[reposync] synced from Git 0123ABCD",
            "team work\n\n[reposync] synced from SVN r42",
        ] {
            assert_eq!(marker_commit(message), None, "{message}");
        }
    }

    #[test]
    fn the_tip_delta_names_each_changed_path_with_its_content_and_kind() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init_bare(dir.path()).unwrap();
        let author = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        let commit = |entries: &[(&str, &[u8], i32)], parent: Option<Oid>| {
            let mut index = git2::Index::new().unwrap();
            for (path, body, mode) in entries {
                let id = repo.blob(body).unwrap();
                index
                    .add(&git2::IndexEntry {
                        ctime: git2::IndexTime::new(0, 0),
                        mtime: git2::IndexTime::new(0, 0),
                        dev: 0,
                        ino: 0,
                        mode: *mode as u32,
                        uid: 0,
                        gid: 0,
                        file_size: body.len() as u32,
                        id,
                        flags: 0,
                        flags_extended: 0,
                        path: path.as_bytes().to_vec(),
                    })
                    .unwrap();
            }
            let tree = repo.find_tree(index.write_tree_to(&repo).unwrap()).unwrap();
            let parents: Vec<_> = parent
                .iter()
                .map(|id| repo.find_commit(*id).unwrap())
                .collect();
            repo.commit(
                None,
                &author,
                &author,
                "work",
                &tree,
                &parents.iter().collect::<Vec<_>>(),
            )
            .unwrap()
        };
        let sha = |body: &[u8]| hex::encode(Sha256::digest(body));
        let first = commit(
            &[
                ("keep.txt", b"keep", 0o100644),
                ("gone.txt", b"gone", 0o100644),
            ],
            None,
        );
        // A root commit changes every file it holds.
        let root = tip_delta(&repo, first).unwrap();
        assert_eq!(root.len(), 2);
        assert_eq!(
            root["keep.txt"],
            json!({"sha256": sha(b"keep"), "git_mode": 33188, "svn_executable": false})
        );
        let second = commit(
            &[
                ("keep.txt", b"keep", 0o100644),
                ("dir/run.sh", b"#!/bin/sh\n", 0o100755),
                ("link", b"keep.txt", 0o120000),
            ],
            Some(first),
        );
        let delta = tip_delta(&repo, second).unwrap();
        assert_eq!(
            Value::Object(delta.clone()),
            json!({
                "gone.txt": null,
                "dir/run.sh": {"sha256": sha(b"#!/bin/sh\n"), "git_mode": 33261, "svn_executable": true},
                "link": {"sha256": sha(b"keep.txt"), "git_mode": 40960, "svn_special": true},
            })
        );
        // The engine accepts exactly this shape as verified no-delta evidence.
        let receipt = json!({"version": 3, "outcome": "no_svn_delta", "target": {
            "svn_revision": 5, "svn_uuid": "u", "svn_url": "file:///svn/trunk", "paths": delta,
            "semantic_projection": "regular_file_bytes_no_properties_v1"}});
        assert!(crate::echo_suppression::git_no_target_outcome_is_verified(
            &receipt
        ));
        // A commit that changes no file has no delta: enrollment writes the
        // empty-commit receipt for it.
        let third = commit(
            &[
                ("keep.txt", b"keep", 0o100644),
                ("dir/run.sh", b"#!/bin/sh\n", 0o100755),
                ("link", b"keep.txt", 0o120000),
            ],
            Some(second),
        );
        assert!(tip_delta(&repo, third).unwrap().is_empty());
        // Git has no SVN counterpart for a submodule entry.
        let fourth = commit(&[("module", b"", 0o160000)], Some(third));
        let refused = tip_delta(&repo, fourth).unwrap_err();
        assert_eq!(
            SiteRefusal::classify(&refused, SiteRefusal::ContentDiffers),
            SiteRefusal::GitEntryUnsupported
        );
        assert_eq!(SiteRefusal::paths(&refused).sample, ["module"]);
        // A group-writable file is a plain file, as in the tree comparison.
        // libgit2 does not write that mode itself, so the tree is written raw.
        let mut raw = b"100664 shared.txt\0".to_vec();
        raw.extend_from_slice(repo.blob(b"shared").unwrap().as_bytes());
        let tree = repo
            .odb()
            .unwrap()
            .write(git2::ObjectType::Tree, &raw)
            .unwrap();
        let fifth = repo
            .commit(
                None,
                &author,
                &author,
                "work",
                &repo.find_tree(tree).unwrap(),
                &[&repo.find_commit(third).unwrap()],
            )
            .unwrap();
        assert_eq!(
            tip_delta(&repo, fifth).unwrap()["shared.txt"],
            json!({"sha256": sha(b"shared"), "git_mode": 33188, "svn_executable": false})
        );
    }
}
