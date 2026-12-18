use super::*;
use reposync_core::git::resolve_git_http_auth_token_for_workdir;

/// The operator and daemon share publication code, but only the operator may
/// open storage or ask to apply a new conflict decision.
pub async fn run_offline(config: &PersonalConfig, choice: Option<Choice>) -> Result<String> {
    let dir = &config.personal.data_dir;
    let path = dir.join("personal.db");
    anyhow::ensure!(
        path.is_file(),
        "no Personal database or reconciliation hold"
    );
    let preview = choice.is_none();
    let _lock =
        if preview {
            Some(reposync_core::data_dir::lock_for_inspection(dir).context(
                "cannot preview while the Personal daemon or another writer holds the lock",
            )?)
        } else {
            None
        };
    let db = if preview {
        Database::open_existing_read_only(path)?
    } else {
        Database::open_personal_writer(dir).context(
            "cannot reconcile while the Personal daemon or another writer holds the lock",
        )?
    };
    anyhow::ensure!(
        held(&db)?,
        "hold is not a Personal simultaneous-change reconciliation"
    );
    let work = dir.join("git-repo");
    let git = GitClient::open_existing_for_pair_refresh_recovery(&work)?;
    if let Some(token) =
        resolve_git_http_auth_token_for_workdir(&db, SCOPE, config.github.token.as_deref(), &work)
    {
        git.set_in_memory_http_auth(&token);
    }
    let svn = SvnClient::new(
        &config.svn.url,
        &config.svn.username,
        config.svn.password.as_deref().unwrap_or(""),
    );
    let reconciler = Reconciler::new(&db, config, &svn, &git);
    match choice {
        Some(choice) => {
            reconciler.apply(choice).await?;
            Ok("Personal reconciliation completed.".into())
        }
        None => reconciler.preview().await,
    }
}
