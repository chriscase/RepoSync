//! Git remote credential application from managed credential-chain state.

use std::path::Path;

use tracing::{debug, warn};

use crate::db::queries::CredentialChainState;
use crate::db::Database;
use crate::errors::GitError;

use super::startup_handoff;
use super::GitClient;

/// Resolve fresh-clone credentials before attempting Git I/O or init fallback.
///
/// Unlike a chain miss (which may clone anonymously), explicit revocation must
/// stop startup. Returning `None` would permit a public clone and later push
/// through ambient credentials. A fresh clone never inherits a startup handoff.
pub fn resolve_git_http_auth_token_for_clone(
    db: &Database,
    scope_id: &str,
    config_token: Option<&str>,
) -> Result<Option<String>, GitError> {
    let state = db.resolve_credential_chain_state(scope_id, "secret_git_token");
    if state.explicitly_revoked {
        return Err(GitError::CredentialsRevoked);
    }
    Ok(state.value.filter(|value| !value.is_empty()).or_else(|| {
        config_token
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }))
}

/// Resolve HTTP(S) git token: scoped chain first, then optional config token.
pub fn resolve_git_http_auth_token(
    db: &Database,
    scope_id: &str,
    config_token: Option<&str>,
) -> Option<String> {
    let state = db.resolve_credential_chain_state(scope_id, "secret_git_token");
    if state.explicitly_revoked {
        return None;
    }
    if let Some(tok) = state.value.filter(|value| !value.is_empty()) {
        return Some(tok);
    }
    config_token
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Like [`resolve_git_http_auth_token`] plus same-process startup `clone_repo` handoff.
pub fn resolve_git_http_auth_token_for_workdir(
    db: &Database,
    scope_id: &str,
    config_token: Option<&str>,
    workdir: &Path,
) -> Option<String> {
    let chain_state = db.resolve_credential_chain_state(scope_id, "secret_git_token");
    if chain_state.explicitly_revoked {
        startup_handoff::forget_startup_http_auth(workdir);
        return None;
    }
    resolve_git_http_auth_token(db, scope_id, config_token)
        .or_else(|| startup_handoff::peek_startup_http_auth(workdir))
}

/// Apply the current chain/config/handoff resolution to a clean-path [`GitClient`].
pub fn sync_git_http_auth_from_resolution(
    git: &GitClient,
    workdir: &Path,
    db: &Database,
    scope_id: &str,
    config_token: Option<&str>,
) -> Result<(), GitError> {
    let has_origin = git.repo().find_remote("origin").is_ok();
    let chain_state = db.resolve_credential_chain_state(scope_id, "secret_git_token");
    if chain_state.explicitly_revoked {
        startup_handoff::forget_startup_http_auth(workdir);
        if has_origin {
            git.clear_http_auth_memory("origin")?;
        } else {
            git.clear_in_memory_http_auth("origin")?;
        }
        return Ok(());
    }
    let token = resolve_git_http_auth_token_for_workdir(db, scope_id, config_token, workdir);
    if let Some(tok) = token.as_deref() {
        if has_origin {
            git.ensure_remote_credentials("origin", Some(tok))?;
        } else {
            git.set_in_memory_http_auth(tok);
            startup_handoff::remember_startup_http_auth(workdir, tok);
        }
    } else if has_origin {
        git.clear_http_auth_memory("origin")?;
    } else {
        git.clear_in_memory_http_auth("origin")?;
    }
    Ok(())
}

/// Team late-pair replay: hold the pair's resolved Git token, or none.
///
/// Unlike [`sync_git_http_auth_from_resolution`] (the Personal-mode path),
/// nothing stands in for a token the credential chain did not return. After
/// a read failure, a definite miss or a revocation the client holds no
/// token, and the one this process remembered for the checkout is not used:
/// a store that cannot be read says nothing about whether that token is
/// still valid, and a miss says the pair has none. The replay then runs
/// without a credential and a private remote refuses it.
pub fn sync_team_git_http_auth_fail_closed(
    git: &GitClient,
    db: &Database,
    scope_id: &str,
) -> Result<(), GitError> {
    let state = db.resolve_credential_chain_state(scope_id, "secret_git_token");
    apply_team_git_http_auth_fail_closed(git, &state)
}

fn apply_team_git_http_auth_fail_closed(
    git: &GitClient,
    state: &CredentialChainState,
) -> Result<(), GitError> {
    let has_origin = git.repo().find_remote("origin").is_ok();
    let token = state
        .value
        .as_deref()
        .filter(|value| !value.is_empty())
        .filter(|_| !state.explicitly_revoked && !state.is_read_failure());
    match token {
        Some(tok) if has_origin => git.ensure_remote_credentials("origin", Some(tok)),
        Some(tok) => {
            git.set_in_memory_http_auth(tok);
            Ok(())
        }
        None if state.explicitly_revoked && has_origin => git.clear_http_auth_memory("origin"),
        None => {
            if state.is_read_failure() {
                warn!("git credential chain read failed; late-pair replay holds no Git token");
            }
            git.clear_in_memory_http_auth("origin")
        }
    }
}

/// Apply a resolved credential-chain state to an HTTP(S) remote.
///
/// - **Resolved** — store the token for CLI/callback auth; remote URL stays clean.
/// - **Explicitly revoked** — strip userinfo from the remote URL.
/// - **Read failure** — leave the remote and this client's token as they
///   are. A client that held no token gets none: nothing is restored from an
///   earlier resolution, because the store could not say whether that token
///   is still valid.
/// - **Not found** — leave the remote unchanged and hold no token.
pub fn apply_git_credential_chain_state(
    git: &GitClient,
    remote_name: &str,
    state: &CredentialChainState,
) -> Result<(), GitError> {
    if state.explicitly_revoked {
        git.clear_remote_credentials(remote_name)
    } else if let Some(tok) = state.value.as_deref() {
        git.ensure_remote_credentials(remote_name, Some(tok))
    } else if state.is_read_failure() {
        debug!("git credential chain read failed; preserving remote credentials");
        Ok(())
    } else {
        git.clear_in_memory_http_auth(remote_name)
    }
}

/// Scheduler/daemon sync reload: the token stays in process memory.
///
/// A resolved token is handed to the Git CLI through the subprocess
/// environment, and `remote.origin.url` is kept, or made, free of userinfo. A
/// workdir an older daemon left with a token in its origin URL is healed here
/// the next time a token resolves for it.
///
/// The scheduler opens a new [`GitClient`] for every cycle, and a new client
/// holds no token, so what a cycle can use is decided here:
///
/// - **Read failure** (the credential store could not be read): the remote
///   and the client are left as they are, and nothing is restored from an
///   earlier resolution. A new client therefore holds no token. The sync
///   cycle does not go on to Git transport: `SyncEngine::reload_credentials`
///   refuses it ("credential chain read failed; refusing transport with
///   untrusted secrets") and the next cycle reads the store again. Callers
///   outside the engine run without a credential, so a private remote
///   refuses them.
/// - **Not found**: the remote is left as it is, so a missed lookup cannot
///   strip the token from a legacy workdir's origin URL, but no token is held
///   and the token this process remembered for the checkout is forgotten. A
///   healed workdir has no credential for that cycle.
/// - **Revoked**: the token, the remembered token and any URL userinfo are
///   dropped.
pub fn apply_git_credential_chain_state_for_sync(
    git: &GitClient,
    remote_name: &str,
    state: &CredentialChainState,
) -> Result<(), GitError> {
    if state.explicitly_revoked {
        git.clear_remote_credentials(remote_name)
    } else if let Some(tok) = state.value.as_deref() {
        git.ensure_remote_credentials(remote_name, Some(tok))
    } else if state.is_read_failure() {
        debug!("git credential chain read failed; preserving remote and in-memory token");
        Ok(())
    } else {
        // Absent leaves the remote unchanged so a chain miss cannot strip
        // a legacy URL-embedded token on the scheduler path. The lookup said
        // definitely that the pair has no token, so the one this process
        // remembered for the checkout is stale and is forgotten.
        git.forget_startup_http_auth();
        Ok(())
    }
}

/// Apply only config/env git credentials to the legacy config git-repo remote.
///
/// Managed-repo credential chains must never be applied to `data_dir/git-repo`.
/// Tokens are kept out of `.git/config` (see [`GitClient::ensure_remote_credentials`]).
pub fn apply_config_remote_git_credentials(
    git: &GitClient,
    config_token: Option<&str>,
) -> Result<(), GitError> {
    if let Some(tok) = config_token.filter(|value| !value.is_empty()) {
        git.ensure_remote_credentials("origin", Some(tok))
    } else {
        git.clear_in_memory_http_auth("origin")
    }
}

/// Resolve the managed git-token chain for `repo_id` and apply it to `remote_name`.
///
/// This is the shared entry point used by the scheduler, daemon startup, and
/// import paths so a chain miss or DB error never strips URL-embedded tokens.
pub fn apply_managed_git_credentials(
    git: &GitClient,
    db: &Database,
    repo_id: &str,
    remote_name: &str,
) -> Result<(), GitError> {
    let state = db.resolve_credential_chain_state(repo_id, "secret_git_token");
    if state.is_read_failure() {
        warn!(
            repo_id,
            "git token chain read failed; preserving remote URL"
        );
    } else if state.explicitly_revoked {
        debug!(
            repo_id,
            "explicit git token revocation via credential chain"
        );
    } else if state.value.is_some() {
        debug!(repo_id, "resolved git token via credential chain");
    } else {
        warn!(
            repo_id,
            "git token not found via credential chain; preserving remote URL"
        );
    }
    apply_git_credential_chain_state_for_sync(git, remote_name, &state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use std::path::Path;
    use tempfile::TempDir;

    fn git_origin_url(repo_path: &Path) -> String {
        std::process::Command::new("git")
            .args(["config", "--get", "remote.origin.url"])
            .current_dir(repo_path)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }

    #[test]
    fn apply_chain_miss_leaves_embedded_token() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("origin.git");
        std::process::Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap();
        let bridge = tmp.path().join("bridge");
        std::process::Command::new("git")
            .args(["clone", bare.to_str().unwrap(), bridge.to_str().unwrap()])
            .status()
            .unwrap();
        let embedded = "embedded-unit-token";
        let url = format!("https://x-access-token:{embedded}@git.invalid/repo.git");
        std::process::Command::new("git")
            .args(["remote", "set-url", "origin", &url])
            .current_dir(&bridge)
            .status()
            .unwrap();

        let git = GitClient::new(&bridge).unwrap();
        apply_git_credential_chain_state(&git, "origin", &CredentialChainState::not_found())
            .unwrap();

        assert_eq!(git_origin_url(&bridge), url);
    }

    #[test]
    fn apply_read_failure_leaves_embedded_token() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("origin.git");
        std::process::Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap();
        let bridge = tmp.path().join("bridge");
        std::process::Command::new("git")
            .args(["clone", bare.to_str().unwrap(), bridge.to_str().unwrap()])
            .status()
            .unwrap();
        let embedded = "embedded-read-failure-token";
        let url = format!("https://x-access-token:{embedded}@git.invalid/repo.git");
        std::process::Command::new("git")
            .args(["remote", "set-url", "origin", &url])
            .current_dir(&bridge)
            .status()
            .unwrap();

        let git = GitClient::new(&bridge).unwrap();
        apply_git_credential_chain_state(&git, "origin", &CredentialChainState::read_failure())
            .unwrap();
        assert_eq!(git_origin_url(&bridge), url);
        apply_git_credential_chain_state_for_sync(
            &git,
            "origin",
            &CredentialChainState::read_failure(),
        )
        .unwrap();
        assert_eq!(git_origin_url(&bridge), url);
    }

    #[test]
    fn apply_explicit_revocation_strips_embedded_token() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("origin.git");
        std::process::Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap();
        let bridge = tmp.path().join("bridge");
        std::process::Command::new("git")
            .args(["clone", bare.to_str().unwrap(), bridge.to_str().unwrap()])
            .status()
            .unwrap();
        let embedded = "embedded-unit-token";
        let url = format!("https://x-access-token:{embedded}@git.invalid/repo.git");
        std::process::Command::new("git")
            .args(["remote", "set-url", "origin", &url])
            .current_dir(&bridge)
            .status()
            .unwrap();

        let git = GitClient::new(&bridge).unwrap();
        apply_git_credential_chain_state(&git, "origin", &CredentialChainState::revoked()).unwrap();

        let after = git_origin_url(&bridge);
        assert!(!after.contains("x-access-token:"));
        assert_eq!(after, "https://git.invalid/repo.git");
    }

    #[test]
    fn apply_chain_resolved_keeps_clean_remote_url() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("origin.git");
        std::process::Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap();
        let work = tmp.path().join("work");
        std::process::Command::new("git")
            .args(["clone", bare.to_str().unwrap(), work.to_str().unwrap()])
            .status()
            .unwrap();
        let clean = "https://github.com/example/widget.git";
        let secret = "ghp_chain_resolved_secret";
        let legacy = "https://x-access-token:legacy@github.com/example/widget.git";
        std::process::Command::new("git")
            .args(["remote", "set-url", "origin", legacy])
            .current_dir(&work)
            .status()
            .unwrap();

        let git = GitClient::new(&work).unwrap();
        apply_git_credential_chain_state(
            &git,
            "origin",
            &CredentialChainState::resolved(secret.to_string()),
        )
        .unwrap();
        let after = git_origin_url(&work);
        let config = std::fs::read_to_string(work.join(".git/config")).unwrap();
        assert!(!after.contains(secret));
        assert!(!after.contains("legacy"));
        assert!(!after.contains("x-access-token:"));
        assert!(!config.contains(secret));
        assert_eq!(after, clean);
    }

    /// The scheduler path once wrote the token into `remote.origin.url`. That
    /// left a secret at rest in `.git/config`, and reviewed late pairing then
    /// refused the daemon's own workdir as a credential-bearing endpoint.
    #[test]
    fn sync_apply_resolved_keeps_token_out_of_git_config_and_heals_legacy_url() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("origin.git");
        std::process::Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap();
        let work = tmp.path().join("work");
        std::process::Command::new("git")
            .args(["clone", bare.to_str().unwrap(), work.to_str().unwrap()])
            .status()
            .unwrap();
        let clean = "https://git.invalid/lab/widget.git";
        let secret = "sync-resolved-secret";
        std::process::Command::new("git")
            .args(["remote", "set-url", "origin", clean])
            .current_dir(&work)
            .status()
            .unwrap();

        let git = GitClient::new(&work).unwrap();
        let resolved = CredentialChainState::resolved(secret.to_string());
        apply_git_credential_chain_state_for_sync(&git, "origin", &resolved).unwrap();
        let config = std::fs::read_to_string(work.join(".git/config")).unwrap();
        assert_eq!(git_origin_url(&work), clean);
        assert!(!config.contains(secret), "token at rest in .git/config");
        assert!(!config.contains("x-access-token"));
        assert_eq!(git.stored_http_auth_token().as_deref(), Some(secret));

        // A workdir written by an older daemon is healed on the next reload.
        let legacy = format!("https://x-access-token:{secret}@git.invalid/lab/widget.git");
        std::process::Command::new("git")
            .args(["remote", "set-url", "origin", &legacy])
            .current_dir(&work)
            .status()
            .unwrap();
        let reopened = GitClient::new(&work).unwrap();
        apply_git_credential_chain_state_for_sync(&reopened, "origin", &resolved).unwrap();
        let config = std::fs::read_to_string(work.join(".git/config")).unwrap();
        assert_eq!(git_origin_url(&work), clean);
        assert!(!config.contains(secret), "legacy token left in .git/config");
        assert_eq!(reopened.stored_http_auth_token().as_deref(), Some(secret));
    }

    /// The scheduler opens a new client each cycle. A credential store that
    /// cannot be read says nothing about whether the token is still valid, so
    /// a new client gets no token from an earlier resolution; a definite miss
    /// also forgets the token this process remembered for the checkout.
    #[test]
    fn sync_reload_read_failure_restores_no_token_and_a_miss_forgets_the_handoff() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("origin.git");
        std::process::Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap();
        let work = tmp.path().join("work");
        std::process::Command::new("git")
            .args(["clone", bare.to_str().unwrap(), work.to_str().unwrap()])
            .status()
            .unwrap();
        let clean = "https://git.invalid/lab/widget.git";
        std::process::Command::new("git")
            .args(["remote", "set-url", "origin", clean])
            .current_dir(&work)
            .status()
            .unwrap();
        let secret = "ghp_read_failure_secret";
        let read_failure = CredentialChainState::read_failure();

        for sync_variant in [true, false] {
            let apply = |git: &GitClient, state: &CredentialChainState| {
                if sync_variant {
                    apply_git_credential_chain_state_for_sync(git, "origin", state).unwrap();
                } else {
                    apply_git_credential_chain_state(git, "origin", state).unwrap();
                }
            };
            let first = GitClient::new(&work).unwrap();
            apply(&first, &CredentialChainState::resolved(secret.to_string()));
            assert_eq!(first.stored_http_auth_token().as_deref(), Some(secret));
            assert_eq!(
                startup_handoff::peek_startup_http_auth(&work).as_deref(),
                Some(secret)
            );

            // Next cycle: a new client, and the store cannot be read. The
            // token resolved a moment ago is not handed back.
            let second = GitClient::new(&work).unwrap();
            apply(&second, &read_failure);
            assert!(second.stored_http_auth_token().is_none());
            assert_eq!(git_origin_url(&work), clean);

            // A client that already holds a token keeps it: the caller
            // decides whether to go on (the engine refuses transport).
            apply(&first, &read_failure);
            assert_eq!(first.stored_http_auth_token().as_deref(), Some(secret));

            // A lookup that definitely finds nothing forgets the handoff.
            let absent = GitClient::new(&work).unwrap();
            apply(&absent, &CredentialChainState::not_found());
            assert!(absent.stored_http_auth_token().is_none());
            assert!(startup_handoff::peek_startup_http_auth(&work).is_none());

            // So does a revocation.
            apply(&first, &CredentialChainState::resolved(secret.to_string()));
            apply(&first, &CredentialChainState::revoked());
            assert!(first.stored_http_auth_token().is_none());
            assert!(startup_handoff::peek_startup_http_auth(&work).is_none());
        }
    }

    /// The Team late-pair replay takes its token from the credential chain
    /// or holds none. The Personal-mode resolution, given the same miss,
    /// falls back to the token this process remembered for the checkout.
    #[test]
    fn team_late_pair_replay_holds_no_token_after_a_miss_or_a_read_failure() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("origin.git");
        std::process::Command::new("git")
            .args(["init", "--quiet", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap();
        let work = tmp.path().join("work");
        std::process::Command::new("git")
            .args([
                "clone",
                "--quiet",
                bare.to_str().unwrap(),
                work.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        let clean = "https://git.invalid/lab/late-pair.git";
        std::process::Command::new("git")
            .args(["remote", "set-url", "origin", clean])
            .current_dir(&work)
            .status()
            .unwrap();
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        let remembered = "ghp_remembered_for_the_checkout";

        // A definite miss: the chain has no token for the pair.
        startup_handoff::remember_startup_http_auth(&work, remembered);
        assert_eq!(
            resolve_git_http_auth_token_for_workdir(&db, "child", None, &work).as_deref(),
            Some(remembered),
            "the Personal-mode resolution falls back to the remembered token"
        );
        let git = GitClient::new(&work).unwrap();
        sync_team_git_http_auth_fail_closed(&git, &db, "child").unwrap();
        assert!(git.stored_http_auth_token().is_none());
        assert!(git.stored_http_auth().is_none());
        assert!(startup_handoff::peek_startup_http_auth(&work).is_none());

        // A read failure, with a token remembered and one already held.
        startup_handoff::remember_startup_http_auth(&work, remembered);
        let git = GitClient::new(&work).unwrap();
        git.set_in_memory_http_auth("ghp_held_before_the_read_failure");
        apply_team_git_http_auth_fail_closed(&git, &CredentialChainState::read_failure()).unwrap();
        assert!(git.stored_http_auth_token().is_none());
        assert!(git.stored_http_auth().is_none());
        assert_eq!(git_origin_url(&work), clean);

        // A resolved token is held, and a revocation drops it.
        db.set_state("secret_git_token_child", "ghp_chain_token")
            .unwrap();
        let git = GitClient::new(&work).unwrap();
        sync_team_git_http_auth_fail_closed(&git, &db, "child").unwrap();
        assert_eq!(
            git.stored_http_auth_token().as_deref(),
            Some("ghp_chain_token")
        );
        assert_eq!(git_origin_url(&work), clean);
        db.set_state("secret_git_token_child", "").unwrap();
        sync_team_git_http_auth_fail_closed(&git, &db, "child").unwrap();
        assert!(git.stored_http_auth_token().is_none());
        assert!(startup_handoff::peek_startup_http_auth(&work).is_none());
    }

    #[test]
    fn resolve_prefers_chain_over_config_token() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.set_state("secret_git_token_scope", "chain-token")
            .unwrap();
        let resolved = resolve_git_http_auth_token(&db, "scope", Some("config-token"));
        assert_eq!(resolved.as_deref(), Some("chain-token"));
    }

    #[test]
    fn resolve_chain_rotation_changes_token() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.set_state("secret_git_token_scope", "token-a").unwrap();
        assert_eq!(
            resolve_git_http_auth_token(&db, "scope", None).as_deref(),
            Some("token-a")
        );
        db.set_state("secret_git_token_scope", "token-b").unwrap();
        assert_eq!(
            resolve_git_http_auth_token(&db, "scope", None).as_deref(),
            Some("token-b")
        );
    }

    #[test]
    fn resolve_revoked_chain_ignores_config_fallback() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.set_state("secret_git_token_scope", "").unwrap();
        assert!(resolve_git_http_auth_token(&db, "scope", Some("config-token")).is_none());
    }

    #[test]
    fn resolve_revoked_chain_clears_startup_handoff() {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        startup_handoff::remember_startup_http_auth(&work, "handoff-token");
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.set_state("secret_git_token_scope", "").unwrap();
        assert!(
            resolve_git_http_auth_token_for_workdir(&db, "scope", Some("config-token"), &work)
                .is_none()
        );
        assert!(startup_handoff::peek_startup_http_auth(&work).is_none());
    }

    #[test]
    fn resolve_revoked_chain_beats_clone_handoff_and_config_token() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        // Same-process handoff recorded by HTTPS `clone_repo` with a config token.
        startup_handoff::remember_startup_http_auth(&dest, "clone-token");
        assert_eq!(
            startup_handoff::peek_startup_http_auth(&dest).as_deref(),
            Some("clone-token")
        );
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.set_state("secret_git_token_scope", "").unwrap();
        assert!(
            resolve_git_http_auth_token_for_workdir(&db, "scope", Some("clone-token"), &dest)
                .is_none()
        );
        assert!(startup_handoff::peek_startup_http_auth(&dest).is_none());
    }

    #[test]
    fn sync_from_resolution_clears_stale_memory_when_chain_revoked() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("bare.git");
        std::process::Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap();
        let work = tmp.path().join("work");
        std::process::Command::new("git")
            .args(["clone", bare.to_str().unwrap(), work.to_str().unwrap()])
            .status()
            .unwrap();
        let git = GitClient::new(&work).unwrap();
        git.ensure_remote_credentials("origin", Some("stale-token"))
            .unwrap();
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();
        db.set_state("secret_git_token_scope", "").unwrap();
        sync_git_http_auth_from_resolution(&git, &work, &db, "scope", Some("config-token"))
            .unwrap();
        assert!(git.stored_http_auth_token().is_none());
    }

    #[test]
    fn clone_repo_leaves_clean_config_for_file_remote() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("origin.git");
        std::process::Command::new("git")
            .args(["init", "--bare", bare.to_str().unwrap()])
            .status()
            .unwrap();
        let dest = tmp.path().join("dest");
        let url = format!("file://{}", bare.display());
        GitClient::clone_repo(&url, &dest, Some("unused-token")).unwrap();
        let config = std::fs::read_to_string(dest.join(".git/config")).unwrap();
        assert!(!config.contains("unused-token"));
        assert!(!config.contains("x-access-token:"));
    }
}
