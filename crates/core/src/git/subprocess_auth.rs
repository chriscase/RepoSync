//! HTTP(S) Git CLI authentication without embedding tokens in argv.
//!
//! The token reaches Git as an `Authorization` header configured through the
//! child's environment. The header is always scoped to one HTTP(S) origin
//! (`http.<scheme>://<host[:port]>/.extraHeader`), the one the pair's remote
//! lives on, and never set for all hosts. Git and Git LFS add the header only
//! to requests whose URL is on that origin, so a URL that repository content
//! can choose (`lfs.url` in a committed `.lfsconfig`, an LFS batch response
//! naming another host) never receives the pair's token.
//!
//! [`GitHttpAuth`] is the only way to produce that environment, and it cannot
//! be built without the remote URL.

use std::ffi::OsStr;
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

/// A Git HTTP(S) token bound to the one origin it may be sent to.
///
/// Built from a token and the URL of the remote a command talks to. There is
/// no constructor without a URL: a remote that is not HTTP(S) (ssh, `file://`,
/// a local path) yields no value, and so no header.
#[derive(Clone, PartialEq, Eq)]
pub struct GitHttpAuth {
    token: String,
    /// `<scheme>://<host[:port]>/`, lower case, default port left out.
    origin: String,
}

impl std::fmt::Debug for GitHttpAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHttpAuth")
            .field("token", &"[redacted]")
            .field("origin", &self.origin)
            .finish()
    }
}

impl GitHttpAuth {
    /// Bind `token` to the origin of `remote_url`.
    ///
    /// `None` when the token is empty or the URL is not an HTTP(S) URL with a
    /// plain host. Userinfo in the URL is ignored and never copied.
    pub fn for_remote_url(token: &str, remote_url: &str) -> Option<Self> {
        if token.is_empty() {
            return None;
        }
        Some(Self {
            token: token.to_string(),
            origin: http_origin_scope(remote_url)?,
        })
    }

    /// [`Self::for_remote_url`] for an optional token.
    pub fn for_remote_url_optional(token: Option<&str>, remote_url: &str) -> Option<Self> {
        Self::for_remote_url(token?, remote_url)
    }

    /// Bind `token` to the origin of `remote` as `repo` resolves it.
    ///
    /// `remote` is a configured remote name, or a URL given in place of one.
    /// The remote's URL is read with `url.<base>.insteadOf` applied, which is
    /// the URL Git contacts.
    pub fn for_repository_remote(
        repo: &git2::Repository,
        remote: &str,
        token: Option<&str>,
    ) -> Option<Self> {
        Self::for_repository(repo, remote, token, false)
    }

    /// [`Self::for_repository_remote`] for a `git push`, which goes to the
    /// remote's push URL when one is configured.
    pub fn for_repository_push_remote(
        repo: &git2::Repository,
        remote: &str,
        token: Option<&str>,
    ) -> Option<Self> {
        Self::for_repository(repo, remote, token, true)
    }

    fn for_repository(
        repo: &git2::Repository,
        remote: &str,
        token: Option<&str>,
        push: bool,
    ) -> Option<Self> {
        let token = token.filter(|t| !t.is_empty())?;
        let url = match repo.find_remote(remote) {
            Ok(found) => push
                .then(|| found.pushurl())
                .flatten()
                .or(found.url())
                .map(str::to_string),
            Err(_) => None,
        }
        .unwrap_or_else(|| remote.to_string());
        Self::for_remote_url(token, &url)
    }

    /// Bind `token` to the origin of `remote` in the repository at `workdir`.
    ///
    /// `None` when there is no token, or the remote is not HTTP(S). A command
    /// then runs without a credential.
    pub fn for_workdir_remote(workdir: &Path, remote: &str, token: Option<&str>) -> Option<Self> {
        Self::for_workdir(workdir, remote, token, false)
    }

    /// [`Self::for_workdir_remote`] for a `git push`.
    pub fn for_workdir_push_remote(
        workdir: &Path,
        remote: &str,
        token: Option<&str>,
    ) -> Option<Self> {
        Self::for_workdir(workdir, remote, token, true)
    }

    fn for_workdir(workdir: &Path, remote: &str, token: Option<&str>, push: bool) -> Option<Self> {
        let token = token.filter(|t| !t.is_empty())?;
        match git2::Repository::discover(workdir) {
            Ok(repo) => Self::for_repository(&repo, remote, Some(token), push),
            Err(_) => Self::for_remote_url(token, remote),
        }
    }

    /// [`Self::for_workdir_remote`] for the remote named `origin`.
    pub fn for_workdir_origin(workdir: &Path, token: Option<&str>) -> Option<Self> {
        Self::for_workdir_remote(workdir, "origin", token)
    }

    /// The origin the header is limited to: `<scheme>://<host[:port]>/`.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The token, for callers that redact it from command output.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The Git configuration key that carries the header.
    pub fn config_key(&self) -> String {
        format!("http.{}.extraHeader", self.origin)
    }

    fn header(&self) -> String {
        let basic = base64::engine::general_purpose::STANDARD
            .encode(format!("x-access-token:{}", self.token));
        format!("Authorization: Basic {basic}")
    }

    /// Environment entries for `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_n` /
    /// `GIT_CONFIG_VALUE_n` that carry the scoped header, and nothing else.
    pub fn env(&self) -> Vec<(String, String)> {
        self.env_with_hooks(true)
    }

    /// The environment for a command with the given arguments.
    ///
    /// Any command but `git push` also gets `core.hooksPath` pointed at a
    /// path that holds no hooks, so a local hook (pre-commit, commit-msg,
    /// post-commit, post-checkout, post-merge) never runs with the header in
    /// its environment. `git push` keeps its hooks: Git LFS uploads objects
    /// from its pre-push hook. The other hooks `git lfs install` adds
    /// (post-checkout, post-commit, post-merge) only make lockable files
    /// read-only, which RepoSync does not use.
    pub fn env_for_args<I, S>(&self, args: I) -> Vec<(String, String)>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.env_with_hooks(git_args_may_push(args))
    }

    fn env_with_hooks(&self, keep_hooks: bool) -> Vec<(String, String)> {
        let mut env = vec![
            ("GIT_CONFIG_KEY_0".to_string(), self.config_key()),
            ("GIT_CONFIG_VALUE_0".to_string(), self.header()),
            ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
        ];
        if keep_hooks {
            env.push(("GIT_CONFIG_COUNT".into(), "1".into()));
        } else {
            env.push(("GIT_CONFIG_COUNT".into(), "2".into()));
            env.push(("GIT_CONFIG_KEY_1".into(), "core.hooksPath".into()));
            env.push(("GIT_CONFIG_VALUE_1".into(), NO_HOOKS_PATH.into()));
        }
        env
    }
}

/// A hooks path under which no hook can exist.
const NO_HOOKS_PATH: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// The `<scheme>://<host[:port]>/` origin of an HTTP(S) URL, as the scope for
/// `http.<url>.extraHeader`.
///
/// The scheme and host are lower-cased, userinfo, path, query and fragment
/// are dropped, and a port that is the scheme's default (or empty) is left
/// out, which is the form Git normalizes both sides to before it compares
/// them. An IPv6 host keeps its brackets. `None` for any other scheme, a
/// local path, an scp-style address, or a host or port that is not plain.
pub fn http_origin_scope(remote_url: &str) -> Option<String> {
    let url = remote_url.trim();
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(bracketed) = host_port.strip_prefix('[') {
        let (address, after) = bracketed.split_once(']')?;
        if address.is_empty()
            || !address.contains(':')
            || !address
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
        {
            return None;
        }
        let port = match after {
            "" => "",
            other => other.strip_prefix(':')?,
        };
        (format!("[{}]", address.to_ascii_lowercase()), port)
    } else {
        let (host, port) = host_port.split_once(':').unwrap_or((host_port, ""));
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
        {
            return None;
        }
        (host.to_ascii_lowercase(), port)
    };
    let port = if port.is_empty() {
        None
    } else if port.len() <= 5 && port.chars().all(|c| c.is_ascii_digit()) {
        match port.parse::<u16>() {
            Ok(0) | Err(_) => return None,
            Ok(number) if number == default_port => None,
            Ok(number) => Some(number),
        }
    } else {
        return None;
    };
    Some(match port {
        Some(port) => format!("{scheme}://{host}:{port}/"),
        None => format!("{scheme}://{host}/"),
    })
}

/// Whether a `git` argument list is, or may be, a `git push`.
///
/// Options before the subcommand are skipped, with the value of the ones
/// that take one. When no subcommand is found the answer is yes, so hooks
/// are only ever turned off for a command known not to be a push.
fn git_args_may_push<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut skip_value = false;
    for arg in args {
        let arg = arg.as_ref().to_string_lossy();
        if skip_value {
            skip_value = false;
            continue;
        }
        if matches!(
            arg.as_ref(),
            "-c" | "-C"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--exec-path"
                | "--super-prefix"
                | "--config-env"
                | "--attr-source"
        ) {
            skip_value = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return arg == "push";
    }
    true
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
/// means a new call site cannot leave it out. The header reaches only the
/// origin `auth` is bound to. Without `auth` the command only gets
/// `GIT_TERMINAL_PROMPT=0`.
pub fn build_git_cli_command(workdir: &Path, args: &[&str], auth: Option<&GitHttpAuth>) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(workdir);
    apply_git_http_auth_optional(&mut cmd, auth);
    cmd
}

/// Run `git` in `workdir` with HTTP auth in the environment when `auth` is set.
pub fn git_cli_output(
    workdir: &Path,
    args: &[&str],
    auth: Option<&GitHttpAuth>,
) -> std::io::Result<Output> {
    build_git_cli_command(workdir, args, auth).output()
}

/// Apply HTTP Git token auth to a `std::process::Command` (token never appears in argv).
///
/// Call it after the command's arguments are set: they decide whether local
/// hooks stay enabled (see [`GitHttpAuth::env_for_args`]).
pub fn apply_git_http_auth(cmd: &mut Command, auth: &GitHttpAuth) {
    let env = auth.env_for_args(cmd.get_args());
    for (key, value) in env {
        cmd.env(key, value);
    }
}

/// Apply auth when present; otherwise disable terminal prompts only.
pub fn apply_git_http_auth_optional(cmd: &mut Command, auth: Option<&GitHttpAuth>) {
    if let Some(auth) = auth {
        apply_git_http_auth(cmd, auth);
    } else {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }
}

/// Same as [`apply_git_http_auth`] for `tokio::process::Command`.
pub fn apply_git_http_auth_tokio(cmd: &mut tokio::process::Command, auth: &GitHttpAuth) {
    let env = auth.env_for_args(cmd.as_std().get_args());
    for (key, value) in env {
        cmd.env(key, value);
    }
}

/// Optional-auth variant for async git subprocesses.
pub fn apply_git_http_auth_tokio_optional(
    cmd: &mut tokio::process::Command,
    auth: Option<&GitHttpAuth>,
) {
    if let Some(auth) = auth {
        apply_git_http_auth_tokio(cmd, auth);
    } else {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
    }
}

/// Build `git ls-remote` against a clean remote URL (credentials via env
/// only, scoped to that URL's origin).
pub fn build_git_ls_remote_command(clean_url: &str, token: Option<&str>, refspec: &str) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["ls-remote", "--exit-code", clean_url, refspec]);
    let auth = GitHttpAuth::for_remote_url_optional(token, clean_url);
    apply_git_http_auth_optional(&mut cmd, auth.as_ref());
    cmd
}

/// True when `token` appears in any command argument (used by tests).
pub fn command_args_contain_secret(cmd: &Command, token: &str) -> bool {
    cmd.get_args()
        .any(|arg| arg.to_string_lossy().contains(token))
}

/// True when the child env carries exactly `auth`'s scoped header.
pub fn command_env_has_git_http_auth(cmd: &Command, auth: &GitHttpAuth) -> bool {
    let has = |key: &str, value: &str| {
        cmd.get_envs()
            .any(|(k, v)| k == key && v.map(|s| s == value).unwrap_or(false))
    };
    has("GIT_CONFIG_KEY_0", &auth.config_key())
        && has("GIT_CONFIG_VALUE_0", &auth.header())
        && has("GIT_TERMINAL_PROMPT", "0")
        && cmd
            .get_envs()
            .any(|(k, v)| k == "GIT_CONFIG_COUNT" && v.is_some())
}

/// True when the child env sets a header for every host, which no command
/// may do (used by tests).
pub fn command_env_has_unscoped_http_header(cmd: &Command) -> bool {
    cmd.get_envs().any(|(k, v)| {
        k.to_string_lossy().starts_with("GIT_CONFIG_KEY_")
            && v.is_some_and(|value| {
                value
                    .to_string_lossy()
                    .eq_ignore_ascii_case("http.extraheader")
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "ghp_subprocess_auth_test_secret";
    const URL: &str = "https://github.com/example/repo.git";

    fn auth() -> GitHttpAuth {
        GitHttpAuth::for_remote_url(TOKEN, URL).unwrap()
    }

    fn env_value(cmd: &Command, key: &str) -> Option<String> {
        cmd.get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.map(|s| s.to_string_lossy().to_string()))
    }

    #[test]
    fn origin_scope_is_scheme_host_and_port_only() {
        for (url, scope) in [
            ("https://github.com/example/repo.git", "https://github.com/"),
            (
                "https://github.com/example/repo.git/",
                "https://github.com/",
            ),
            ("https://github.com", "https://github.com/"),
            ("https://github.com/", "https://github.com/"),
            ("HTTPS://GitHub.COM/Example/Repo.git", "https://github.com/"),
            (
                "https://github.com:443/example/repo.git",
                "https://github.com/",
            ),
            ("http://gitea.lan:80/a/b", "http://gitea.lan/"),
            ("http://gitea.lan:443/a/b", "http://gitea.lan:443/"),
            ("https://gitea.lan:80/a/b", "https://gitea.lan:80/"),
            (
                "https://git.example.com:8443/a/b.git",
                "https://git.example.com:8443/",
            ),
            (
                "https://git.example.com:/a/b.git",
                "https://git.example.com/",
            ),
            ("http://127.0.0.1:3000/a/b.git", "http://127.0.0.1:3000/"),
            ("http://[::1]:3000/a/b.git", "http://[::1]:3000/"),
            ("https://[2001:DB8::1]/a/b.git", "https://[2001:db8::1]/"),
            (
                "https://[2001:db8::1]:443/a/b.git",
                "https://[2001:db8::1]/",
            ),
            (
                "https://user:pass@github.com/a/b.git",
                "https://github.com/",
            ),
            (
                "https://x-access-token:tok@host.example:8443/a",
                "https://host.example:8443/",
            ),
            ("https://github.com?x=1", "https://github.com/"),
            ("  https://github.com/a/b.git\n", "https://github.com/"),
        ] {
            assert_eq!(http_origin_scope(url).as_deref(), Some(scope), "{url}");
        }
    }

    #[test]
    fn non_http_or_malformed_remote_has_no_scope_and_no_auth() {
        for url in [
            "git@github.com:example/repo.git",
            "ssh://git@github.com/example/repo.git",
            "ssh://git@github.com:22/example/repo.git",
            "git://github.com/example/repo.git",
            "file:///srv/git/repo.git",
            "/srv/git/repo.git",
            "../repo.git",
            "origin",
            "",
            "https://",
            "https:///path",
            "https://host:0/a",
            "https://host:99999/a",
            "https://host:8a/a",
            "https://ho st/a",
            "https://host\n.evil/a",
            "https://[::1/a",
            "https://[]/a",
            "https://[::1]x/a",
            "https://[fe80::1%25eth0]/a",
            "https://*/a",
            "ext::sh -c evil",
        ] {
            assert_eq!(http_origin_scope(url), None, "{url:?}");
            assert!(GitHttpAuth::for_remote_url(TOKEN, url).is_none(), "{url:?}");
        }
        assert!(GitHttpAuth::for_remote_url("", URL).is_none());
        assert!(GitHttpAuth::for_remote_url_optional(None, URL).is_none());
    }

    #[test]
    fn env_carries_a_scoped_header_and_never_an_unscoped_one() {
        let auth = GitHttpAuth::for_remote_url(TOKEN, "http://[::1]:3000/a/b.git").unwrap();
        assert_eq!(auth.origin(), "http://[::1]:3000/");
        assert_eq!(auth.config_key(), "http.http://[::1]:3000/.extraHeader");
        let env = auth.env();
        assert!(env.contains(&("GIT_CONFIG_COUNT".into(), "1".into())));
        assert!(env.contains(&("GIT_CONFIG_KEY_0".into(), auth.config_key())));
        assert!(env
            .iter()
            .all(|(_, v)| !v.eq_ignore_ascii_case("http.extraheader")));
        assert!(env.iter().all(|(_, v)| !v.contains(TOKEN)));
        assert!(!format!("{auth:?}").contains(TOKEN));
    }

    #[test]
    fn hooks_stay_on_for_push_only() {
        let auth = auth();
        let hooks_off = |args: &[&str]| {
            auth.env_for_args(args)
                .contains(&("GIT_CONFIG_KEY_1".into(), "core.hooksPath".into()))
        };
        for args in [
            &["reset", "--hard", "HEAD"][..],
            &["commit", "--file", "-"],
            &["-c", "push.default=simple", "checkout", "-B", "main"],
            &["--no-optional-locks", "status"],
            &["-C", "push", "fetch", "origin"],
            &["lfs", "smudge"],
            &["apply", "--3way", "-"],
        ] {
            assert!(hooks_off(args), "{args:?}");
        }
        for args in [
            &["push", "origin", "main"][..],
            &[
                "-c",
                "http.version=HTTP/1.1",
                "push",
                "--progress",
                "origin",
                "main",
            ],
            &["--no-pager"],
            &[],
        ] {
            assert!(!hooks_off(args), "{args:?}");
            assert!(auth
                .env_for_args(args)
                .contains(&("GIT_CONFIG_COUNT".into(), "1".into())));
        }
    }

    #[test]
    fn import_push_subprocess_uses_env_auth_not_argv() {
        let mut push = Command::new("git");
        push.args(["push", "--progress", "origin", "main"])
            .current_dir("/tmp");
        apply_git_http_auth(&mut push, &auth());
        assert!(command_env_has_git_http_auth(&push, &auth()));
        assert!(!command_env_has_unscoped_http_header(&push));
        assert_eq!(env_value(&push, "GIT_CONFIG_COUNT").as_deref(), Some("1"));
        assert!(!command_args_contain_secret(&push, TOKEN));
        assert!(!command_args_contain_secret(&push, "x-access-token"));
    }

    #[test]
    fn import_ls_remote_origin_subprocess_uses_env_auth() {
        let mut inspect = Command::new("git");
        inspect.args(["ls-remote", "--exit-code", "origin", "refs/heads/main"]);
        apply_git_http_auth_optional(&mut inspect, Some(&auth()));
        assert!(command_env_has_git_http_auth(&inspect, &auth()));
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
        apply_git_http_auth_optional(&mut fetch, Some(&auth()));
        assert!(command_env_has_git_http_auth(&fetch, &auth()));
        assert!(!command_args_contain_secret(&fetch, TOKEN));
    }

    #[test]
    fn git_cli_command_applies_auth_to_remote_and_working_tree_subcommands() {
        let dir = std::env::temp_dir();
        for args in [
            &["ls-remote", "origin"][..],
            &["fetch", "origin"],
            &["push", "origin", "main"],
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
            let cmd = build_git_cli_command(dir.as_path(), args, Some(&auth()));
            assert!(command_env_has_git_http_auth(&cmd, &auth()), "{args:?}");
            assert!(!command_env_has_unscoped_http_header(&cmd), "{args:?}");
            assert!(!command_args_contain_secret(&cmd, TOKEN), "{args:?}");
        }
        let anonymous = build_git_cli_command(dir.as_path(), &["reset", "--hard"], None);
        assert!(!anonymous.get_envs().any(|(k, _)| k == "GIT_CONFIG_COUNT"));
        assert_eq!(
            env_value(&anonymous, "GIT_TERMINAL_PROMPT").as_deref(),
            Some("0")
        );
    }

    #[test]
    fn build_ls_remote_command_uses_env_auth() {
        let cmd = build_git_ls_remote_command(URL, Some(TOKEN), "refs/heads/main");
        assert!(command_env_has_git_http_auth(&cmd, &auth()));
        assert_eq!(
            env_value(&cmd, "GIT_CONFIG_KEY_0").as_deref(),
            Some("http.https://github.com/.extraHeader")
        );
        assert!(!command_args_contain_secret(&cmd, TOKEN));
        assert!(cmd.get_args().any(|a| a == URL));

        let ssh = build_git_ls_remote_command(
            "git@github.com:example/repo.git",
            Some(TOKEN),
            "refs/heads/main",
        );
        assert!(!ssh.get_envs().any(|(k, _)| k == "GIT_CONFIG_COUNT"));
    }

    #[test]
    fn workdir_auth_follows_the_named_remote_and_ignores_non_http() {
        let tmp = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            assert!(Command::new("git")
                .args(args)
                .current_dir(tmp.path())
                .output()
                .unwrap()
                .status
                .success());
        };
        run(&["init", "--quiet"]);
        run(&[
            "remote",
            "add",
            "origin",
            "https://tok@Git.Example.com:8443/a/b.git",
        ]);
        run(&["remote", "add", "mirror", "git@github.com:example/repo.git"]);
        std::fs::create_dir(tmp.path().join("sub")).unwrap();

        let origin = GitHttpAuth::for_workdir_origin(tmp.path(), Some(TOKEN)).unwrap();
        assert_eq!(origin.origin(), "https://git.example.com:8443/");
        assert_eq!(
            GitHttpAuth::for_workdir_origin(&tmp.path().join("sub"), Some(TOKEN)),
            Some(origin)
        );
        assert!(GitHttpAuth::for_workdir_remote(tmp.path(), "mirror", Some(TOKEN)).is_none());
        assert!(GitHttpAuth::for_workdir_remote(tmp.path(), "absent", Some(TOKEN)).is_none());
        assert_eq!(
            GitHttpAuth::for_workdir_remote(tmp.path(), "http://other.example/x", Some(TOKEN))
                .unwrap()
                .origin(),
            "http://other.example/"
        );
        assert!(GitHttpAuth::for_workdir_origin(tmp.path(), None).is_none());
        assert!(GitHttpAuth::for_workdir_origin(tmp.path(), Some("")).is_none());
    }
}
