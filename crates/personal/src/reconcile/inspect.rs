use super::*;
use anyhow::bail;
use git2::{Delta, FileMode, Repository, Sort};
use reposync_core::file_policy::{FilePolicy, FilePolicyDecision};
use reposync_core::history_inspect::{inspect_fetched_history, resolve_personal_checkpoint};
use reposync_core::path_projection::{svn_log_path_to_branch_relative, svn_path_identity};
use reposync_core::svn::operand::validate_relative_path;

pub(super) fn regular(policy: &FilePolicy, path: &str, bytes: &[u8]) -> bool {
    validate_relative_path(path).is_ok()
        && !path
            .split('/')
            .any(|p| p.eq_ignore_ascii_case(".gitattributes"))
        && !reposync_core::lfs::is_lfs_pointer(bytes)
        && policy.evaluate(path, bytes.len() as u64) == FilePolicyDecision::Allow
}

impl Reconciler<'_> {
    pub(super) async fn inspect(&self, op: &GitPushOperation) -> Result<Option<Plan>> {
        let mut base = resolve_personal_checkpoint(self.db, self.git.repo_path())?
            .context("missing handled Git SHA")?;
        let tip = self.branch_tip()?;
        if tip == base || tip == op.intended_local_git_sha {
            return Ok(None);
        }
        let branch = &op.pre_push_git_branch;
        // Reuse the full history preflight, including prior-observation rewrite,
        // ignored-path and dirty-index checks. Only our exact refused local child
        // is permitted to be off the handled-to-remote path.
        match inspect_fetched_history(
            self.git.repo_path(),
            branch,
            Some(base.clone()),
            self.git.stored_http_auth_token().as_deref(),
        ) {
            Err(r)
                if r.reason == "unpublished_local_history"
                    && r.l.as_deref() == Some(&op.intended_local_git_sha)
                    && r.r.as_deref() == Some(&tip) => {}
            _ => {
                bail!("refused push does not prove a clean checkout and forward Git branch advance")
            }
        }
        let repo = self.git.repo();
        let local = repo.head()?.peel_to_commit()?;
        let parent = local.parent(0)?;
        if parent.id().to_string() != base
            && parent.parent_count() == 1
            && self.db.is_confirmed_personal_push(
                branch,
                &parent.id().to_string(),
                &parent.tree_id().to_string(),
                &parent.parent_id(0)?.to_string(),
            )?
            && repo.graph_descendant_of(parent.id(), base.parse()?)?
            && repo.graph_descendant_of(tip.parse()?, parent.id())?
        {
            base = parent.id().to_string();
        }
        ensure!(
            repo.head()?.name() == Some(&format!("refs/heads/{branch}"))
                && local.parent_count() == 1
                && local.tree_id().to_string() == op.intended_local_git_tree
                && op.intended_local_git_parent.as_deref()
                    == Some(&local.parent_id(0)?.to_string())
                && (local.parent_id(0)?.to_string() == base
                    || local.parent_id(0)?.to_string() == tip),
            "refused local commit does not match its recorded push and checkpoint"
        );
        let info = self.svn.info().await?;
        let watermark: i64 = self
            .db
            .get_watermark("svn_rev")?
            .context("missing SVN watermark")?
            .parse()?;
        ensure!(
            watermark < op.source_svn_rev && info.latest_rev >= op.source_svn_rev,
            "SVN checkpoint changed"
        );
        let identity = svn_path_identity(&info.root_url, &info.url)?;
        let policy = FilePolicy::from(&self.config.options);
        let mut plan = Plan {
            operation: op.id.clone(),
            branch: branch.clone(),
            origin_fingerprint: self.origin_fingerprint()?,
            base,
            tip,
            youngest: info.latest_rev,
            uuid: info.uuid,
            url: info.url,
            revisions: Vec::new(),
            git_paths: Paths::new(),
            svn_files: Paths::new(),
            landed: Vec::new(),
            overlaps: BTreeSet::new(),
            unsupported: BTreeSet::new(),
            decision: None,
            conflicts: Paths::new(),
        };
        inspect_git(repo, &policy, &mut plan)?;
        let mut svn_paths = BTreeSet::new();
        let entries = self
            .svn
            .strict_log_range(op.source_svn_rev, plan.youngest)
            .await?;
        for entry in entries {
            ensure!(
                !self.db.is_personal_svn_rev_synced(entry.revision)?,
                "range contains previously mapped SVN revision"
            );
            let mut paths = BTreeSet::new();
            let mut blobs = Paths::new();
            let mut summary = BTreeMap::new();
            for delta in self.svn.diff(entry.revision).await? {
                let path = svn_path_identity(&plan.url, &delta.path)?.branch_path;
                summary.insert(path, delta);
            }
            for changed in &entry.changed_paths {
                let Some(path) = svn_log_path_to_branch_relative(&changed.path, &identity) else {
                    paths.insert(changed.path.clone());
                    plan.unsupported.insert(changed.path.clone());
                    continue;
                };
                paths.insert(path.clone());
                svn_paths.insert(path.clone());
                let delta = summary.remove(&path);
                if !matches!(changed.action.as_str(), "A" | "M")
                    || changed.copy_from_path.is_some()
                    || !delta.as_ref().is_some_and(|d| {
                        d.item == "file"
                            && !d.props_changed
                            && matches!(d.kind.as_str(), "added" | "modified")
                    })
                {
                    plan.unsupported.insert(path.clone());
                }
                if delta
                    .as_ref()
                    .is_some_and(|d| d.item == "file" && d.kind != "deleted")
                    && validate_relative_path(&path).is_ok()
                {
                    let props = self
                        .svn
                        .file_properties_at_rev(&path, entry.revision)
                        .await?;
                    if props.contains("<property") {
                        plan.unsupported.insert(path.clone());
                    }
                    let dir = tempfile::tempdir()?;
                    let target = dir.path().join("file");
                    if self
                        .svn
                        .export(&path, entry.revision, &target)
                        .await
                        .is_err()
                        || !std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_file())
                    {
                        plan.unsupported.insert(path);
                        continue;
                    }
                    let bytes = std::fs::read(target)?;
                    if !regular(&policy, &path, &bytes) {
                        plan.unsupported.insert(path.clone());
                    }
                    blobs.insert(path, repo.blob(&bytes)?.to_string());
                }
            }
            paths.extend(summary.keys().cloned());
            plan.unsupported.extend(summary.into_keys());
            plan.revisions.push(Revision {
                number: entry.revision,
                paths,
                author: entry.author.clone(),
                message: entry.message.clone(),
                git_message: crate::commit_format::CommitFormatter::new(&self.config.commit_format)
                    .format_svn_to_git(&entry.message, entry.revision, &entry.author, &entry.date),
                blobs,
            });
        }
        ensure!(
            plan.revisions
                .first()
                .is_some_and(|rev| rev.number == op.source_svn_rev),
            "refused SVN revision missing from pinned history"
        );
        for svn in &svn_paths {
            if let Some(oid) = blob_at(repo, &plan.base, svn)? {
                if !regular(&policy, svn, repo.find_blob(oid.parse()?)?.content()) {
                    plan.unsupported.insert(svn.clone());
                }
            }
            if plan.git_paths.contains_key(svn) {
                plan.overlaps.insert(svn.clone());
            }
        }
        for path in plan.git_paths.keys() {
            if validate_relative_path(path).is_err() {
                plan.unsupported.insert(path.clone());
                continue;
            }
            let svn_blob =
                if let Some(blob) = plan.revisions.iter().rev().find_map(|r| r.blobs.get(path)) {
                    Some(blob.clone())
                } else {
                    // The unpublished commit is a verified SVN export at the first
                    // pending revision. Subsequent changes to this path are above.
                    let projected = blob_at(repo, &op.intended_local_git_sha, path)?;
                    if projected != blob_at(repo, &plan.base, path)? {
                        plan.unsupported.insert(path.clone());
                    }
                    projected
                };
            if let Some(blob) = svn_blob {
                plan.svn_files.insert(path.clone(), blob);
            }
        }
        // A filename can collide with a directory or a differently cased parent.
        // Include unchanged Git entries so a new SVN file cannot create an alias.
        let mut spellings = BTreeMap::new();
        let mut files = BTreeSet::new();
        let mut paths: Vec<String> = svn_paths
            .iter()
            .chain(plan.git_paths.keys())
            .cloned()
            .collect();
        let tree = repo.find_commit(plan.tip.parse()?)?.tree()?;
        tree.walk(git2::TreeWalkMode::PreOrder, |dir, entry| {
            if let Some(name) = entry.name() {
                if entry.kind() != Some(git2::ObjectType::Tree) {
                    paths.push(format!("{dir}{name}"));
                }
            } else {
                plan.unsupported.insert("(non-UTF-8 Git path)".into());
            }
            git2::TreeWalkResult::Ok
        })?;
        for path in &paths {
            files.insert(path.to_lowercase());
        }
        for path in paths {
            let mut prefix = String::new();
            for part in path.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                let folded = prefix.to_lowercase();
                if let Some(other) = spellings.insert(folded.clone(), prefix.clone()) {
                    if other != prefix {
                        plan.unsupported.extend([other, prefix.clone()]);
                    }
                }
                if prefix != path && files.contains(&folded) {
                    plan.unsupported.insert(path.clone());
                }
            }
        }
        for path in plan.overlaps.union(&plan.unsupported) {
            plan.conflicts
                .insert(path.clone(), uuid::Uuid::new_v4().to_string());
        }
        Ok(Some(plan))
    }

    pub(super) fn record_hold(&self, plan: &Plan) -> Result<()> {
        let mut conflicts = Vec::new();
        for path in plan.overlaps.union(&plan.unsupported) {
            let rev = plan
                .revisions
                .iter()
                .rev()
                .find(|r| r.paths.contains(path))
                .unwrap_or(&plan.revisions[0]);
            let git_sha = plan.git_paths.get(path).unwrap_or(&plan.tip);
            let text = |oid: Option<&String>| -> Result<Option<String>> {
                let Some(oid) = oid else { return Ok(None) };
                let blob = self.git.repo().find_blob(oid.parse()?)?;
                let bytes = blob.content();
                Ok(
                    (bytes.len() <= reposync_core::sync_engine::CONFLICT_EVIDENCE_MAX_BYTES
                        && !bytes.contains(&0))
                    .then(|| std::str::from_utf8(bytes).ok().map(str::to_owned))
                    .flatten(),
                )
            };
            let git_blob = blob_at(self.git.repo(), &plan.tip, path)?;
            conflicts.push((
                path,
                rev.number,
                git_sha,
                text(if rev.paths.contains(path) {
                    rev.blobs.get(path)
                } else {
                    plan.svn_files.get(path)
                })?,
                text(git_blob.as_ref())?,
            ));
        }
        let raw = serde_json::to_string(plan)?;
        self.db.transaction(|tx| {
            reposync_core::writer_fence::require_current(tx)?;
            tx.execute("INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,CURRENT_TIMESTAMP)", [ACTIVE, &raw])?;
            for (path, rev, sha, svn, git) in &conflicts {
                tx.execute("INSERT INTO conflicts(id,repo_id,file_path,conflict_type,svn_content,git_content,svn_rev,git_sha,status,created_at)
                    VALUES(?1,?2,?3,'personal_reconcile',?4,?5,?6,?7,'detected',CURRENT_TIMESTAMP)",
                    (&plan.conflicts[*path], SCOPE, path, svn, git, rev, sha))?;
            }
            Ok(())
        })?;
        Ok(())
    }
}

fn inspect_git(repo: &Repository, policy: &FilePolicy, plan: &mut Plan) -> Result<()> {
    let base = plan.base.parse()?;
    let tip = plan.tip.parse()?;
    let mut cursor = repo.find_commit(tip)?;
    while cursor.id() != base {
        plan.landed.push(cursor.id().to_string());
        cursor = cursor
            .parent(0)
            .context("checkpoint is outside the first-parent chain")?;
    }
    let mut walk = repo.revwalk()?;
    walk.set_sorting(Sort::TOPOLOGICAL)?;
    walk.push(tip)?;
    walk.hide(base)?;
    for oid in walk {
        let commit = repo.find_commit(oid?)?;
        let parent = commit
            .parent(0)
            .context("unrelated history in Git interval")?
            .tree()?;
        let tree = commit.tree()?;
        let mut diff = repo.diff_tree_to_tree(Some(&parent), Some(&tree), None)?;
        diff.find_similar(Some(git2::DiffFindOptions::new().renames(true)))?;
        for delta in diff.deltas() {
            for file in [delta.old_file(), delta.new_file()] {
                let Some(path) = file.path().and_then(Path::to_str) else {
                    plan.unsupported.insert("(non-UTF-8 Git path)".into());
                    continue;
                };
                plan.git_paths
                    .entry(path.into())
                    .or_insert_with(|| commit.id().to_string());
                if !matches!(delta.status(), Delta::Added | Delta::Modified) {
                    plan.unsupported.insert(path.into());
                }
                if !file.id().is_zero()
                    && (file.mode() != FileMode::Blob
                        || !regular(policy, path, repo.find_blob(file.id())?.content()))
                {
                    plan.unsupported.insert(path.into());
                }
            }
        }
    }
    Ok(())
}
