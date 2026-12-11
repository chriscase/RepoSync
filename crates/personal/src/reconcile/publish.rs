use super::*;
use git2::{Index, IndexEntry, IndexTime, Oid, Signature};
use reposync_core::db::git_push_operations::RebuiltPersonalPush;
use reposync_core::svn::working_copy::ConfinedWorkingCopy;
use reposync_core::svn_commit::{hash_regular_file_tree, observed_svn_tree_at_revision};

impl Reconciler<'_> {
    pub(super) async fn check_tips(&self, plan: &Plan) -> Result<(String, i64)> {
        ensure!(
            self.origin_fingerprint()? == plan.origin_fingerprint,
            "Git target changed since preview"
        );
        let tip = self.branch_tip()?;
        ensure!(
            tip == plan.tip || plan.decision.as_ref().and_then(|d| d.commits.last()) == Some(&tip),
            "Git tip moved since preview (expected {}, observed {tip})",
            plan.tip
        );
        let info = self.svn.info().await?;
        ensure!(
            info.url == plan.url && info.uuid == plan.uuid,
            "configured SVN target changed"
        );
        if info.latest_rev != plan.youngest {
            let expected = plan.decision.as_ref().and_then(|d| d.svn_tree.as_deref());
            ensure!(
                info.latest_rev == plan.youngest + 1 && expected.is_some(),
                "SVN youngest moved since preview (expected r{}, observed r{})",
                plan.youngest,
                info.latest_rev
            );
            let log = self
                .svn
                .strict_log_range(info.latest_rev, info.latest_rev)
                .await?;
            ensure!(
                log.len() == 1
                    && log[0].author == self.config.svn.username
                    && log[0].message == svn_message(plan)
                    && Some(
                        observed_svn_tree_at_revision(self.svn, info.latest_rev)
                            .await?
                            .as_str()
                    ) == expected,
                "SVN youngest moved since preview without the journaled reconciliation result"
            );
        }
        Ok((tip, info.latest_rev))
    }

    pub(super) async fn run(&self, plan: &mut Plan, choice: Option<Choice<String>>) -> Result<()> {
        self.check_tips(plan).await?;
        if let Some(intent) = &plan.decision {
            ensure!(
                intent.choice == choice,
                "another decision is already journaled"
            );
        } else {
            let decision = self.prepare(plan, choice).await?;
            plan.decision = Some(decision);
            self.db.set_state(ACTIVE, &serde_json::to_string(plan)?)?;
        }
        let intent = plan
            .decision
            .as_ref()
            .context("missing reconciliation decision")?;
        let result = intent.commits.last().context("empty commit interval")?;
        let steps = self.verified_pushes(plan, intent)?;
        self.check_checkout(plan, result)?;
        // For a manual edit preserve the chosen bytes in SVN first. For either
        // repository-side choice publish Git first. Both orders use the same
        // pinned intent and verification on restart.
        let svn_first = matches!(intent.choice, Some(Choice::Content(_)));
        if svn_first {
            self.publish_svn(plan, intent).await?;
        }
        let (tip, _) = self.check_tips(plan).await?;
        if tip != *result {
            self.require_writer(plan)?;
            self.git
                .push("origin", &format!("{result}:refs/heads/{}", plan.branch))?;
            #[cfg(debug_assertions)]
            if self.fault == Some(Fault::AfterGit) {
                anyhow::bail!("injected stop after Git push");
            }
        }
        ensure!(
            self.branch_tip()? == *result,
            "Git did not publish the pinned result"
        );
        if !svn_first {
            self.publish_svn(plan, intent).await?;
        }
        let (tip, youngest) = self.check_tips(plan).await?;
        ensure!(
            tip == *result && (intent.svn_tree.is_some() == (youngest > plan.youngest)),
            "incomplete publication"
        );
        self.install_checkout(plan, result)?;
        self.finish(plan, intent, youngest, &steps)
    }

    fn require_writer(&self, plan: &Plan) -> Result<()> {
        ensure!(self.operation()?.id == plan.operation, "push hold changed");
        let conn = self.db.conn();
        reposync_core::writer_fence::require_current(&conn)?;
        reposync_core::db::pair_refresh_operations::require_no_pair_refresh_hold_for_writer(
            &conn, SCOPE,
        )?;
        Ok(())
    }

    async fn prepare(&self, plan: &Plan, choice: Option<Choice<String>>) -> Result<Decision> {
        let prs = if choice.is_some() {
            self.verify_merged_prs(plan).await?
        } else {
            Vec::new()
        };
        let repo = self.git.repo();
        let mut parent = repo.find_commit(plan.tip.parse()?)?;
        let refused = self.operation()?;
        let timestamp = repo
            .find_commit(refused.intended_local_git_sha.parse()?)?
            .time();
        let author = Signature::new(
            &self.config.developer.name,
            &self.config.developer.email,
            &timestamp,
        )?;
        let mut commits = Vec::new();
        for rev in &plan.revisions {
            let mut index = Index::new()?;
            index.read_tree(&parent.tree()?)?;
            for (path, blob) in &rev.blobs {
                let mut oid = blob.parse()?;
                if plan.overlaps.contains(path) {
                    match &choice {
                        Some(Choice::Git) => continue,
                        Some(Choice::Content(blob)) => oid = blob.parse()?,
                        Some(Choice::Svn) => {}
                        None => anyhow::bail!(HELD),
                    }
                }
                index.add(&index_entry(path, oid))?;
            }
            let tree = repo.find_tree(index.write_tree_to(repo)?)?;
            let oid = repo.commit(None, &author, &author, &rev.git_message, &tree, &[&parent])?;
            parent = repo.find_commit(oid)?;
            commits.push(oid.to_string());
        }
        // Keep all proposed objects reachable across GC and daemon restarts.
        let pin = format!("refs/reposync/reconcile/{}/{}", plan.operation, parent.id());
        if let Err(err) = repo.reference(&pin, parent.id(), false, "pin reconciliation intent") {
            ensure!(
                err.code() == git2::ErrorCode::Exists && repo.refname_to_id(&pin)? == parent.id(),
                "reconciliation object pin changed: {err}"
            );
        }
        let mut intent = Decision {
            choice,
            commits,
            svn_writes: Paths::new(),
            svn_tree: None,
            prs,
        };
        if intent.choice.is_some() {
            let wc = tempfile::tempdir()?;
            self.svn
                .checkout_full_pinned_without_externals(wc.path(), plan.youngest)
                .await?;
            self.svn.require_supported_working_copy(wc.path()).await?;
            let confined = ConfinedWorkingCopy::open(wc.path())?;
            for path in plan.git_paths.keys() {
                let result = parent.tree()?.get_path(Path::new(path))?.id();
                let exists = confined.inspect_file(path)?;
                let svn_blob = if exists {
                    Some(
                        repo.blob(&std::fs::read(wc.path().join(path))?)?
                            .to_string(),
                    )
                } else {
                    None
                };
                ensure!(
                    svn_blob.as_ref() == plan.svn_files.get(path),
                    "SVN contents for {path} differ from the held projection"
                );
                if svn_blob.as_deref() == Some(&result.to_string()) {
                    continue;
                }
                intent.svn_writes.insert(path.clone(), result.to_string());
            }
            if !intent.svn_writes.is_empty() {
                self.stage_svn(wc.path(), &intent.svn_writes).await?;
                intent.svn_tree = Some(hash_regular_file_tree(wc.path())?);
            }
        }
        Ok(intent)
    }

    /// An explicit overlap decision incorporates the Git interval into one
    /// SVN result. Preserve Personal's merged-PR-only admission for that write.
    async fn verify_merged_prs(&self, plan: &Plan) -> Result<Vec<ReconciledPr>> {
        use reposync_core::git::github::GitHubClient;
        let config = &self.config.github;
        let client = GitHubClient::new(
            &config.api_url,
            config.token.as_deref().unwrap_or(""),
            Default::default(),
        );
        let scan = client
            .scan_merged_pull_requests(&config.repo, &plan.branch, None)
            .await?;
        let mut owed: BTreeSet<_> = plan.landed.iter().map(String::as_str).collect();
        let mut prs = Vec::new();
        for pr in scan.prs {
            let Some(sha) = pr.merge_commit_sha.as_deref() else {
                continue;
            };
            if !owed.remove(sha) {
                continue;
            }
            prs.push(ReconciledPr {
                number: pr.number,
                title: pr.title,
                branch: pr.head.ref_name,
                merge_sha: sha.into(),
            });
            // A rebase PR can account for several first-parent steps. Squash
            // and merge PRs account for just their published merge commit.
            let repo = self.git.repo();
            let mut cursor = repo.find_commit(sha.parse()?)?;
            if cursor.parent_count() != 1 || owed.is_empty() {
                continue;
            }
            let members = client.get_pr_commits(&config.repo, pr.number).await?;
            if members.last().is_some_and(|m| m.sha == sha) {
                for member in members.iter().rev() {
                    ensure!(
                        cursor.parent_count() == 1 && cursor.id().to_string() == member.sha,
                        "PR #{} is not a contiguous landed rebase",
                        pr.number
                    );
                    owed.remove(member.sha.as_str());
                    cursor = cursor.parent(0)?;
                }
            }
        }
        ensure!(
            owed.is_empty(),
            "merged PR discovery does not account for all pending Git commits: {owed:?}"
        );
        Ok(prs)
    }

    async fn stage_svn(&self, wc: &Path, writes: &Paths) -> Result<()> {
        let confined = ConfinedWorkingCopy::open(wc)?;
        for (path, oid) in writes {
            let exists = confined.inspect_file(path)?;
            confined.write_file(path, self.git.repo().find_blob(oid.parse()?)?.content())?;
            if !exists {
                self.svn.add(wc, &[path]).await?;
            }
        }
        Ok(())
    }

    async fn publish_svn(&self, plan: &Plan, intent: &Decision) -> Result<()> {
        let Some(tree) = &intent.svn_tree else {
            return Ok(());
        };
        let (_, youngest) = self.check_tips(plan).await?;
        if youngest != plan.youngest {
            return Ok(());
        } // Exact post-write receipt verified.
        let wc = tempfile::tempdir()?;
        self.svn
            .checkout_full_pinned_without_externals(wc.path(), youngest)
            .await?;
        self.svn.require_supported_working_copy(wc.path()).await?;
        self.stage_svn(wc.path(), &intent.svn_writes).await?;
        ensure!(
            hash_regular_file_tree(wc.path())? == *tree,
            "prepared SVN tree differs from journaled decision"
        );
        ensure!(
            self.check_tips(plan).await?.1 == youngest,
            "SVN changed during preparation"
        );
        self.require_writer(plan)?;
        let rev = self
            .svn
            .commit(wc.path(), &svn_message(plan), &self.config.svn.username)
            .await?;
        #[cfg(debug_assertions)]
        if self.fault == Some(Fault::AfterSvn) {
            anyhow::bail!("injected stop after SVN commit");
        }
        ensure!(
            rev == youngest + 1,
            "unexpected SVN revision after commit; pair held"
        );
        self.check_tips(plan).await?;
        Ok(())
    }

    fn check_checkout(&self, plan: &Plan, result: &str) -> Result<()> {
        let op = self.operation()?;
        let head = self.git.repo().head()?;
        let archive = format!("reposync/refused-{}", op.id);
        let status = reposync_core::git::subprocess_auth::git_cli_output(
            self.git.repo_path(),
            &[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=all",
            ],
            None,
        )?;
        ensure!(
            status.status.success() && status.stdout.is_empty(),
            "bridge checkout has local changes"
        );
        let on_result =
            head.target() == Some(result.parse()?) && head.shorthand() == Some(&plan.branch);
        ensure!(
            on_result
                || (head.target() == Some(op.intended_local_git_sha.parse()?)
                    && (head.shorthand() == Some(&plan.branch)
                        || head.shorthand() == Some(&archive))),
            "bridge checkout moved since refusal"
        );
        Ok(())
    }

    fn install_checkout(&self, plan: &Plan, result: &str) -> Result<()> {
        self.check_checkout(plan, result)?;
        let head = self.git.repo().head()?;
        if head.target() == Some(result.parse()?) {
            return Ok(());
        }
        if head.shorthand() == Some(&plan.branch) {
            let archive = format!("reposync/refused-{}", plan.operation);
            self.git_command(&["branch", "-m", &plan.branch, &archive])?;
        }
        self.git_command(&[
            "switch",
            "--no-overwrite-ignore",
            "-c",
            &plan.branch,
            result,
        ])
    }

    fn verified_pushes<'p>(
        &self,
        plan: &'p Plan,
        decision: &'p Decision,
    ) -> Result<Vec<RebuiltPersonalPush<'p>>> {
        let repo = self.git.repo();
        ensure!(
            plan.revisions.len() == decision.commits.len(),
            "incomplete journaled SVN revision chain"
        );
        let mut expected_parent = &plan.tip;
        let mut steps = Vec::new();
        for (rev, sha) in plan.revisions.iter().zip(&decision.commits) {
            let commit = repo.find_commit(sha.parse()?)?;
            let parent = commit.parent(0)?;
            ensure!(
                commit.parent_count() == 1 && parent.id().to_string() == *expected_parent,
                "journaled result does not fast-forward the previewed tip"
            );
            steps.push(RebuiltPersonalPush {
                revision: rev.number,
                author: &rev.author,
                message: &rev.message,
                sha,
                tree: commit.tree_id().to_string(),
                parent: expected_parent.clone(),
                parent_tree: parent.tree_id().to_string(),
            });
            expected_parent = sha;
        }
        Ok(steps)
    }

    fn finish(
        &self,
        plan: &Plan,
        decision: &Decision,
        youngest: i64,
        steps: &[RebuiltPersonalPush<'_>],
    ) -> Result<()> {
        let awaiting = serde_json::to_string(&plan.landed)?;
        let receipt = serde_json::to_string(plan)?;
        self.db.transaction(|tx| {
            if decision.choice.is_some() {
                // Older Personal workers and pr-log read the ordinary PR receipt.
                // Write it atomically with the publication and conflict receipts.
                let svn_rev = if youngest > plan.youngest { youngest } else { 0 };
                for pr in &decision.prs {
                    let updated = tx.execute(
                        "UPDATE pr_sync_log SET status='completed', error_message=NULL,
                         svn_rev_start=COALESCE(svn_rev_start, ?1),
                         svn_rev_end=MAX(COALESCE(svn_rev_end, ?1), ?1),
                         completed_at=CURRENT_TIMESTAMP
                         WHERE pr_number=?2 AND merge_sha=?3 AND status='pending'",
                        (svn_rev, pr.number, &pr.merge_sha),
                    )?;
                    if updated == 0 {
                        tx.execute(
                            "INSERT INTO pr_sync_log(pr_number,pr_title,pr_branch,merge_sha,
                             svn_rev_start,svn_rev_end,status,detected_at,completed_at)
                             SELECT ?1,?2,?3,?4,?5,?5,'completed',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP
                             WHERE NOT EXISTS(SELECT 1 FROM pr_sync_log
                                              WHERE merge_sha=?4 AND status='completed')",
                            (pr.number, &pr.title, &pr.branch, &pr.merge_sha, svn_rev),
                        )?;
                    }
                }
                for sha in &plan.landed {
                    tx.execute("INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,CURRENT_TIMESTAMP)",
                        [format!("personal_reconcile_v1:landed:{sha}"),plan.operation.clone()])?;
                    tx.execute("INSERT INTO commit_map(repo_id,svn_rev,git_sha,direction,synced_at,svn_author,git_author) VALUES(?1,?2,?3,'git_to_svn',CURRENT_TIMESTAMP,?4,?5)",
                        (SCOPE, youngest, sha, &self.config.svn.username, &self.config.developer.name))?;
                }
                if youngest > plan.youngest {
                    tx.execute("INSERT INTO sync_records(id,repo_id,svn_rev,git_sha,direction,author,message,timestamp,synced_at,status)
                        VALUES(?1,?2,?3,?4,'git_to_svn',?5,?6,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'applied')",
                        (&plan.operation,SCOPE,youngest,&plan.tip,&self.config.svn.username,svn_message(plan)))?;
                }
            } else {
                tx.execute("INSERT OR REPLACE INTO kv_state(key,value,updated_at) VALUES(?1,?2,CURRENT_TIMESTAMP)", [AWAITING_PR,&awaiting])?;
            }
            Database::confirm_personal_rebuilt_pushes(tx, &plan.operation, steps, &self.config.developer.name)?;
            tx.execute("UPDATE watermarks SET value=?1,updated_at=CURRENT_TIMESTAMP WHERE source='svn_rev'", [youngest.to_string()])?;
            for path in &plan.overlaps {
                tx.execute("UPDATE conflicts SET status='resolved',resolution=?1,resolved_by='personal reconcile',resolved_at=CURRENT_TIMESTAMP WHERE repo_id=?2 AND id=?3",
                    (match decision.choice { Some(Choice::Svn) => "accept_svn", Some(Choice::Git) => "accept_git", _ => "custom" },SCOPE,&plan.conflicts[path]))?;
            }
            tx.execute("INSERT INTO kv_state(key,value,updated_at) VALUES(?1,?2,CURRENT_TIMESTAMP)", [&format!("personal_reconcile_v1:receipt:{}",plan.operation), &receipt])?;
            tx.execute("DELETE FROM kv_state WHERE key=?1", [ACTIVE])?;
            Ok(())
        })?;
        Ok(())
    }
}

fn svn_message(plan: &Plan) -> String {
    format!(
        "[reposync] Personal reconciliation of {} and SVN r{}\n\nRepoSync-Operation: {}",
        plan.tip, plan.youngest, plan.operation
    )
}

fn index_entry(path: &str, id: Oid) -> IndexEntry {
    IndexEntry {
        ctime: IndexTime::new(0, 0),
        mtime: IndexTime::new(0, 0),
        dev: 0,
        ino: 0,
        mode: 0o100644,
        uid: 0,
        gid: 0,
        file_size: 0,
        id,
        flags: 0,
        flags_extended: 0,
        path: path.as_bytes().to_vec(),
    }
}
