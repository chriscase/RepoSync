//! HTTP(S) Git CLI authentication without embedding tokens in argv.

use std::path::Path;
use std::process::{Command, Output};

use base64::Engine;

/// Git subcommands that contact the remote themselves.
///
/// This list no longer decides which commands are authenticated: every
/// command built by [`build_git_cli_command`] is. It is kept for callers that
/// need to know whether a command is expected to use the network at all.
pub const GIT_REMOTE_CLI_SUBCOMMANDS: &[&str] = &["clone", "ls-remote", "fetch", "push", "pull"];

/// First non-option argument to `git` (the subcommand), if any.
pub fn git_cli_subcommand<'a>(args: &'a [&'a str]) -> Option<&'a str> {
    args.iter().find(|arg| !arg.starts_with('-')).copied()
}

/// Build `git` in `workdir` with the pair's HTTP auth in the environment.
///
/// The auth is applied to every subcommand, not only the ones that name a
/// remote. A command that writes working-tree content (`reset`, `checkout`,
/// `pull`, `merge`, `stash`, `restore`, `cherry-pick`, `rebase`,
/// `apply --3way`, `git lfs ...`) runs the Git LFS smudge filter, and the
/// filter downloads any object that is not in the local LFS store from the
/// remote. The origin URL carries no credential, so without this environment
/// the download is refused and the command fails with
/// `smudge filter lfs failed`. Applying the auth here, for all subcommands,
/// means a new call site cannot leave it out. Without a token the command
/// only gets `GIT_TERMINAL_PROMPT=0`.
pub fn build_git_cli_command(workdir: &Path, args: &[&str], token: Option<&str>) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(workdir);
    apply_git_http_auth_optional(&mut cmd, token);
    cmd
}

/// Run `git` in `workdir` with HTTP auth in the environment when `token` is set.
pub fn git_cli_output(
    workdir: &Path,
    args: &[&str],
    token: Option<&str>,
) -> std::io::Result<Output> {
    build_git_cli_command(workdir, args, token).output()
}

/// Environment entries for `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_n` / `GIT_CONFIG_VALUE_n`.
pub fn git_http_auth_env(token: &str) -> Vec<(String, String)> {
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
    let header = format!("Authorization: Basic {basic}");
    vec![
        ("GIT_CONFIG_COUNT".into(), "1".into()),
        ("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()),
        ("GIT_CONFIG_VALUE_0".into(), header),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
    ]
}

/// Apply HTTP Git token auth to a `std::process::Command` (token never appears in argv).
pub fn apply_git_http_auth(cmd: &mut Command, token: &str) {
    for (key, value) in git_http_auth_env(token) {
        cmd.env(key, value);
    }
}

/// Apply auth when a token is present; otherwise disable terminal prompts only.
pub fn apply_git_http_auth_optional(cmd: &mut Command, token: Option<&str>) {
    if let Some(tok) = token.filter(|t| !t.is_empty()) {
        apply_git_http_auth(cmd, tok);
    } else {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }
}

/// Same as [`apply_git_http_auth`] for `tokio::process::Command`.
pub fn apply_git_http_auth_tokio(cmd: &mut tokio::process::Command, token: &str) {
    for (key, value) in git_http_auth_env(token) {
        cmd.env(key, value);
    }
}

/// Optional-token variant for async git subprocesses.
pub fn apply_git_http_auth_tokio_optional(cmd: &mut tokio::process::Command, token: Option<&str>) {
    if let Some(tok) = token.filter(|t| !t.is_empty()) {
        apply_git_http_auth_tokio(cmd, tok);
    } else {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }
}

/// Build `git ls-remote` against a clean remote URL (credentials via env only).
pub fn build_git_ls_remote_command(clean_url: &str, token: Option<&str>, refspec: &str) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["ls-remote", "--exit-code", clean_url, refspec]);
    apply_git_http_auth_optional(&mut cmd, token);
    cmd
}

/// True when `token` appears in any command argument (used by tests).
pub fn command_args_contain_secret(cmd: &Command, token: &str) -> bool {
    cmd.get_args()
        .any(|arg| arg.to_string_lossy().contains(token))
}

/// True when the child env carries the GIT_CONFIG http.extraHeader for `token`.
pub fn command_env_has_git_http_auth(cmd: &Command, token: &str) -> bool {
    let expected = git_http_auth_env(token);
    expected.iter().all(|(key, value)| {
        cmd.get_envs()
            .any(|(k, v)| k == key.as_str() && v.map(|s| s == value.as_str()).unwrap_or(false))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "ghp_subprocess_auth_test_secret";

    #[test]
    fn import_push_subprocess_uses_env_auth_not_argv() {
        let mut push = Command::new("git");
        push.args(["push", "--progress", "origin", "main"])
            .current_dir("/tmp");
        apply_git_http_auth(&mut push, TOKEN);
        assert!(command_env_has_git_http_auth(&push, TOKEN));
        assert!(!command_args_contain_secret(&push, TOKEN));
        assert!(!command_args_contain_secret(&push, "x-access-token"));
    }

    #[test]
    fn import_ls_remote_origin_subprocess_uses_env_auth() {
        let mut inspect = Command::new("git");
        inspect.args(["ls-remote", "--exit-code", "origin", "refs/heads/main"]);
        apply_git_http_auth_optional(&mut inspect, Some(TOKEN));
        assert!(command_env_has_git_http_auth(&inspect, TOKEN));
        assert!(!command_args_contain_secret(&inspect, TOKEN));
    }

    #[test]
    fn late_pair_fetch_subprocess_uses_env_auth() {
        let mut fetch = Command::new("git");
        fetch.args([
            "fetch",
            "--no-tags",
            "origin",
            "refs/heads/feature:refs/heads/feature",
        ]);
        apply_git_http_auth_optional(&mut fetch, Some(TOKEN));
        assert!(command_env_has_git_http_auth(&fetch, TOKEN));
        assert!(!command_args_contain_secret(&fetch, TOKEN));
    }

    #[test]
    fn git_cli_command_applies_auth_to_remote_and_working_tree_subcommands() {
        let dir = std::env::temp_dir();
        for args in [
            &["ls-remote", "origin"][..],
            &["fetch", "origin"],
            &["reset", "--hard", "HEAD"],
            &["checkout", "-B", "main", "main"],
            &["pull", "origin", "main"],
            &["merge", "origin/main"],
            &["stash", "pop"],
            &["restore", "."],
            &["cherry-pick", "HEAD"],
            &["rebase", "origin/main"],
            &["apply", "--3way", "-"],
            &["lfs", "smudge"],
            &["lfs", "pull"],
            &["rev-parse", "HEAD"],
        ] {
            let cmd = build_git_cli_command(dir.as_path(), args, Some(TOKEN));
            assert!(command_env_has_git_http_auth(&cmd, TOKEN), "{args:?}");
            assert!(!command_args_contain_secret(&cmd, TOKEN), "{args:?}");
        }
        let anonymous = build_git_cli_command(dir.as_path(), &["reset", "--hard"], None);
        assert!(!anonymous.get_envs().any(|(k, _)| k == "GIT_CONFIG_COUNT"));
        assert_eq!(
            anonymous
                .get_envs()
                .find(|(k, _)| *k == "GIT_TERMINAL_PROMPT")
                .and_then(|(_, v)| v.map(|s| s.to_string_lossy().to_string())),
            Some("0".into())
        );
    }

    #[test]
    fn build_ls_remote_command_uses_env_auth() {
        let cmd = build_git_ls_remote_command(
            "https://github.com/example/repo.git",
            Some(TOKEN),
            "refs/heads/main",
        );
        assert!(command_env_has_git_http_auth(&cmd, TOKEN));
        assert!(!command_args_contain_secret(&cmd, TOKEN));
        assert!(cmd
            .get_args()
            .any(|a| a == "https://github.com/example/repo.git"));
    }
}
