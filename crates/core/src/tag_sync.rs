//! Git→SVN tag sync for a Team pair (#416), off unless an administrator
//! turns it on for the pair.
//!
//! After the commits of a cycle, each Git tag whose commit is mapped to an
//! SVN revision becomes an SVN copy `<tags path>/NAME` of the pair's branch
//! at that revision. A tag moved in Git replaces the engine's copy (one
//! `svnmucc` revision: delete and copy); a tag deleted in Git deletes it.
//! Only copies the engine created and recorded in `pair_tags` are ever
//! replaced or deleted, and only while SVN still holds them as the engine
//! left them. Nothing goes from SVN tags to Git.
//!
//! Tags never affect commit sync: this runs after the cycle's commits, and
//! any failure here is logged and left for the next cycle.
//!
//! Cost: the pass runs at the end of the cycle, inside the cycle's writer
//! window (its SVN writes are the engine's, and it reads the commit mapping
//! that a pair refresh would rewrite). Every cycle fetches the tags and reads
//! SVN's youngest revision; when those, the mapping, the settings and the
//! tag rows are what the last completed pass saw (a fingerprint kept on the
//! pair), the pass stops there. Otherwise it reads SVN once for the whole
//! tags directory and Git once per reachability question, whatever the
//! number of tags; only writes cost a command per tag.
//!
//! Crash safety: each SVN write is recorded in its `pair_tags` row (an
//! intent with its own id) before it is issued, and the id is written into
//! the SVN log message. The row is confirmed after SVN answers. A row left
//! with an intent (a crash, a lost answer, an error) is settled at the start
//! of the next cycle from SVN itself: the path holds a node whose last
//! revision carries the id (the write is there: confirm it), or it does not
//! (the write is not there: drop the intent and plan again). A create never
//! overwrites a path, so a settled intent never leads to a second copy.
//!
//! Every check reads SVN at one revision, and every write names that
//! revision as its base (`svnmucc --revision`), so SVN itself refuses a
//! write whose path changed after the check.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tracing::{debug, info, warn};

use crate::db::pair_tags::{state, PairTag, TagWriteAction, TagWriteIntent};
use crate::db::queries::AuditLogInput;
use crate::db::Database;
use crate::errors::{DatabaseError, SvnError};
use crate::svn::client::{is_out_of_date, SvnNodeAtHead};
use crate::svn::operand::configured_branch_url;
use crate::svn::SvnClient;

/// Why a tag is held (state `held`) or waits (state `waiting`).
pub mod reason {
    /// SVN already has `<tags path>/NAME` and the engine did not create it.
    pub const TAG_EXISTS_IN_SVN: &str = "tag_exists_in_svn";
    /// The engine's copy was changed or replaced in SVN by someone else.
    pub const SVN_TAG_CHANGED_OUTSIDE: &str = "svn_tag_changed_outside";
    /// The tag's commit is not on the pair's Git branch.
    pub const COMMIT_NOT_ON_PAIR_BRANCH: &str = "commit_not_on_pair_branch";
    /// The tag's commit was handled without an SVN revision of its own
    /// (all of its files filtered out, or skipped).
    pub const COMMIT_HAS_NO_SVN_REVISION: &str = "commit_has_no_svn_revision";
    /// Waiting: the tag's commit is on the branch and not synced yet.
    pub const COMMIT_NOT_SYNCED_YET: &str = "commit_not_synced_yet";
    /// The tag name contains `/`.
    pub const TAG_NAME_NESTED: &str = "tag_name_nested";
    /// The tag name has characters tag sync does not carry to SVN.
    pub const TAG_NAME_NOT_SVN_SAFE: &str = "tag_name_not_svn_safe";
    /// The tag points at a tree or a blob, not a commit.
    pub const TAG_NOT_A_COMMIT: &str = "tag_not_a_commit";
    /// The tags path is, contains or lies inside another pair's SVN branch.
    pub const TAGS_PATH_OVERLAPS_PAIR: &str = "tags_path_overlaps_pair";
}

/// The private namespace the bridge fetches the remote's tags into. The
/// bridge's own `refs/tags` are never written.
const TAG_NAMESPACE: &str = "refs/reposync/tags/";
/// The remote branch tip the cycle inspected (see `history_inspect`).
const INSPECTED_TIP: &str = "refs/reposync/inspection/incoming";
const GIT_TIMEOUT: Duration = Duration::from_secs(300);
const LOG_TRAILER: &str = "RepoSync-Tag-Write:";
const MAX_TAG_NAME: usize = 200;

/// A tag sync step to stop after, as a crash there would (tests only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagSyncFault {
    /// The intent is recorded; the SVN write is not issued.
    StopAfterIntent,
    /// SVN has the write; it is not confirmed.
    StopAfterWrite,
}

/// The tags path a standard layout implies for a branch path: the sibling
/// `tags` of `trunk`, or of the `branches` directory holding the branch.
/// `None` when the layout is not standard; an administrator sets it then.
pub fn derived_tags_path(svn_branch: &str) -> Option<String> {
    let branch = svn_branch.trim_matches('/');
    let parts: Vec<&str> = branch.split('/').filter(|p| !p.is_empty()).collect();
    let prefix = match parts.as_slice() {
        [prefix @ .., "trunk"] => prefix,
        [prefix @ .., "branches", _] => prefix,
        _ => return None,
    };
    let mut path: Vec<&str> = prefix.to_vec();
    path.push("tags");
    Some(path.join("/"))
}

/// Why `tags_path` cannot hold the pair's tags, if it cannot: it must be a
/// plain path inside the repository, relative to the pair's SVN address,
/// and neither be, contain, nor lie inside the pair's branch path.
pub fn tags_path_problem(svn_branch: &str, tags_path: &str) -> Option<String> {
    let tags = tags_path.strip_prefix('/').unwrap_or(tags_path);
    if tags.is_empty() {
        return Some("must name a directory inside the repository".into());
    }
    if tags.contains("://") || crate::svn::operand::validate_relative_path(tags).is_err() {
        return Some(
            "must be a path inside the repository, relative to the pair's SVN address (no '.', '..', empty parts or control characters)"
                .into(),
        );
    }
    let branch = svn_branch.trim_matches('/');
    if branch.is_empty() {
        return Some(
            "the pair's SVN branch is the whole repository address, so no tags path lies outside it"
                .into(),
        );
    }
    if tags == branch {
        return Some("is the pair's SVN branch path".into());
    }
    if tags.starts_with(&format!("{branch}/")) {
        return Some("lies inside the pair's SVN branch path".into());
    }
    if branch.starts_with(&format!("{tags}/")) {
        return Some("contains the pair's SVN branch path".into());
    }
    None
}

/// The tags path tag sync uses for a pair: the one set, else the derived one.
pub fn effective_tags_path(svn_branch: &str, configured: Option<&str>) -> Result<String, String> {
    let path = match configured.map(str::trim).filter(|p| !p.is_empty()) {
        Some(path) => path.strip_prefix('/').unwrap_or(path).to_string(),
        None => derived_tags_path(svn_branch).ok_or_else(|| {
            "the pair's SVN branch is not trunk or branches/NAME of a standard layout; set the SVN tags path".to_string()
        })?,
    };
    match tags_path_problem(svn_branch, &path) {
        Some(problem) => Err(format!("SVN tags path {problem}")),
        None => Ok(path),
    }
}

/// The repository URL of `path` under the SVN address `svn_url`, spelled
/// one way (scheme and host as the URL parser writes them, no trailing `/`).
fn normalised_url(svn_url: &str, path: &str) -> Option<String> {
    configured_branch_url(svn_url, path.trim_matches('/'))
        .ok()
        .map(|url| url.trim_end_matches('/').to_string())
}

/// Why `tags_path` of the pair `repo_id` (SVN address `svn_url`) cannot
/// hold its tags because of another pair: it is, contains or lies inside
/// another pair's SVN branch in the same repository. Paths are compared as
/// full repository URLs, so pairs registered with different SVN addresses
/// in one repository are compared too.
pub fn tags_path_overlap(
    db: &Database,
    repo_id: &str,
    svn_url: &str,
    tags_path: &str,
) -> Result<Option<String>, DatabaseError> {
    let Some(tags) = normalised_url(svn_url, tags_path) else {
        return Ok(None);
    };
    for other in db.list_repositories()? {
        if other.id == repo_id {
            continue;
        }
        let Some(branch) = normalised_url(&other.svn_url, &other.svn_branch) else {
            continue;
        };
        let how = if branch == tags {
            "is"
        } else if branch.starts_with(&format!("{tags}/")) {
            "contains"
        } else if tags.starts_with(&format!("{branch}/")) {
            "lies inside"
        } else {
            continue;
        };
        return Ok(Some(format!(
            "SVN tags path {tags_path} {how} the SVN branch of pair {}",
            other.name
        )));
    }
    Ok(None)
}

/// The hold reason for a Git tag name tag sync does not carry, if any.
/// Nested names (`a/b`) are held rather than mapped to nested SVN
/// directories. Other names are carried when they are one plain segment:
/// ASCII letters, digits, `.`, `_`, `+` and `-`, starting with a letter or
/// digit, at most 200 characters.
pub fn tag_name_problem(name: &str) -> Option<&'static str> {
    if name.contains('/') {
        return Some(reason::TAG_NAME_NESTED);
    }
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    if !first_ok
        || name.len() > MAX_TAG_NAME
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
    {
        return Some(reason::TAG_NAME_NOT_SVN_SAFE);
    }
    None
}

/// What one tag sync pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TagSyncReport {
    /// Why the pass did nothing, when it did nothing: `off`, `unchanged`
    /// (nothing changed since the last completed pass), or why it ended early.
    pub skipped: Option<String>,
    pub created: usize,
    pub moved: usize,
    pub deleted: usize,
    /// Holds reported in this pass (new or changed).
    pub held: usize,
    pub waiting: usize,
    /// Git commands the pass ran, the tag fetch included.
    pub git_commands: usize,
    /// SVN commands the pass ran (reads and writes).
    pub svn_commands: usize,
}

/// A test seam called with the SVN path a replace or delete is about to
/// write, after it was checked and before the write is sent.
pub type BeforeTagWrite = Arc<dyn Fn(&str) + Send + Sync>;

/// Everything a pass needs from the engine.
pub struct TagSyncContext<'a> {
    pub db: &'a Database,
    pub repo_id: &'a str,
    /// The engine's SVN client: its credentials, timeouts and cancellation.
    pub svn: SvnClient,
    /// The engine's Git bridge.
    pub git_dir: PathBuf,
    pub git_token: Option<String>,
    /// Stops the pass's Git commands (the SVN client carries its own).
    pub cancel: Option<Arc<AtomicBool>>,
    pub fault: Option<TagSyncFault>,
    pub before_write: Option<BeforeTagWrite>,
    git_commands: AtomicUsize,
    svn_commands: AtomicUsize,
}

impl<'a> TagSyncContext<'a> {
    pub fn new(
        db: &'a Database,
        repo_id: &'a str,
        svn: SvnClient,
        git_dir: PathBuf,
        git_token: Option<String>,
    ) -> Self {
        Self {
            cancel: svn.cancel_signal().cloned(),
            db,
            repo_id,
            svn,
            git_dir,
            git_token,
            fault: None,
            before_write: None,
            git_commands: AtomicUsize::new(0),
            svn_commands: AtomicUsize::new(0),
        }
    }

    /// The SVN client, for one command (counted).
    fn svn_cmd(&self) -> &SvnClient {
        self.svn_commands.fetch_add(1, Ordering::Relaxed);
        &self.svn
    }
}

/// A Git tag of the remote as fetched.
#[derive(Debug, Clone)]
struct GitTag {
    name: String,
    /// The commit it points at; `None` when it points at a tree or a blob.
    commit: Option<String>,
    /// The tag object, for an annotated tag.
    tag_object: Option<String>,
}

enum Stop {
    /// Leave this pass; the next cycle carries on.
    Pass(String),
    /// A fault seam fired (tests): leave as a crash would.
    Fault,
}

impl From<SvnError> for Stop {
    fn from(error: SvnError) -> Self {
        Stop::Pass(format!("SVN could not be read or written: {error}"))
    }
}

impl From<DatabaseError> for Stop {
    fn from(error: DatabaseError) -> Self {
        Stop::Pass(format!("tag records could not be written: {error}"))
    }
}

/// One tag sync pass for the pair. Never fails the cycle: a problem is
/// logged and the pass ends; the next cycle starts again from the records.
pub async fn run(ctx: &TagSyncContext<'_>) -> TagSyncReport {
    let mut report = TagSyncReport::default();
    if let Err(stop) = pass(ctx, &mut report).await {
        match stop {
            Stop::Pass(why) => {
                warn!(repo_id = ctx.repo_id, why, "tag sync pass ended early");
                report.skipped = Some(why);
            }
            Stop::Fault => report.skipped = Some("fault".into()),
        }
    }
    report.git_commands = ctx.git_commands.load(Ordering::Relaxed);
    report.svn_commands = ctx.svn_commands.load(Ordering::Relaxed);
    report
}

struct Pair {
    svn_url: String,
    branch_path: String,
    branch_url: String,
    tags_path: String,
}

impl Pair {
    fn url(&self, path: &str) -> Result<String, SvnError> {
        configured_branch_url(&self.svn_url, path)
    }
}

/// SVN as one revision shows it: every check of a pass reads this revision,
/// and every write of the pass names it as its base, so SVN refuses a write
/// whose path changed after the check.
struct SvnView {
    rev: i64,
    /// The tags directory's entries, listed once (`None` inside: no such
    /// directory).
    tags: Option<Option<BTreeMap<String, SvnNodeAtHead>>>,
    /// Directories this pass created.
    made: BTreeSet<String>,
    /// This pass wrote to SVN.
    wrote: bool,
}

impl SvnView {
    fn new(rev: i64) -> Self {
        Self {
            rev,
            tags: None,
            made: BTreeSet::new(),
            wrote: false,
        }
    }

    /// The tags directory's entries, listed once for the pass; `None` when
    /// there is no such directory.
    async fn tags_dir(
        &mut self,
        ctx: &TagSyncContext<'_>,
        pair: &Pair,
    ) -> Result<Option<&BTreeMap<String, SvnNodeAtHead>>, Stop> {
        if self.tags.is_none() {
            let listed = ctx
                .svn_cmd()
                .children_at(&pair.url(&pair.tags_path)?, self.rev)
                .await?;
            self.tags = Some(listed);
        }
        Ok(self.tags.as_ref().and_then(Option::as_ref))
    }

    /// The node at `path`. A name directly under the tags path comes from
    /// the one listing of the tags directory; any other path is read alone.
    async fn node(
        &mut self,
        ctx: &TagSyncContext<'_>,
        pair: &Pair,
        path: &str,
    ) -> Result<Option<SvnNodeAtHead>, Stop> {
        let name = path
            .strip_prefix(&pair.tags_path)
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|name| !name.is_empty() && !name.contains('/'));
        if let Some(name) = name {
            return Ok(self
                .tags_dir(ctx, pair)
                .await?
                .and_then(|children| children.get(name).cloned()));
        }
        if self.made.contains(path)
            || (path == pair.tags_path && self.tags_dir(ctx, pair).await?.is_some())
        {
            return Ok(Some(SvnNodeAtHead {
                kind: "dir".into(),
                last_changed_rev: self.rev,
            }));
        }
        Ok(ctx
            .svn_cmd()
            .node_at(&pair.url(path)?, Some(self.rev))
            .await?)
    }
}

/// Which fetched tags' commits Git can reach from a commit: one
/// `for-each-ref --merged` for each commit asked about, for every tag.
#[derive(Default)]
struct Reach {
    from: BTreeMap<String, HashSet<String>>,
}

impl Reach {
    async fn reaches(&mut self, ctx: &TagSyncContext<'_>, from: &str, tag: &str) -> bool {
        if !self.from.contains_key(from) {
            let merged = format!("--merged={from}");
            let names = git(
                ctx,
                &[
                    "for-each-ref",
                    &merged,
                    "--format=%(refname)",
                    TAG_NAMESPACE,
                ],
            )
            .await
            .filter(|output| output.status.success())
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter_map(|line| line.strip_prefix(TAG_NAMESPACE))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
            self.from.insert(from.to_string(), names);
        }
        self.from.get(from).is_some_and(|names| names.contains(tag))
    }
}

/// What the fetch found: the tags, and the listing as Git printed it.
struct Fetched {
    tags: Vec<GitTag>,
    listing: String,
    /// Tags of a tag, not peeled yet.
    nested: Vec<usize>,
}

/// The fingerprint of everything a pass decides from: when it equals the
/// one the last completed pass left, the pass would change nothing.
#[allow(clippy::too_many_arguments)]
fn fingerprint(
    pair: &Pair,
    overlap: Option<&str>,
    listing: &str,
    youngest: i64,
    watermark: &str,
    mapping: &str,
    rows: &[PairTag],
) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut part = |value: &str| {
        hash.update(value.len().to_le_bytes());
        hash.update(value.as_bytes());
    };
    part("tag-sync-fingerprint-v1");
    part(&pair.svn_url);
    part(&pair.branch_path);
    part(&pair.tags_path);
    part(overlap.unwrap_or_default());
    part(listing);
    part(&youngest.to_string());
    part(watermark);
    part(mapping);
    for row in rows {
        part(&format!(
            "{}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}",
            row.name,
            row.state,
            row.reason,
            row.git_target_sha,
            row.svn_path,
            row.svn_revision_created,
            row.svn_copy_git_sha,
            row.intent.as_ref().map(|intent| &intent.id)
        ));
    }
    hex::encode(hash.finalize())
}

async fn pass(ctx: &TagSyncContext<'_>, report: &mut TagSyncReport) -> Result<(), Stop> {
    let settings = match ctx.db.tag_sync_settings(ctx.repo_id) {
        Ok(Some(settings)) => settings,
        Ok(None) => return Ok(()),
        Err(error) => {
            debug!(repo_id = ctx.repo_id, %error, "tag sync settings unavailable");
            return Ok(());
        }
    };
    if !settings.sync_tags {
        report.skipped = Some("off".into());
        return Ok(());
    }
    let repo = ctx
        .db
        .get_repository(ctx.repo_id)?
        .ok_or_else(|| Stop::Pass("the pair is not registered".into()))?;
    let tags_path = effective_tags_path(&repo.svn_branch, settings.svn_tags_path.as_deref())
        .map_err(Stop::Pass)?;
    let branch_path = repo.svn_branch.trim_matches('/').to_string();
    let pair = Pair {
        branch_url: configured_branch_url(&repo.svn_url, &branch_path)?,
        svn_url: repo.svn_url,
        branch_path,
        tags_path,
    };

    // What every cycle pays: the fetch, one listing, SVN's youngest revision.
    let mut fetched = fetch_tags(ctx).await?;
    let listing = std::mem::take(&mut fetched.listing);
    let youngest = ctx.svn_cmd().info().await?.latest_rev;
    let overlap = tags_path_overlap(ctx.db, ctx.repo_id, &pair.svn_url, &pair.tags_path)?;
    let watermark = ctx.db.get_repo_watermark(ctx.repo_id)?.1;
    let mapping = ctx.db.tag_sync_mapping_progress(ctx.repo_id)?;
    let rows = ctx.db.pair_tags(ctx.repo_id)?;
    let inputs = |rows: &[PairTag]| {
        fingerprint(
            &pair,
            overlap.as_deref(),
            &listing,
            youngest,
            &watermark,
            &mapping,
            rows,
        )
    };
    let settled = rows.iter().all(|row| row.intent.is_none());
    if settled && ctx.db.tag_sync_fingerprint(ctx.repo_id)? == Some(inputs(&rows)) {
        report.skipped = Some("unchanged".into());
        return Ok(());
    }
    ctx.db.set_tag_sync_fingerprint(ctx.repo_id, None)?;
    peel_nested(ctx, &mut fetched).await;

    let mut view = SvnView::new(youngest);
    // Settle what an earlier pass left in flight before planning anything.
    for row in &rows {
        if let Some(intent) = &row.intent {
            settle(ctx, &pair, &mut view, row, intent, report).await?;
        }
    }
    let rows: BTreeMap<String, PairTag> = ctx
        .db
        .pair_tags(ctx.repo_id)?
        .into_iter()
        .map(|row| (row.name.clone(), row))
        .collect();

    if let Some(problem) = &overlap {
        // Nothing is written under a path another pair syncs as its branch.
        warn!(repo_id = ctx.repo_id, problem, "tag sync holds every tag");
        for tag in &fetched.tags {
            let row = rows.get(&tag.name);
            if row.is_some_and(|row| row.intent.is_some()) {
                continue;
            }
            hold(
                ctx,
                row,
                &tag.name,
                tag.commit.as_deref(),
                state::HELD,
                reason::TAGS_PATH_OVERLAPS_PAIR,
                report,
            )?;
        }
    } else {
        let mut reach = Reach::default();
        for tag in &fetched.tags {
            plan_tag(
                ctx,
                &pair,
                &mut view,
                &mut reach,
                tag,
                rows.get(&tag.name),
                &watermark,
                report,
            )
            .await?;
        }
        for (name, row) in &rows {
            if row.intent.is_some() || fetched.tags.iter().any(|tag| &tag.name == name) {
                continue;
            }
            plan_removed(ctx, &pair, &mut view, row, report).await?;
        }
    }
    if report.created + report.moved + report.deleted + report.held > 0 {
        info!(
            repo_id = ctx.repo_id,
            created = report.created,
            moved = report.moved,
            deleted = report.deleted,
            held = report.held,
            waiting = report.waiting,
            "tag sync pass"
        );
    }
    // A pass that wrote nothing leaves the fingerprint of what it saw, with
    // the rows as it left them: the next cycle stops early unless something
    // changes. After a write, SVN's youngest revision moved anyway.
    if !view.wrote {
        let rows = ctx.db.pair_tags(ctx.repo_id)?;
        if rows.iter().all(|row| row.intent.is_none()) {
            ctx.db
                .set_tag_sync_fingerprint(ctx.repo_id, Some(&inputs(&rows)))?;
        }
    }
    Ok(())
}

async fn git(ctx: &TagSyncContext<'_>, args: &[&str]) -> Option<std::process::Output> {
    ctx.git_commands.fetch_add(1, Ordering::Relaxed);
    let auth = crate::git::subprocess_auth::GitHttpAuth::for_workdir_origin(
        &ctx.git_dir,
        ctx.git_token.as_deref(),
    );
    let mut command =
        crate::git::subprocess_auth::build_git_cli_command(&ctx.git_dir, args, auth.as_ref());
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::process::run(
        tokio::process::Command::from(command),
        GIT_TIMEOUT,
        ctx.cancel.as_ref(),
    )
    .await
    .ok()
}

/// Fetch the remote's tags into the private namespace, pruning tags the
/// remote no longer has and following tags it moved, then list them. The
/// branch fetches elsewhere keep `--no-tags`; so does this one, which takes
/// tags only through its explicit refspec.
async fn fetch_tags(ctx: &TagSyncContext<'_>) -> Result<Fetched, Stop> {
    let refspec = format!("+refs/tags/*:{TAG_NAMESPACE}*");
    let fetched = git(
        ctx,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--prune",
            "--no-write-fetch-head",
            "origin",
            &refspec,
        ],
    )
    .await;
    match fetched {
        Some(output) if output.status.success() => {}
        Some(output) => {
            let detail = crate::errors::redact_vcs_error_detail(
                String::from_utf8_lossy(&output.stderr).trim(),
            );
            return Err(Stop::Pass(format!(
                "Git tags could not be fetched: {detail}"
            )));
        }
        None => return Err(Stop::Pass("Git tags could not be fetched".into())),
    }
    // The inspected branch tip is listed too: whether a tag waits depends on it.
    let listed = git(
        ctx,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objecttype)%00%(objectname)%00%(*objecttype)%00%(*objectname)",
            TAG_NAMESPACE,
            INSPECTED_TIP,
        ],
    )
    .await
    .filter(|output| output.status.success())
    .ok_or_else(|| Stop::Pass("fetched Git tags could not be listed".into()))?;
    let listing = String::from_utf8_lossy(&listed.stdout).to_string();
    let mut tags = Vec::new();
    let mut nested = Vec::new();
    for line in listing.lines() {
        let fields: Vec<&str> = line.split('\0').collect();
        let [refname, kind, object, peeled_kind, peeled] = fields.as_slice() else {
            continue;
        };
        let Some(name) = refname.strip_prefix(TAG_NAMESPACE) else {
            continue;
        };
        let (commit, tag_object) = match (*kind, *peeled_kind) {
            ("commit", _) => (Some(object.to_string()), None),
            ("tag", "commit") => (Some(peeled.to_string()), Some(object.to_string())),
            ("tag", "tag") => {
                nested.push(tags.len());
                (None, Some(object.to_string()))
            }
            ("tag", _) => (None, Some(object.to_string())),
            _ => (None, None),
        };
        tags.push(GitTag {
            name: name.to_string(),
            commit,
            tag_object,
        });
    }
    Ok(Fetched {
        tags,
        listing,
        nested,
    })
}

/// Peel each tag of a tag the long way. Only such tags cost a command each,
/// and only in a pass that runs.
async fn peel_nested(ctx: &TagSyncContext<'_>, fetched: &mut Fetched) {
    for index in std::mem::take(&mut fetched.nested) {
        let Some(object) = fetched.tags[index].tag_object.clone() else {
            continue;
        };
        let target = format!("{object}^{{commit}}");
        fetched.tags[index].commit = git(ctx, &["rev-parse", "--verify", "--quiet", &target])
            .await
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string());
    }
}

/// The SVN log message of a tag write: the annotated tag's message when
/// there is one, then the service marker and the write's id. The SVN author
/// is the pair's SVN account, as for every Git→SVN commit.
async fn tag_message(
    ctx: &TagSyncContext<'_>,
    tag: &GitTag,
    commit: &str,
    intent_id: &str,
    action: &str,
) -> String {
    let mut text = String::new();
    if let Some(object) = &tag.tag_object {
        if let Some(output) = git(ctx, &["cat-file", "tag", object])
            .await
            .filter(|output| output.status.success())
        {
            let raw = String::from_utf8_lossy(&output.stdout);
            // The message follows the header's first blank line; a
            // signature, when there is one, is not part of it.
            if let Some((_, body)) = raw.split_once("\n\n") {
                let body = body
                    .split("-----BEGIN PGP SIGNATURE-----")
                    .next()
                    .unwrap_or_default()
                    .split("-----BEGIN SSH SIGNATURE-----")
                    .next()
                    .unwrap_or_default();
                text = body.trim().to_string();
            }
        }
    }
    if text.is_empty() {
        text = format!("Tag {}", tag.name);
    }
    let short = &commit[..8.min(commit.len())];
    format!(
        "{text}\n\n[reposync] {action} tag {} from Git {short}\n{LOG_TRAILER} {intent_id}\nRepoSync-Tag-Commit: {commit}",
        tag.name
    )
}

/// The tagger of an annotated tag, for the audit entry.
async fn tagger(ctx: &TagSyncContext<'_>, tag: &GitTag) -> Option<String> {
    let object = tag.tag_object.as_ref()?;
    let output = git(ctx, &["cat-file", "tag", object])
        .await
        .filter(|output| output.status.success())?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();
    let line = raw
        .lines()
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix("tagger "))?;
    // "Name <mail> 1700000000 +0000": keep the name and the address.
    Some(match line.rfind('>') {
        Some(end) => line[..=end].to_string(),
        None => line.to_string(),
    })
}

fn carries(message: &str, intent_id: &str) -> bool {
    message
        .lines()
        .any(|line| line.trim() == format!("{LOG_TRAILER} {intent_id}"))
}

/// Settle a write an earlier pass recorded and did not confirm.
async fn settle(
    ctx: &TagSyncContext<'_>,
    pair: &Pair,
    view: &mut SvnView,
    row: &PairTag,
    intent: &TagWriteIntent,
    report: &mut TagSyncReport,
) -> Result<(), Stop> {
    let url = pair.url(&intent.svn_path)?;
    let node = view.node(ctx, pair, &intent.svn_path).await?;
    let ours = match &node {
        Some(node) => carries(
            &ctx.svn_cmd()
                .revision_message(&url, node.last_changed_rev)
                .await?,
            &intent.id,
        ),
        None => false,
    };
    // A delete whose path holds a node again: SVN has the delete when a
    // revision since the intent, on the parent directory, carries its id
    // (the path was made again by hand after it).
    let deleted_then_made_again = match (intent.action, &node) {
        (TagWriteAction::Delete, Some(_)) => {
            let parent = intent
                .svn_path
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .unwrap_or_default();
            view.rev > intent.pre_write_revision
                && ctx
                    .svn_cmd()
                    .revision_messages(&pair.url(parent)?, intent.pre_write_revision + 1, view.rev)
                    .await?
                    .iter()
                    .any(|(_, message)| carries(message, &intent.id))
        }
        _ => false,
    };
    let delete_done =
        intent.action == TagWriteAction::Delete && (node.is_none() || deleted_then_made_again);
    match (intent.action, node, ours) {
        (TagWriteAction::Create | TagWriteAction::Replace, Some(node), true) => {
            ctx.db.confirm_pair_tag_write(
                ctx.repo_id,
                &row.name,
                &intent.id,
                node.last_changed_rev,
            )?;
            info!(repo_id = ctx.repo_id, tag = %row.name, revision = node.last_changed_rev, "recorded tag write confirmed from SVN");
            audit_write(ctx, row, intent, node.last_changed_rev, None, report);
        }
        (TagWriteAction::Delete, _, _) if delete_done => {
            // The row goes with the confirmation: a path made again by hand
            // is not the engine's and is never looked at for this row again.
            ctx.db.confirm_pair_tag_write(
                ctx.repo_id,
                &row.name,
                &intent.id,
                intent.pre_write_revision,
            )?;
            info!(repo_id = ctx.repo_id, tag = %row.name, "recorded tag delete confirmed from SVN");
            audit_write(ctx, row, intent, intent.pre_write_revision, None, report);
        }
        _ => {
            // SVN does not have the write: drop the intent and plan again.
            ctx.db
                .abandon_pair_tag_write(ctx.repo_id, &row.name, &intent.id, false)?;
            info!(repo_id = ctx.repo_id, tag = %row.name, "recorded tag write is not in SVN; planning again");
        }
    }
    Ok(())
}

fn audit_write(
    ctx: &TagSyncContext<'_>,
    row: &PairTag,
    intent: &TagWriteIntent,
    revision: i64,
    tagger: Option<&str>,
    report: &mut TagSyncReport,
) {
    let (action, details) = match intent.action {
        TagWriteAction::Create => {
            report.created += 1;
            (
                "tag_created",
                format!(
                    "Git tag {} -> SVN {} r{revision} (copy of the branch at r{})",
                    row.name,
                    intent.svn_path,
                    intent.source_revision.unwrap_or_default()
                ),
            )
        }
        TagWriteAction::Replace => {
            report.moved += 1;
            (
                "tag_moved",
                format!(
                    "Git tag {} moved -> SVN {} replaced in r{revision} (copy of the branch at r{}; was {})",
                    row.name,
                    intent.svn_path,
                    intent.source_revision.unwrap_or_default(),
                    row.svn_path.as_deref().unwrap_or("absent")
                ),
            )
        }
        TagWriteAction::Delete => {
            report.deleted += 1;
            (
                "tag_deleted",
                format!(
                    "Git tag {} deleted -> SVN {} deleted",
                    row.name, intent.svn_path
                ),
            )
        }
    };
    let details = match tagger {
        Some(tagger) => format!("{details}; tagger {tagger}"),
        None => details,
    };
    let _ = ctx.db.insert_audit_log_with_repo(AuditLogInput {
        action,
        direction: Some("git_to_svn"),
        svn_rev: (intent.action != TagWriteAction::Delete).then_some(revision),
        git_sha: intent.git_sha.as_deref(),
        author: None,
        details: Some(&details),
        success: true,
        repo_id: Some(ctx.repo_id),
    });
}

/// Record a hold or a wait; a new or changed hold is audited once. Nothing
/// is written when `row` already says so.
fn hold(
    ctx: &TagSyncContext<'_>,
    row: Option<&PairTag>,
    name: &str,
    commit: Option<&str>,
    state_value: &str,
    why: &str,
    report: &mut TagSyncReport,
) -> Result<(), Stop> {
    let same = row.is_some_and(|row| {
        row.intent.is_none()
            && row.state == state_value
            && row.reason.as_deref() == Some(why)
            && row.git_target_sha.as_deref() == commit
    });
    let changed = !same
        && ctx
            .db
            .set_pair_tag_status(ctx.repo_id, name, commit, state_value, Some(why))?;
    if state_value == state::WAITING {
        report.waiting += 1;
        return Ok(());
    }
    if changed {
        report.held += 1;
        info!(
            repo_id = ctx.repo_id,
            tag = name,
            reason = why,
            "Git tag held"
        );
        let _ = ctx.db.insert_audit_log_with_repo(AuditLogInput {
            action: "tag_held",
            direction: Some("git_to_svn"),
            svn_rev: None,
            git_sha: commit,
            author: None,
            details: Some(&format!("Git tag {name} held: {why}")),
            success: true,
            repo_id: Some(ctx.repo_id),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn plan_tag(
    ctx: &TagSyncContext<'_>,
    pair: &Pair,
    view: &mut SvnView,
    reach: &mut Reach,
    tag: &GitTag,
    row: Option<&PairTag>,
    watermark: &str,
    report: &mut TagSyncReport,
) -> Result<(), Stop> {
    let commit = tag.commit.as_deref();
    if let Some(why) = tag_name_problem(&tag.name) {
        return hold(ctx, row, &tag.name, commit, state::HELD, why, report);
    }
    let Some(commit) = commit else {
        return hold(
            ctx,
            row,
            &tag.name,
            None,
            state::HELD,
            reason::TAG_NOT_A_COMMIT,
            report,
        );
    };
    let Some(source_revision) = ctx
        .db
        .mapped_svn_revision_for_git_commit(ctx.repo_id, commit)?
    else {
        // Not mapped: handled without an SVN revision, still to come, or
        // not on the branch at all. The engine's copy, if any, stays.
        let (state_value, why) =
            if !watermark.is_empty() && reach.reaches(ctx, watermark, &tag.name).await {
                (state::HELD, reason::COMMIT_HAS_NO_SVN_REVISION)
            } else if reach.reaches(ctx, INSPECTED_TIP, &tag.name).await {
                (state::WAITING, reason::COMMIT_NOT_SYNCED_YET)
            } else {
                (state::HELD, reason::COMMIT_NOT_ON_PAIR_BRANCH)
            };
        return hold(ctx, row, &tag.name, Some(commit), state_value, why, report);
    };

    let target_path = format!("{}/{}", pair.tags_path, tag.name);
    let engine_copy = row.and_then(PairTag::engine_copy);
    if let (Some(row), Some(_)) = (row, engine_copy) {
        if row.svn_copy_git_sha.as_deref() == Some(commit) {
            // The engine's copy already is this commit.
            if row.state != state::CREATED || row.git_target_sha.as_deref() != Some(commit) {
                ctx.db.set_pair_tag_status(
                    ctx.repo_id,
                    &tag.name,
                    Some(commit),
                    state::CREATED,
                    None,
                )?;
            }
            return Ok(());
        }
    }

    let held = |why: &'static str| (state::HELD, why);
    let action = match engine_copy {
        Some((path, created)) => match view.node(ctx, pair, path).await? {
            Some(node) if node.last_changed_rev != created => {
                Err(held(reason::SVN_TAG_CHANGED_OUTSIDE))
            }
            Some(_) => {
                if path != target_path && view.node(ctx, pair, &target_path).await?.is_some() {
                    Err(held(reason::TAG_EXISTS_IN_SVN))
                } else {
                    Ok(TagWriteAction::Replace)
                }
            }
            // The copy is gone from SVN: start again with a new one.
            None => {
                if view.node(ctx, pair, &target_path).await?.is_some() {
                    Err(held(reason::TAG_EXISTS_IN_SVN))
                } else {
                    Ok(TagWriteAction::Create)
                }
            }
        },
        None => {
            if view.node(ctx, pair, &target_path).await?.is_some() {
                Err(held(reason::TAG_EXISTS_IN_SVN))
            } else {
                Ok(TagWriteAction::Create)
            }
        }
    };
    let action = match action {
        Ok(action) => action,
        Err((state_value, why)) => {
            return hold(ctx, row, &tag.name, Some(commit), state_value, why, report);
        }
    };
    let replaced = match action {
        TagWriteAction::Replace => engine_copy.map(|(path, _)| path.to_string()),
        _ => None,
    };

    let intent = TagWriteIntent {
        id: uuid::Uuid::new_v4().to_string(),
        action,
        git_sha: Some(commit.to_string()),
        svn_path: target_path.clone(),
        source_revision: Some(source_revision),
        pre_write_revision: view.rev,
    };
    let row_before = row.cloned().unwrap_or_else(|| PairTag {
        name: tag.name.clone(),
        git_target_sha: Some(commit.to_string()),
        svn_path: None,
        svn_revision_created: None,
        svn_source_revision: None,
        svn_copy_git_sha: None,
        state: state::WAITING.into(),
        reason: None,
        intent: None,
        updated_at: String::new(),
    });
    let label = if action == TagWriteAction::Replace {
        "moved"
    } else {
        "created"
    };
    let message = tag_message(ctx, tag, commit, &intent.id, label).await;
    let made = missing_parents(ctx, pair, view, &target_path).await?;
    let mut actions = Vec::new();
    for parent in &made {
        actions.extend(["mkdir".to_string(), pair.url(parent)?]);
    }
    if let Some(old) = &replaced {
        actions.extend(["rm".to_string(), pair.url(old)?]);
    }
    actions.extend([
        "cp".to_string(),
        source_revision.to_string(),
        pair.branch_url.clone(),
        pair.url(&target_path)?,
    ]);
    let Some(revision) = write(
        ctx,
        view,
        &tag.name,
        Some(commit),
        &intent,
        replaced.as_deref(),
        &actions,
        &message,
        report,
    )
    .await?
    else {
        return Ok(());
    };
    // The parents this write made exist for the pass's later writes.
    view.made.extend(made);
    if ctx
        .db
        .confirm_pair_tag_write(ctx.repo_id, &tag.name, &intent.id, revision)?
    {
        let tagger = tagger(ctx, tag).await;
        audit_write(
            ctx,
            &row_before,
            &intent,
            revision,
            tagger.as_deref(),
            report,
        );
        info!(repo_id = ctx.repo_id, tag = %tag.name, revision, branch = %pair.branch_path, source_revision, "Git tag copied to SVN");
    }
    Ok(())
}

/// Record the intent, then send one `svnmucc` commit based on the view's
/// revision. `Some(revision)` when SVN took it; `None` when SVN refused it
/// because a path changed after the check: nothing was written, the intent
/// is dropped, and a replace or delete is held with
/// [`reason::SVN_TAG_CHANGED_OUTSIDE`].
#[allow(clippy::too_many_arguments)]
async fn write(
    ctx: &TagSyncContext<'_>,
    view: &mut SvnView,
    name: &str,
    commit: Option<&str>,
    intent: &TagWriteIntent,
    changed_path: Option<&str>,
    actions: &[String],
    message: &str,
    report: &mut TagSyncReport,
) -> Result<Option<i64>, Stop> {
    ctx.db
        .record_pair_tag_write(ctx.repo_id, name, commit, intent)?;
    if ctx.fault == Some(TagSyncFault::StopAfterIntent) {
        return Err(Stop::Fault);
    }
    if let (Some(path), Some(before_write)) = (changed_path, &ctx.before_write) {
        before_write(path);
    }
    let written = ctx
        .svn_cmd()
        .url_operations(actions, message, view.rev)
        .await;
    let revision = match written {
        Ok(revision) => revision,
        Err(error) if is_out_of_date(&error) => {
            // SVN refused the whole commit: nothing of it is in SVN.
            ctx.db
                .abandon_pair_tag_write(ctx.repo_id, name, &intent.id, false)?;
            if changed_path.is_some() {
                warn!(repo_id = ctx.repo_id, tag = name, %error, "SVN refused a tag write: the copy changed after it was checked");
                let row = ctx.db.pair_tag(ctx.repo_id, name)?;
                hold(
                    ctx,
                    row.as_ref(),
                    name,
                    commit,
                    state::HELD,
                    reason::SVN_TAG_CHANGED_OUTSIDE,
                    report,
                )?;
            } else {
                info!(repo_id = ctx.repo_id, tag = name, %error, "SVN refused a tag copy: the path changed after it was checked; planning again");
            }
            return Ok(None);
        }
        Err(error @ SvnError::BinaryNotFound(_)) => {
            // Nothing was sent. Without svnmucc no write can name its base.
            ctx.db
                .abandon_pair_tag_write(ctx.repo_id, name, &intent.id, false)?;
            return Err(Stop::Pass(format!(
                "tag sync needs svnmucc (part of Subversion): {error}"
            )));
        }
        Err(error) => {
            // The write may or may not be in SVN; the next pass settles it
            // from SVN before anything else is written for this tag.
            return Err(Stop::Pass(format!(
                "SVN write for tag {name} failed; settled at the next cycle: {error}"
            )));
        }
    };
    view.wrote = true;
    if ctx.fault == Some(TagSyncFault::StopAfterWrite) {
        return Err(Stop::Fault);
    }
    Ok(Some(revision))
}

/// The parents of `path`, outermost first.
fn parent_paths(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    (1..parts.len()).map(|end| parts[..end].join("/")).collect()
}

/// The parents of `path` that the view lacks, outermost first: `svnmucc`
/// has no `--parents`, so each gets a `mkdir` action.
async fn missing_parents(
    ctx: &TagSyncContext<'_>,
    pair: &Pair,
    view: &mut SvnView,
    path: &str,
) -> Result<Vec<String>, Stop> {
    let mut missing = Vec::new();
    for parent in parent_paths(path).into_iter().rev() {
        if view.node(ctx, pair, &parent).await?.is_some() {
            break;
        }
        missing.push(parent);
    }
    missing.reverse();
    Ok(missing)
}

/// A tag row whose Git tag is gone: delete the engine's copy, if SVN still
/// holds it as the engine left it. Otherwise the row goes: the copy is gone,
/// or someone changed it (held once, reported, and never touched again).
async fn plan_removed(
    ctx: &TagSyncContext<'_>,
    pair: &Pair,
    view: &mut SvnView,
    row: &PairTag,
    report: &mut TagSyncReport,
) -> Result<(), Stop> {
    let Some((path, created)) = row.engine_copy() else {
        ctx.db.forget_pair_tag(ctx.repo_id, &row.name)?;
        return Ok(());
    };
    match view.node(ctx, pair, path).await? {
        None => {
            ctx.db.forget_pair_tag(ctx.repo_id, &row.name)?;
            return Ok(());
        }
        Some(node) if node.last_changed_rev != created => {
            hold(
                ctx,
                Some(row),
                &row.name,
                None,
                state::HELD,
                reason::SVN_TAG_CHANGED_OUTSIDE,
                report,
            )?;
            ctx.db.forget_pair_tag(ctx.repo_id, &row.name)?;
            return Ok(());
        }
        Some(_) => {}
    }
    let intent = TagWriteIntent {
        id: uuid::Uuid::new_v4().to_string(),
        action: TagWriteAction::Delete,
        git_sha: None,
        svn_path: path.to_string(),
        source_revision: None,
        pre_write_revision: view.rev,
    };
    let message = format!(
        "Delete tag {}\n\n[reposync] deleted tag {} (deleted in Git)\n{LOG_TRAILER} {}",
        row.name, row.name, intent.id
    );
    let actions = ["rm".to_string(), pair.url(path)?];
    let Some(revision) = write(
        ctx,
        view,
        &row.name,
        None,
        &intent,
        Some(path),
        &actions,
        &message,
        report,
    )
    .await?
    else {
        // Refused: held as changed outside. The Git tag is gone, so the
        // row has nothing left to wait for.
        ctx.db.forget_pair_tag(ctx.repo_id, &row.name)?;
        return Ok(());
    };
    if ctx
        .db
        .confirm_pair_tag_write(ctx.repo_id, &row.name, &intent.id, revision)?
    {
        audit_write(ctx, row, &intent, revision, None, report);
        info!(repo_id = ctx.repo_id, tag = %row.name, revision, "SVN tag copy deleted");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_layouts_derive_the_sibling_tags_directory() {
        assert_eq!(derived_tags_path("trunk").as_deref(), Some("tags"));
        assert_eq!(derived_tags_path("/trunk/").as_deref(), Some("tags"));
        assert_eq!(derived_tags_path("branches/x").as_deref(), Some("tags"));
        assert_eq!(
            derived_tags_path("project/trunk").as_deref(),
            Some("project/tags")
        );
        assert_eq!(
            derived_tags_path("project/branches/release-1").as_deref(),
            Some("project/tags")
        );
        assert_eq!(derived_tags_path(""), None);
        assert_eq!(derived_tags_path("main"), None);
        assert_eq!(derived_tags_path("branches"), None);
        assert_eq!(derived_tags_path("branches/a/b"), None);
    }

    #[test]
    fn a_tags_path_must_lie_beside_the_branch() {
        assert_eq!(tags_path_problem("trunk", "tags"), None);
        assert_eq!(tags_path_problem("trunk", "/releases/tags"), None);
        assert_eq!(tags_path_problem("branches/x", "tags"), None);
        assert!(tags_path_problem("trunk", "trunk").is_some());
        assert!(tags_path_problem("trunk", "trunk/tags").is_some());
        assert!(tags_path_problem("branches/x", "branches").is_some());
        assert!(tags_path_problem("trunk", "").is_some());
        assert!(tags_path_problem("trunk", "../tags").is_some());
        assert!(tags_path_problem("trunk", "tags/../x").is_some());
        assert!(tags_path_problem("trunk", "tags//x").is_some());
        assert!(tags_path_problem("trunk", "https://other/tags").is_some());
        assert!(tags_path_problem("", "tags").is_some());
    }

    #[test]
    fn another_pairs_branch_is_compared_as_a_repository_url() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        for (id, url, branch) in [
            ("self", "file:///svn/repo", "trunk"),
            ("feature", "FILE:///svn/repo/", "branches/feature"),
            ("lib", "file:///svn/repo/sub", "lib"),
            ("elsewhere", "file:///svn/other", "tags"),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO repositories (id, name, svn_url, svn_branch, created_at, updated_at)
                     VALUES (?1, ?1, ?2, ?3, 't', 't')",
                    rusqlite::params![id, url, branch],
                )
                .unwrap();
        }
        let overlap =
            |path: &str| tags_path_overlap(&db, "self", "file:///svn/repo", path).unwrap();
        assert_eq!(overlap("tags"), None);
        assert_eq!(overlap("sub/tags"), None);
        assert_eq!(overlap("branches/feature-tags"), None);
        for (path, how) in [
            ("branches/feature", "is"),
            ("branches", "contains"),
            ("branches/feature/tags", "lies inside"),
            ("sub", "contains"),
            ("sub/lib/x", "lies inside"),
        ] {
            let problem = overlap(path).unwrap_or_else(|| panic!("{path}"));
            assert!(
                problem.contains(&format!(" {how} the SVN branch of pair ")),
                "{problem}"
            );
        }
    }

    #[test]
    fn svn_refusals_for_a_changed_path_are_told_apart() {
        let refused = |stderr: &str| {
            is_out_of_date(&SvnError::CommandFailed {
                exit_code: 1,
                stderr: stderr.into(),
            })
        };
        assert!(refused(
            "svnmucc: E160028: Directory '/tags/v1' is out of date"
        ));
        assert!(refused(
            "svnmucc: E160020: File already exists: path '/tags'"
        ));
        assert!(refused("svnmucc: E170004: Item '/tags/v1' is out of date"));
        assert!(!refused("svnmucc: E170001: Authorization failed"));
        assert!(!is_out_of_date(&SvnError::BinaryNotFound("svnmucc".into())));
    }

    #[test]
    fn the_effective_path_is_the_set_one_else_the_derived_one() {
        assert_eq!(effective_tags_path("trunk", None).unwrap(), "tags");
        assert_eq!(effective_tags_path("trunk", Some(" ")).unwrap(), "tags");
        assert_eq!(effective_tags_path("trunk", Some("/rel")).unwrap(), "rel");
        assert!(effective_tags_path("main", None).is_err());
        assert_eq!(effective_tags_path("main", Some("tags")).unwrap(), "tags");
        assert!(effective_tags_path("trunk", Some("trunk/x")).is_err());
    }

    #[test]
    fn tag_names_are_carried_only_as_one_plain_segment() {
        for name in ["v1", "v1.0.2", "Release_2", "1.0+build-7", "a"] {
            assert_eq!(tag_name_problem(name), None, "{name}");
        }
        assert_eq!(
            tag_name_problem("release/1.0"),
            Some(reason::TAG_NAME_NESTED)
        );
        for name in ["-x", ".hidden", "a b", "a@b", "caf\u{e9}", "a:b", "", "x%y"] {
            assert_eq!(
                tag_name_problem(name),
                Some(reason::TAG_NAME_NOT_SVN_SAFE),
                "{name}"
            );
        }
        assert_eq!(
            tag_name_problem(&"a".repeat(201)),
            Some(reason::TAG_NAME_NOT_SVN_SAFE)
        );
    }
}
