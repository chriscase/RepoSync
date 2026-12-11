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
//! Crash safety: each SVN write is recorded in its `pair_tags` row (an
//! intent with its own id) before it is issued, and the id is written into
//! the SVN log message. The row is confirmed after SVN answers. A row left
//! with an intent (a crash, a lost answer, an error) is settled at the start
//! of the next cycle from SVN itself: the path holds a node whose last
//! revision carries the id (the write is there: confirm it), or it does not
//! (the write is not there: drop the intent and plan again). A create never
//! overwrites a path, so a settled intent never leads to a second copy.

use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use tracing::{debug, info, warn};

use crate::db::pair_tags::{state, PairTag, TagWriteAction, TagWriteIntent};
use crate::db::queries::AuditLogInput;
use crate::db::Database;
use crate::errors::SvnError;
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
    /// Why the pass did nothing, when it did nothing.
    pub skipped: Option<String>,
    pub created: usize,
    pub moved: usize,
    pub deleted: usize,
    /// Holds reported in this pass (new or changed).
    pub held: usize,
    pub waiting: usize,
}

/// Everything a pass needs from the engine.
pub struct TagSyncContext<'a> {
    pub db: &'a Database,
    pub repo_id: &'a str,
    /// The engine's SVN client: its credentials and timeouts.
    pub svn: SvnClient,
    /// The engine's Git bridge.
    pub git_dir: PathBuf,
    pub git_token: Option<String>,
    pub fault: Option<TagSyncFault>,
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

impl From<crate::errors::DatabaseError> for Stop {
    fn from(error: crate::errors::DatabaseError) -> Self {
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

    let tags = fetch_tags(ctx).await?;

    // Settle what an earlier pass left in flight before planning anything.
    for row in ctx.db.pair_tags(ctx.repo_id)? {
        if let Some(intent) = &row.intent {
            settle(ctx, &pair, &row, intent, report).await?;
        }
    }

    let rows: std::collections::BTreeMap<String, PairTag> = ctx
        .db
        .pair_tags(ctx.repo_id)?
        .into_iter()
        .map(|row| (row.name.clone(), row))
        .collect();
    let watermark = ctx.db.get_repo_watermark(ctx.repo_id)?.1;
    for tag in &tags {
        plan_tag(ctx, &pair, tag, rows.get(&tag.name), &watermark, report).await?;
    }
    for (name, row) in &rows {
        if row.intent.is_some() || tags.iter().any(|tag| &tag.name == name) {
            continue;
        }
        plan_removed(ctx, &pair, row, report).await?;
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
    Ok(())
}

async fn git(ctx: &TagSyncContext<'_>, args: &[&str]) -> Option<std::process::Output> {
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
    crate::process::run(tokio::process::Command::from(command), GIT_TIMEOUT, None)
        .await
        .ok()
}

/// Fetch the remote's tags into the private namespace, pruning tags the
/// remote no longer has and following tags it moved, then list them. The
/// branch fetches elsewhere keep `--no-tags`; so does this one, which takes
/// tags only through its explicit refspec.
async fn fetch_tags(ctx: &TagSyncContext<'_>) -> Result<Vec<GitTag>, Stop> {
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
    let listed = git(
        ctx,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objecttype)%00%(objectname)%00%(*objecttype)%00%(*objectname)",
            TAG_NAMESPACE,
        ],
    )
    .await
    .filter(|output| output.status.success())
    .ok_or_else(|| Stop::Pass("fetched Git tags could not be listed".into()))?;
    let mut tags = Vec::new();
    for line in String::from_utf8_lossy(&listed.stdout).lines() {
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
                // A tag of a tag: peel it the long way.
                let target = format!("{object}^{{commit}}");
                let commit = git(ctx, &["rev-parse", "--verify", "--quiet", &target])
                    .await
                    .filter(|output| output.status.success())
                    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string());
                (commit, Some(object.to_string()))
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
    Ok(tags)
}

async fn is_ancestor(ctx: &TagSyncContext<'_>, commit: &str, of: &str) -> bool {
    git(ctx, &["merge-base", "--is-ancestor", commit, of])
        .await
        .is_some_and(|output| output.status.success())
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

/// Settle a write an earlier pass recorded and did not confirm.
async fn settle(
    ctx: &TagSyncContext<'_>,
    pair: &Pair,
    row: &PairTag,
    intent: &TagWriteIntent,
    report: &mut TagSyncReport,
) -> Result<(), Stop> {
    let url = pair.url(&intent.svn_path)?;
    let node = ctx.svn.node_at_head(&url).await?;
    let ours = match &node {
        Some(node) => ctx
            .svn
            .revision_message(&url, node.last_changed_rev)
            .await?
            .lines()
            .any(|line| line.trim() == format!("{LOG_TRAILER} {}", intent.id)),
        None => false,
    };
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
        (TagWriteAction::Delete, None, _) => {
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

/// Record a hold or a wait; a new or changed hold is audited once.
fn hold(
    ctx: &TagSyncContext<'_>,
    name: &str,
    commit: Option<&str>,
    state_value: &str,
    why: &str,
    report: &mut TagSyncReport,
) -> Result<(), Stop> {
    let changed = ctx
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

async fn plan_tag(
    ctx: &TagSyncContext<'_>,
    pair: &Pair,
    tag: &GitTag,
    row: Option<&PairTag>,
    watermark: &str,
    report: &mut TagSyncReport,
) -> Result<(), Stop> {
    let commit = tag.commit.as_deref();
    if let Some(why) = tag_name_problem(&tag.name) {
        return hold(ctx, &tag.name, commit, state::HELD, why, report);
    }
    let Some(commit) = commit else {
        return hold(
            ctx,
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
            if !watermark.is_empty() && is_ancestor(ctx, commit, watermark).await {
                (state::HELD, reason::COMMIT_HAS_NO_SVN_REVISION)
            } else if is_ancestor(ctx, commit, INSPECTED_TIP).await {
                (state::WAITING, reason::COMMIT_NOT_SYNCED_YET)
            } else {
                (state::HELD, reason::COMMIT_NOT_ON_PAIR_BRANCH)
            };
        return hold(ctx, &tag.name, Some(commit), state_value, why, report);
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

    let action = match engine_copy {
        Some((path, created)) => {
            match ctx.svn.node_at_head(&pair.url(path)?).await? {
                Some(node) if node.last_changed_rev != created => {
                    return hold(
                        ctx,
                        &tag.name,
                        Some(commit),
                        state::HELD,
                        reason::SVN_TAG_CHANGED_OUTSIDE,
                        report,
                    );
                }
                Some(_) => {
                    if path != target_path
                        && ctx
                            .svn
                            .node_at_head(&pair.url(&target_path)?)
                            .await?
                            .is_some()
                    {
                        return hold(
                            ctx,
                            &tag.name,
                            Some(commit),
                            state::HELD,
                            reason::TAG_EXISTS_IN_SVN,
                            report,
                        );
                    }
                    TagWriteAction::Replace
                }
                // The copy is gone from SVN: start again with a new one.
                None => {
                    if ctx
                        .svn
                        .node_at_head(&pair.url(&target_path)?)
                        .await?
                        .is_some()
                    {
                        return hold(
                            ctx,
                            &tag.name,
                            Some(commit),
                            state::HELD,
                            reason::TAG_EXISTS_IN_SVN,
                            report,
                        );
                    }
                    TagWriteAction::Create
                }
            }
        }
        None => {
            if ctx
                .svn
                .node_at_head(&pair.url(&target_path)?)
                .await?
                .is_some()
            {
                return hold(
                    ctx,
                    &tag.name,
                    Some(commit),
                    state::HELD,
                    reason::TAG_EXISTS_IN_SVN,
                    report,
                );
            }
            TagWriteAction::Create
        }
    };

    let pre_write_revision = ctx.svn.info().await?.latest_rev;
    let intent = TagWriteIntent {
        id: uuid::Uuid::new_v4().to_string(),
        action,
        git_sha: Some(commit.to_string()),
        svn_path: target_path.clone(),
        source_revision: Some(source_revision),
        pre_write_revision,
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
    ctx.db
        .record_pair_tag_write(ctx.repo_id, &tag.name, Some(commit), &intent)?;
    if ctx.fault == Some(TagSyncFault::StopAfterIntent) {
        return Err(Stop::Fault);
    }

    let mut actions = missing_parents(ctx, pair, &target_path).await?;
    if action == TagWriteAction::Replace {
        let (old, _) = engine_copy.expect("a replace has the engine's copy");
        actions.extend(["rm".to_string(), pair.url(old)?]);
    }
    actions.extend([
        "cp".to_string(),
        source_revision.to_string(),
        pair.branch_url.clone(),
        pair.url(&target_path)?,
    ]);
    let written = match ctx.svn.url_operations(&actions, &message).await {
        Err(SvnError::BinaryNotFound(_)) => {
            // Without svnmucc a move is two revisions: the delete, then the
            // copy. Both carry the write's id.
            if action == TagWriteAction::Replace {
                let (old, _) = engine_copy.expect("a replace has the engine's copy");
                ctx.svn.url_delete(&pair.url(old)?, &message).await?;
            }
            ctx.svn
                .url_copy(
                    &pair.branch_url,
                    source_revision,
                    &pair.url(&target_path)?,
                    &message,
                )
                .await
        }
        other => other,
    };
    let revision = match written {
        Ok(revision) => revision,
        Err(error) => {
            // The write may or may not be in SVN; the next pass settles it
            // from SVN before anything else is written for this tag.
            return Err(Stop::Pass(format!(
                "SVN write for tag {} failed; settled at the next cycle: {error}",
                tag.name
            )));
        }
    };
    if ctx.fault == Some(TagSyncFault::StopAfterWrite) {
        return Err(Stop::Fault);
    }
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

/// `svnmucc mkdir` actions for the parents of `path` that HEAD lacks,
/// outermost first (svnmucc has no `--parents`).
async fn missing_parents(
    ctx: &TagSyncContext<'_>,
    pair: &Pair,
    path: &str,
) -> Result<Vec<String>, Stop> {
    let parts: Vec<&str> = path.split('/').collect();
    let mut missing = Vec::new();
    for end in (1..parts.len()).rev() {
        let parent = parts[..end].join("/");
        if ctx.svn.node_at_head(&pair.url(&parent)?).await?.is_some() {
            break;
        }
        missing.push(parent);
    }
    let mut actions = Vec::new();
    for parent in missing.iter().rev() {
        actions.extend(["mkdir".to_string(), pair.url(parent)?]);
    }
    Ok(actions)
}

/// A tag row whose Git tag is gone: delete the engine's copy, if SVN still
/// holds it as the engine left it; forget the row otherwise.
async fn plan_removed(
    ctx: &TagSyncContext<'_>,
    pair: &Pair,
    row: &PairTag,
    report: &mut TagSyncReport,
) -> Result<(), Stop> {
    let Some((path, created)) = row.engine_copy() else {
        ctx.db.forget_pair_tag(ctx.repo_id, &row.name)?;
        return Ok(());
    };
    let url = pair.url(path)?;
    match ctx.svn.node_at_head(&url).await? {
        None => {
            ctx.db.forget_pair_tag(ctx.repo_id, &row.name)?;
            return Ok(());
        }
        Some(node) if node.last_changed_rev != created => {
            return hold(
                ctx,
                &row.name,
                None,
                state::HELD,
                reason::SVN_TAG_CHANGED_OUTSIDE,
                report,
            );
        }
        Some(_) => {}
    }
    let intent = TagWriteIntent {
        id: uuid::Uuid::new_v4().to_string(),
        action: TagWriteAction::Delete,
        git_sha: None,
        svn_path: path.to_string(),
        source_revision: None,
        pre_write_revision: ctx.svn.info().await?.latest_rev,
    };
    let message = format!(
        "Delete tag {}\n\n[reposync] deleted tag {} (deleted in Git)\n{LOG_TRAILER} {}",
        row.name, row.name, intent.id
    );
    ctx.db
        .record_pair_tag_write(ctx.repo_id, &row.name, None, &intent)?;
    if ctx.fault == Some(TagSyncFault::StopAfterIntent) {
        return Err(Stop::Fault);
    }
    let written = match ctx
        .svn
        .url_operations(&["rm".to_string(), url.clone()], &message)
        .await
    {
        Err(SvnError::BinaryNotFound(_)) => ctx.svn.url_delete(&url, &message).await,
        other => other,
    };
    let revision = written.map_err(|error| {
        Stop::Pass(format!(
            "SVN delete for tag {} failed; settled at the next cycle: {error}",
            row.name
        ))
    })?;
    if ctx.fault == Some(TagSyncFault::StopAfterWrite) {
        return Err(Stop::Fault);
    }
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
