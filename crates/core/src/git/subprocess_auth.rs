//! HTTP(S) Git CLI authentication without embedding tokens in argv.
//!
//! The token reaches Git as an `Authorization` header configured through the
//! child's environment. The header is always scoped to one HTTP(S) origin
//! (`http.<scheme>://<host[:port]>/.extraHeader`), the one the pair's remote
//! lives on, and never set for all hosts. Git and Git LFS add the header only
//! to requests whose URL is on that origin.
//!
//! Scoping the header is not enough on its own, because two things can make
//! the client send a request *to that origin* that somebody else chose:
//!
//! * **The LFS endpoint.** A committed `.lfsconfig` can name any LFS server.
//!   That server gets no token, but its batch response can carry an action
//!   `href` on the pair's own origin, any path and query, and Git LFS
//!   attaches the scoped header to it. So the environment also pins every
//!   key `.lfsconfig` can use to choose the endpoint (`lfs.url`,
//!   `lfs.pushurl`, `remote.<name>.lfsurl`, `remote.<name>.lfspushurl`) and
//!   the endpoint's `lfs.<url>.access`. Git configuration outranks
//!   `.lfsconfig`, so repository content never chooses the LFS endpoint of a
//!   command that carries the token.
//! * **Redirects.** A redirect from the remote makes Git carry the header on
//!   to the target. `http.followRedirects=false` stops Git from following
//!   any.
//!
//! [`GitHttpAuth`] is the only way to produce that environment, and it cannot
//! be built without the remote URL. Only a command that contacts the remote
//! or writes working-tree content gets it (see [`git_args_carry_token`]).

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output};

use base64::Engine;

/// Git subcommands that contact the remote themselves.
pub const GIT_REMOTE_CLI_SUBCOMMANDS: &[&str] = &["clone", "ls-remote", "fetch", "push", "pull"];

/// Git subcommands that write working-tree content, and so run the Git LFS
/// smudge filter, which downloads a missing object from the remote.
/// `apply` is one only with `--3way` (see [`git_args_carry_token`]).
pub const GIT_WORKING_TREE_CLI_SUBCOMMANDS: &[&str] = &[
    "reset",
    "checkout",
    "merge",
    "stash",
    "restore",
    "cherry-pick",
    "rebase",
    "lfs",
];

/// First non-option argument to `git` (the subcommand), if any.
pub fn git_cli_subcommand<'a>(args: &'a [&'a str]) -> Option<&'a str> {
    args.iter().find(|arg| !arg.starts_with('-')).copied()
}

/// The LFS endpoints a token-carrying command is held to.
#[derive(Clone, PartialEq, Eq, Debug)]
struct LfsEndpointPin {
    /// The configured remote the command talks to, when it has a name.
    remote_name: Option<String>,
    /// `lfs.url`: the endpoint for downloads.
    download: String,
    /// `lfs.pushurl`: the endpoint for uploads.
    upload: String,
    /// `lfs.<download>.access`.
    download_access: String,
    /// `lfs.<upload>.access`.
    upload_access: String,
}

/// The LFS endpoint Git LFS derives from a remote URL when no configuration
/// names one: the URL without one trailing `/`, with `.git` appended unless
/// its last path element already ends in `.git`, then `/info/lfs`.
///
/// This is `NewEndpointFromCloneURL` in Git LFS 3.x for an HTTP(S) URL,
/// checked against `git lfs env`. The value is derived from the URL as it is
/// written in the configuration: Git LFS applies `url.<base>.insteadOf` to
/// an `lfs.url` value just as it does to a remote URL.
pub fn default_lfs_endpoint(remote_url: &str) -> String {
    let url = remote_url.trim();
    let url = url.strip_suffix('/').unwrap_or(url);
    let last = url.rsplit('/').next().unwrap_or(url);
    if last.rsplit_once('.').is_some_and(|(_, ext)| ext == "git") {
        format!("{url}/info/lfs")
    } else {
        format!("{url}.git/info/lfs")
    }
}

/// The values of the configuration keys that decide the LFS endpoint, read
/// from the repository's own Git configuration (local, global and system).
/// `git config` does not read `.lfsconfig`, so nothing here is chosen by
/// repository content.
#[derive(Default)]
struct LfsConfigSnapshot {
    /// `(key, value)` in the order Git lists them: later entries win.
    entries: Vec<(String, String)>,
}

impl LfsConfigSnapshot {
    fn read(workdir: &Path) -> Self {
        let output = Command::new("git")
            .args([
                "config",
                "-z",
                "--get-regexp",
                r"^(lfs\.(url|pushurl)|lfs\..*\.access|remote\..*\.(lfsurl|lfspushurl|url|pushurl))$",
            ])
            .current_dir(workdir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        let Ok(output) = output else {
            return Self::default();
        };
        // Each entry is `<key>\n<value>\0`. The section and variable names
        // are lower case; a subsection (remote name, URL) is as written.
        let entries = String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .filter_map(|entry| {
                let (key, value) = entry.split_once('\n')?;
                Some((key.to_string(), value.to_string()))
            })
            .collect();
        Self { entries }
    }

    fn last(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    }

    /// The first value: a remote with several URLs is fetched from its first.
    fn first(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    }

    /// The configured `lfs.<url>.access` that applies to `endpoint`: the key
    /// whose URL is the endpoint or its longest prefix on a `/` boundary.
    /// `none` (the Git LFS default) when the configuration sets nothing.
    fn access_for(&self, endpoint: &str) -> String {
        let mut best: Option<(usize, &str)> = None;
        for (key, value) in &self.entries {
            let Some(url) = key
                .strip_prefix("lfs.")
                .and_then(|rest| rest.strip_suffix(".access"))
            else {
                continue;
            };
            let applies = endpoint == url
                || endpoint
                    .strip_prefix(url)
                    .is_some_and(|rest| url.ends_with('/') || rest.starts_with('/'));
            if applies && best.is_none_or(|(len, _)| url.len() >= len) {
                best = Some((url.len(), value));
            }
        }
        match best.map(|(_, value)| value.to_ascii_lowercase()) {
            Some(value) if matches!(value.as_str(), "basic" | "negotiate" | "ntlm") => value,
            _ => "none".to_string(),
        }
    }
}

impl LfsEndpointPin {
    /// The endpoints Git LFS uses for `remote_url` when nothing else is
    /// configured.
    fn derived(remote_url: &str) -> Self {
        let endpoint = default_lfs_endpoint(remote_url);
        Self {
            remote_name: None,
            download: endpoint.clone(),
            upload: endpoint,
            download_access: "none".into(),
            upload_access: "none".into(),
        }
    }

    /// The endpoints Git LFS resolves for `remote` from the Git
    /// configuration of the repository at `workdir`, without `.lfsconfig`.
    ///
    /// The order is the one Git LFS uses. Downloads: `lfs.url`,
    /// `remote.<name>.lfsurl`, the remote's URL. Uploads: `lfs.pushurl`,
    /// `lfs.url`, `remote.<name>.lfspushurl`, `remote.<name>.lfsurl`, the
    /// remote's push URL, the remote's URL. A value an administrator set in
    /// the configuration is kept; otherwise the endpoint is the default for
    /// the remote's URL. `fallback_url` stands in for the remote's URL when
    /// `remote` is not a configured remote (a URL given in place of a name).
    fn resolve(workdir: &Path, remote: &str, fallback_url: &str) -> Self {
        let config = LfsConfigSnapshot::read(workdir);
        let remote_url = config.first(&format!("remote.{remote}.url"));
        let remote_name = remote_url.is_some().then(|| remote.to_string());
        let remote_key = |name: &str| {
            remote_name
                .as_ref()
                .and_then(|remote| config.last(&format!("remote.{remote}.{name}")))
        };
        let fetch_url = remote_url.unwrap_or(fallback_url);
        let push_url = config
            .first(&format!("remote.{remote}.pushurl"))
            .filter(|_| remote_name.is_some())
            .unwrap_or(fetch_url);
        let lfs_url = config.last("lfs.url");
        let download = lfs_url
            .or(remote_key("lfsurl"))
            .map(str::to_string)
            .unwrap_or_else(|| default_lfs_endpoint(fetch_url));
        let upload = config
            .last("lfs.pushurl")
            .or(lfs_url)
            .or(remote_key("lfspushurl"))
            .or(remote_key("lfsurl"))
            .map(str::to_string)
            .unwrap_or_else(|| default_lfs_endpoint(push_url));
        Self {
            download_access: config.access_for(&download),
            upload_access: config.access_for(&upload),
            remote_name,
            download,
            upload,
        }
    }

    fn config_entries(&self) -> Vec<(String, String)> {
        let mut entries = vec![
            ("lfs.url".to_string(), self.download.clone()),
            ("lfs.pushurl".to_string(), self.upload.clone()),
        ];
        if let Some(remote) = &self.remote_name {
            entries.push((format!("remote.{remote}.lfsurl"), self.download.clone()));
            entries.push((format!("remote.{remote}.lfspushurl"), self.upload.clone()));
        }
        entries.push((
            format!("lfs.{}.access", self.download),
            self.download_access.clone(),
        ));
        if self.upload != self.download {
            entries.push((
                format!("lfs.{}.access", self.upload),
                self.upload_access.clone(),
            ));
        }
        entries
    }
}

/// A Git HTTP(S) token bound to the one origin it may be sent to, and the
/// LFS endpoints a command carrying it may use.
///
/// Built from a token and the URL of the remote a command talks to. There is
/// no constructor without a URL: a remote that is not HTTP(S) (ssh, `file://`,
/// a local path) yields no value, and so no header.
#[derive(Clone, PartialEq, Eq)]
pub struct GitHttpAuth {
    token: String,
    /// `<scheme>://<host[:port]>/`, lower case, default port left out.
    origin: String,
    /// The same origin with the host as the remote URL writes it, when that
    /// is not lower case. Git LFS compares the host of an
    /// `http.<url>.extraHeader` key with the request URL byte for byte.
    origin_as_written: Option<String>,
    lfs: LfsEndpointPin,
}

impl std::fmt::Debug for GitHttpAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHttpAuth")
            .field("token", &"[redacted]")
            .field("origin", &self.origin)
            .field("lfs_url", &self.lfs.download)
            .field("lfs_pushurl", &self.lfs.upload)
            .finish()
    }
}

impl GitHttpAuth {
    /// Bind `token` to the origin of `remote_url`.
    ///
    /// `None` when the token is empty or the URL is not an HTTP(S) URL with a
    /// plain host. Userinfo in the URL is ignored and never copied into the
    /// header's scope. The LFS endpoint is the default for `remote_url`; a
    /// command that runs in a repository should use
    /// [`Self::for_workdir_remote`], which keeps an endpoint the
    /// repository's Git configuration sets.
    pub fn for_remote_url(token: &str, remote_url: &str) -> Option<Self> {
        Self::bind(token, remote_url, || LfsEndpointPin::derived(remote_url))
    }

    fn bind(
        token: &str,
        contacted_url: &str,
        lfs: impl FnOnce() -> LfsEndpointPin,
    ) -> Option<Self> {
        if token.is_empty() {
            return None;
        }
        let scope = HttpOrigin::parse(contacted_url)?;
        Some(Self {
            token: token.to_string(),
            origin: scope.normalized(),
            origin_as_written: scope.as_written(),
            lfs: lfs(),
        })
    }

    /// [`Self::for_remote_url`] for an optional token.
    pub fn for_remote_url_optional(token: Option<&str>, remote_url: &str) -> Option<Self> {
        Self::for_remote_url(token?, remote_url)
    }

    /// Bind `token` to the origin of `remote` as `repo` resolves it.
    ///
    /// `remote` is a configured remote name, or a URL given in place of one.
    /// Either way the header is bound to the URL Git contacts, which is the
    /// remote's URL (or the given URL) with `url.<base>.insteadOf` applied.
    /// When that rewriting cannot be worked out for a URL given in place of
    /// a name, the header is bound to the URL as given: if Git then contacts
    /// another origin, it sends no header there.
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
        let contacted = |found: &git2::Remote<'_>| {
            push.then(|| found.pushurl())
                .flatten()
                .or(found.url())
                .map(str::to_string)
        };
        let url = match repo.find_remote(remote) {
            Ok(found) => contacted(&found),
            // Not a configured remote: a URL in place of a name. An
            // anonymous remote applies `url.<base>.insteadOf` to it.
            Err(_) => repo
                .remote_anonymous(remote)
                .ok()
                .and_then(|found| contacted(&found)),
        }
        .unwrap_or_else(|| remote.to_string());
        let workdir = repo.workdir().unwrap_or_else(|| repo.path());
        Self::bind(token, &url, || {
            LfsEndpointPin::resolve(workdir, remote, remote)
        })
    }

    /// Bind `token` to the origin of `remote` in the repository at `workdir`.
    ///
    /// `remote` is a configured remote name or a URL, as for
    /// [`Self::for_repository_remote`]. `None` when there is no token, or
    /// the remote is not HTTP(S). A command then runs without a credential.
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

    /// The LFS endpoint the command is held to for downloads (`lfs.url`).
    pub fn lfs_url(&self) -> &str {
        &self.lfs.download
    }

    /// The LFS endpoint the command is held to for uploads (`lfs.pushurl`).
    pub fn lfs_push_url(&self) -> &str {
        &self.lfs.upload
    }

    fn header(&self) -> String {
        let basic = base64::engine::general_purpose::STANDARD
            .encode(format!("x-access-token:{}", self.token));
        format!("Authorization: Basic {basic}")
    }

    /// The Git configuration a token-carrying command gets, in order.
    ///
    /// 1. `http.<origin>.extraHeader`: the token, for the remote's origin
    ///    only.
    /// 2. When the remote URL writes its host in another case, the same
    ///    header under `http.<origin as written>.extraHeader`, for Git LFS,
    ///    which compares hosts byte for byte. Git reads both keys as one
    ///    origin and `extraHeader` holds a list, so an empty value comes
    ///    first to clear the list: Git sends the header once, not twice.
    ///    Git LFS skips the empty value.
    /// 3. `http.followRedirects=false`, plain and for the origin: Git does
    ///    not follow a redirect, so the header is not carried to its target.
    /// 4. `lfs.url`, `lfs.pushurl`, `remote.<name>.lfsurl`,
    ///    `remote.<name>.lfspushurl` and the endpoint's `lfs.<url>.access`:
    ///    the LFS endpoint is the one the repository's Git configuration
    ///    gives, never one a committed `.lfsconfig` names.
    /// 5. Unless hooks are kept: `core.hooksPath` naming a path with no
    ///    hooks.
    fn config_entries(&self, keep_hooks: bool) -> Vec<(String, String)> {
        let mut entries = vec![(self.config_key(), self.header())];
        if let Some(as_written) = &self.origin_as_written {
            let key = format!("http.{as_written}.extraHeader");
            entries.push((key.clone(), String::new()));
            entries.push((key, self.header()));
        }
        entries.push(("http.followRedirects".into(), "false".into()));
        entries.push((
            format!("http.{}.followRedirects", self.origin),
            "false".into(),
        ));
        entries.extend(self.lfs.config_entries());
        if !keep_hooks {
            entries.push(("core.hooksPath".into(), NO_HOOKS_PATH.into()));
        }
        entries
    }

    /// Environment entries for `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_n` /
    /// `GIT_CONFIG_VALUE_n` that carry the scoped header, the redirect
    /// refusal and the pinned LFS endpoint, with local hooks left on.
    pub fn env(&self) -> Vec<(String, String)> {
        self.env_with_hooks(true)
    }

    /// The environment for a command with the given arguments.
    ///
    /// A command that neither contacts the remote nor writes working-tree
    /// content (see [`git_args_carry_token`]) gets no token: only
    /// `GIT_TERMINAL_PROMPT=0`. Its local hooks run as they would without
    /// a token.
    ///
    /// A token-carrying command other than `git push` also gets
    /// `core.hooksPath` pointed at a path that holds no hooks, so a local
    /// hook (post-checkout, post-merge) never runs with the header in its
    /// environment. `git push` keeps its hooks here: an import and the
    /// publication of a late pair upload Git LFS objects from the pre-push
    /// hook. The Team sync engine uploads its objects itself and switches
    /// the hooks of its own push off (`GitClient::push_without_hooks`). The
    /// other hooks `git lfs install` adds (post-checkout, post-commit,
    /// post-merge) only make lockable files read-only, which RepoSync does
    /// not use.
    pub fn env_for_args<I, S>(&self, args: I) -> Vec<(String, String)>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        match git_args_token_use(args) {
            TokenUse::None => vec![("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())],
            TokenUse::Push => self.env_with_hooks(true),
            TokenUse::Other => self.env_with_hooks(false),
        }
    }

    fn env_with_hooks(&self, keep_hooks: bool) -> Vec<(String, String)> {
        let entries = self.config_entries(keep_hooks);
        let mut env = vec![
            ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
            ("GIT_CONFIG_COUNT".to_string(), entries.len().to_string()),
        ];
        for (index, (key, value)) in entries.into_iter().enumerate() {
            env.push((format!("GIT_CONFIG_KEY_{index}"), key));
            env.push((format!("GIT_CONFIG_VALUE_{index}"), value));
        }
        env
    }
}

/// A hooks path under which no hook can exist.
pub(crate) const NO_HOOKS_PATH: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// The parts of an HTTP(S) URL that make its origin.
struct HttpOrigin {
    scheme: String,
    /// The host as the URL writes it (an IPv6 host with its brackets).
    host: String,
    /// The port, unless it is the scheme's default.
    port: Option<u16>,
}

impl HttpOrigin {
    fn parse(remote_url: &str) -> Option<Self> {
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
            (format!("[{address}]"), port)
        } else {
            let (host, port) = host_port.split_once(':').unwrap_or((host_port, ""));
            if host.is_empty()
                || !host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
            {
                return None;
            }
            (host.to_string(), port)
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
        Some(Self { scheme, host, port })
    }

    fn scope(&self, host: &str) -> String {
        match self.port {
            Some(port) => format!("{}://{host}:{port}/", self.scheme),
            None => format!("{}://{host}/", self.scheme),
        }
    }

    /// `<scheme>://<host[:port]>/` with the host in lower case.
    fn normalized(&self) -> String {
        self.scope(&self.host.to_ascii_lowercase())
    }

    /// The same with the host as written, when that differs.
    fn as_written(&self) -> Option<String> {
        (self.host != self.host.to_ascii_lowercase()).then(|| self.scope(&self.host))
    }
}

/// The `<scheme>://<host[:port]>/` origin of an HTTP(S) URL, as the scope for
/// `http.<url>.extraHeader`.
///
/// The scheme and host are lower-cased, userinfo, path, query and fragment
/// are dropped, and a port that is the scheme's default (or empty) is left
/// out, which is the form Git normalizes both sides to before it compares
/// them. An IPv6 host keeps its brackets. `None` for any other scheme, a
/// local path, an scp-style address, or a host or port that is not plain.
pub fn http_origin_scope(remote_url: &str) -> Option<String> {
    HttpOrigin::parse(remote_url).map(|origin| origin.normalized())
}

/// What a `git` command may do with the token.
#[derive(Debug, PartialEq, Eq)]
enum TokenUse {
    /// The command neither contacts the remote nor writes working-tree
    /// content: it gets no token.
    None,
    /// `git push`: the token, with local hooks left on.
    Push,
    /// Any other token-carrying command: the token, with local hooks off.
    Other,
}

/// The subcommand of a `git` argument list and the arguments after it.
///
/// Options before the subcommand are skipped, with the value of the ones
/// that take one.
fn git_subcommand_and_rest<I, S>(args: I) -> Option<(String, Vec<String>)>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut skip_value = false;
    let mut args = args.into_iter();
    for arg in args.by_ref() {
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
        let rest = args
            .map(|arg| arg.as_ref().to_string_lossy().into_owned())
            .collect();
        return Some((arg.into_owned(), rest));
    }
    None
}

fn git_args_token_use<I, S>(args: I) -> TokenUse
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let Some((subcommand, rest)) = git_subcommand_and_rest(args) else {
        return TokenUse::None;
    };
    let subcommand = subcommand.as_str();
    if subcommand == "push" {
        TokenUse::Push
    } else if GIT_REMOTE_CLI_SUBCOMMANDS.contains(&subcommand)
        || GIT_WORKING_TREE_CLI_SUBCOMMANDS.contains(&subcommand)
        || (subcommand == "apply" && rest.iter().any(|arg| arg == "--3way" || arg == "-3"))
    {
        TokenUse::Other
    } else {
        TokenUse::None
    }
}

/// Whether a `git` command with these arguments is given the token.
///
/// The commands that are: the ones that contact the remote
/// ([`GIT_REMOTE_CLI_SUBCOMMANDS`]) and the ones that write working-tree
/// content ([`GIT_WORKING_TREE_CLI_SUBCOMMANDS`] and `apply --3way`), which
/// run the Git LFS smudge filter. Every other command (`add`, `commit`,
/// `diff`, `status`, `rev-parse`, ...) needs no credential and gets none,
/// as does an argument list in which no subcommand is found.
pub fn git_args_carry_token<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_args_token_use(args) != TokenUse::None
}

/// Text to add to a failed Git command's error when its output shows that
/// the server answered with a redirect, which a token-carrying command does
/// not follow. `None` when the output shows no redirect.
pub fn git_redirect_refusal_hint(output: &str) -> Option<&'static str> {
    const HINT: &str = "The Git server answered with a redirect. RepoSync does not follow \
        redirects on a command that carries the pair's Git token, so the registered Git URL \
        must be the repository's final URL (for example https rather than http, and the \
        repository's current name).";
    let lower = output.to_ascii_lowercase();
    let http_redirect = ["301", "302", "303", "307", "308"].iter().any(|status| {
        lower.contains(&format!("returned error: {status}"))
            || lower.contains(&format!("unexpected http status code {status}"))
            || lower.contains(&format!("unexpected http status: {status}"))
    });
    (http_redirect
        || lower.contains("too many redirects")
        || lower.contains("remote host returned redirect")
        || lower.contains("unable to update url base from redirection"))
    .then_some(HINT)
}

/// `detail` (a failed Git command's output, trimmed) followed by
/// [`git_redirect_refusal_hint`] when it applies.
pub fn with_git_redirect_hint(detail: &str) -> String {
    let detail = detail.trim();
    match git_redirect_refusal_hint(detail) {
        Some(hint) => format!("{detail}\n{hint}"),
        None => detail.to_string(),
    }
}

/// Build `git` in `workdir` with the pair's HTTP auth in the environment.
///
/// The auth is applied to the subcommands that contact the remote and to
/// the ones that write working-tree content (`reset`, `checkout`, `pull`,
/// `merge`, `stash`, `restore`, `cherry-pick`, `rebase`, `apply --3way`,
/// `git lfs ...`). The latter run the Git LFS smudge filter, and the filter
/// downloads any object that is not in the local LFS store from the remote.
/// The origin URL carries no credential, so without this environment the
/// download is refused and the command fails with `smudge filter lfs
/// failed`. Every call site passes its auth here and the subcommand decides
/// (see [`git_args_carry_token`]), so a new call site cannot leave it out
/// and a command that needs no credential (`add`, `commit`, `rev-parse`)
/// never holds one. The header reaches only the origin `auth` is bound to.
/// Without `auth`, or for any other subcommand, the command only gets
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
/// Call it after the command's arguments are set: they decide whether the
/// command gets the token at all and whether local hooks stay enabled (see
/// [`GitHttpAuth::env_for_args`]).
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

    /// The Git configuration in `env`, in order.
    fn config_of(env: &[(String, String)]) -> Vec<(String, String)> {
        let get = |name: String| {
            env.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        let count: usize = get("GIT_CONFIG_COUNT".into()).parse().unwrap();
        assert_eq!(
            env.iter()
                .filter(|(k, _)| k.starts_with("GIT_CONFIG_KEY_"))
                .count(),
            count
        );
        (0..count)
            .map(|i| {
                (
                    get(format!("GIT_CONFIG_KEY_{i}")),
                    get(format!("GIT_CONFIG_VALUE_{i}")),
                )
            })
            .collect()
    }

    #[test]
    fn env_carries_a_scoped_header_and_never_an_unscoped_one() {
        let auth = GitHttpAuth::for_remote_url(TOKEN, "http://[::1]:3000/a/b.git").unwrap();
        assert_eq!(auth.origin(), "http://[::1]:3000/");
        assert_eq!(auth.config_key(), "http.http://[::1]:3000/.extraHeader");
        let env = auth.env();
        assert!(env.contains(&("GIT_CONFIG_KEY_0".into(), auth.config_key())));
        assert!(env
            .iter()
            .all(|(_, v)| !v.eq_ignore_ascii_case("http.extraheader")));
        assert!(env.iter().all(|(_, v)| !v.contains(TOKEN)));
        assert!(!format!("{auth:?}").contains(TOKEN));
    }

    /// The whole configuration of a token-carrying command, entry by entry.
    #[test]
    fn token_carrying_env_is_the_header_no_redirects_and_the_pinned_lfs_endpoint() {
        let auth = auth();
        let endpoint = "https://github.com/example/repo.git/info/lfs";
        let mut expected: Vec<(String, String)> = vec![
            ("http.https://github.com/.extraHeader".into(), auth.header()),
            ("http.followRedirects".into(), "false".into()),
            (
                "http.https://github.com/.followRedirects".into(),
                "false".into(),
            ),
            ("lfs.url".into(), endpoint.into()),
            ("lfs.pushurl".into(), endpoint.into()),
            (format!("lfs.{endpoint}.access"), "none".into()),
        ];
        assert_eq!(config_of(&auth.env()), expected);
        assert_eq!(
            config_of(&auth.env_for_args(["push", "origin", "main"])),
            expected
        );
        expected.push(("core.hooksPath".into(), NO_HOOKS_PATH.into()));
        assert_eq!(config_of(&auth.env_for_args(["fetch", "origin"])), expected);
        assert_eq!(auth.lfs_url(), endpoint);
        assert_eq!(auth.lfs_push_url(), endpoint);
    }

    /// Git LFS matches the host of the header's key byte for byte, so a
    /// remote URL with an upper-case host gets the header under that
    /// spelling too, after an empty value that keeps Git from sending the
    /// header twice. The scope is still one origin.
    #[test]
    fn upper_case_host_gets_the_header_under_both_spellings_of_one_origin() {
        let auth = GitHttpAuth::for_remote_url(TOKEN, "HTTPS://Git.Example.COM:443/a/b").unwrap();
        let config = config_of(&auth.env());
        assert_eq!(
            config[..3],
            [
                (
                    "http.https://git.example.com/.extraHeader".to_string(),
                    auth.header()
                ),
                (
                    "http.https://Git.Example.COM/.extraHeader".to_string(),
                    String::new()
                ),
                (
                    "http.https://Git.Example.COM/.extraHeader".to_string(),
                    auth.header()
                ),
            ]
        );
        assert_eq!(
            config
                .iter()
                .filter(|(k, _)| k.to_ascii_lowercase().ends_with(".extraheader"))
                .count(),
            3
        );
        // A lower-case host needs one entry.
        let lower = config_of(&self::auth().env());
        assert_eq!(
            lower
                .iter()
                .filter(|(k, _)| k.to_ascii_lowercase().ends_with(".extraheader"))
                .count(),
            1
        );
    }

    #[test]
    fn default_lfs_endpoint_is_what_git_lfs_derives_from_a_remote_url() {
        // Each pair was read from `git lfs env` (git-lfs 3.4.1) in a
        // repository whose only configuration is the origin URL.
        for (url, endpoint) in [
            (
                "https://h.example/a/b",
                "https://h.example/a/b.git/info/lfs",
            ),
            (
                "https://h.example/a/b.git",
                "https://h.example/a/b.git/info/lfs",
            ),
            (
                "https://h.example/a/b/",
                "https://h.example/a/b.git/info/lfs",
            ),
            (
                "https://h.example/a/b.git/",
                "https://h.example/a/b.git/info/lfs",
            ),
            (
                "https://HOST.Example:443/a/b",
                "https://HOST.Example:443/a/b.git/info/lfs",
            ),
            (
                "https://h.example/a/b.GIT",
                "https://h.example/a/b.GIT.git/info/lfs",
            ),
            ("https://h.example", "https://h.example.git/info/lfs"),
            ("https://h.example/", "https://h.example.git/info/lfs"),
            (
                "https://h.example/a/b//",
                "https://h.example/a/b/.git/info/lfs",
            ),
        ] {
            assert_eq!(default_lfs_endpoint(url), endpoint, "{url}");
        }
    }

    #[test]
    fn only_remote_and_working_tree_commands_carry_the_token() {
        let auth = auth();
        let hooks_off = |args: &[&str]| {
            auth.env_for_args(args)
                .contains(&("GIT_CONFIG_VALUE_6".into(), NO_HOOKS_PATH.into()))
        };
        // Token, hooks off.
        for args in [
            &["reset", "--hard", "HEAD"][..],
            &["-c", "push.default=simple", "checkout", "-B", "main"],
            &["-C", "push", "fetch", "origin"],
            &["ls-remote", "origin"],
            &["clone", "https://github.com/example/repo.git"],
            &["pull", "origin", "main"],
            &["merge", "origin/main"],
            &["stash", "pop"],
            &["restore", "."],
            &["cherry-pick", "HEAD"],
            &["rebase", "origin/main"],
            &["lfs", "smudge"],
            &["apply", "--3way", "-"],
            &["apply", "-3", "patch"],
        ] {
            assert!(git_args_carry_token(args), "{args:?}");
            assert!(hooks_off(args), "{args:?}");
        }
        // Token, hooks on.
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
        ] {
            assert!(git_args_carry_token(args), "{args:?}");
            assert!(!hooks_off(args), "{args:?}");
            assert!(auth
                .env_for_args(args)
                .contains(&("GIT_CONFIG_COUNT".into(), "6".into())));
        }
        // No token at all.
        for args in [
            &["add", "--all"][..],
            &["commit", "--file", "-"],
            &["diff", "--cached", "--quiet"],
            &["rev-parse", "HEAD"],
            &["--no-optional-locks", "status"],
            &["ls-files", "--others"],
            &["ls-tree", "-r", "HEAD"],
            &["apply", "--check", "patch"],
            &["config", "--get", "remote.origin.url"],
            &["-c", "alias.x=push", "x"],
            &["--no-pager"],
            &[],
        ] {
            assert!(!git_args_carry_token(args), "{args:?}");
            assert_eq!(
                auth.env_for_args(args),
                vec![("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())],
                "{args:?}"
            );
        }
    }

    #[test]
    fn redirect_refusal_is_recognised_in_git_and_libgit2_output() {
        for output in [
            "fatal: unable to access 'http://h/r.git/': The requested URL returned error: 301",
            "error: The requested URL returned error: 307",
            "unexpected http status code 302",
            "too many redirects or authentication replays",
        ] {
            assert!(git_redirect_refusal_hint(output).is_some(), "{output}");
            assert!(with_git_redirect_hint(output).contains("final URL"));
        }
        for output in [
            "fatal: unable to access 'http://h/r.git/': The requested URL returned error: 403",
            "fatal: repository 'http://h/r.git/' not found",
            "",
        ] {
            assert_eq!(git_redirect_refusal_hint(output), None, "{output}");
            assert_eq!(with_git_redirect_hint(output), output);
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
        assert_eq!(env_value(&push, "GIT_CONFIG_COUNT").as_deref(), Some("6"));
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
        ] {
            let cmd = build_git_cli_command(dir.as_path(), args, Some(&auth()));
            assert!(command_env_has_git_http_auth(&cmd, &auth()), "{args:?}");
            assert!(!command_env_has_unscoped_http_header(&cmd), "{args:?}");
            assert!(!command_args_contain_secret(&cmd, TOKEN), "{args:?}");
        }
        for args in [&["rev-parse", "HEAD"][..], &["commit", "-m", "x"]] {
            let cmd = build_git_cli_command(dir.as_path(), args, Some(&auth()));
            assert!(!cmd.get_envs().any(|(k, _)| k == "GIT_CONFIG_COUNT"));
            assert_eq!(env_value(&cmd, "GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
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
