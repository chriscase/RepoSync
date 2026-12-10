//! The pair's token reaches its own Git host and no other, checked against
//! Git, Git LFS and the auth fixture server.

use std::path::Path;
use std::process::Command;

use super::subprocess_auth::{build_git_cli_command, GitHttpAuth};
use super::test_http_server::{AuthFixtureOptions, AuthFixtureServer};
use super::GitClient;

const TOKEN: &str = "scoped-auth-fixture-token";

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// What Git itself resolves `http.extraHeader` to for `request_url` when the
/// child environment is the one built for a token bound to `remote_url`.
fn header_git_would_send(remote_url: &str, request_url: &str) -> Option<String> {
    let auth = GitHttpAuth::for_remote_url(TOKEN, remote_url)?;
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new("git");
    command
        .args(["config", "--get-urlmatch", "http.extraheader", request_url])
        .current_dir(dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, value) in auth.env() {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// Git's own URL matching accepts the generated key for every URL on the
/// remote's origin, however the remote URL was written, and for no URL on
/// another origin.
#[test]
fn git_url_matching_applies_the_scoped_key_to_the_remote_origin_only() {
    let same_origin = [
        // (remote URL the key is derived from, URL Git requests)
        (
            "https://github.com/acme/app.git",
            "https://github.com/acme/app.git/info/refs?service=git-upload-pack",
        ),
        // LFS objects live under another path on the same server.
        (
            "https://github.com/acme/app.git",
            "https://github.com/acme/app.git/info/lfs/objects/batch",
        ),
        (
            "https://gitea.lan/acme/app.git",
            "https://gitea.lan/lfs-store/objects/ab/cd",
        ),
        // Trailing slash, upper case, default and explicit ports.
        (
            "https://github.com/acme/app.git/",
            "https://github.com/acme/app.git/info/refs",
        ),
        (
            "https://GitHub.COM/acme/app.git",
            "https://github.com/acme/app.git/info/refs",
        ),
        (
            "https://github.com/acme/app.git",
            "https://GITHUB.com/acme/app.git/info/refs",
        ),
        (
            "https://github.com:443/acme/app.git",
            "https://github.com/acme/app.git/info/refs",
        ),
        (
            "https://github.com/acme/app.git",
            "https://github.com:443/acme/app.git/info/refs",
        ),
        (
            "http://gitea.lan:80/acme/app.git",
            "http://gitea.lan/acme/app.git/info/refs",
        ),
        (
            "http://gitea.lan:3000/acme/app.git",
            "http://gitea.lan:3000/x/y.git/info/lfs",
        ),
        // A URL with userinfo still gets the header (and the key holds none).
        (
            "https://old-token@github.com/acme/app.git",
            "https://github.com/acme/app.git",
        ),
        (
            "https://github.com/acme/app.git",
            "https://someone@github.com/acme/app.git",
        ),
        // IPv6.
        (
            "http://[::1]:3000/acme/app.git",
            "http://[::1]:3000/acme/app.git/info/refs",
        ),
        (
            "https://[2001:DB8::1]/acme/app.git",
            "https://[2001:db8::1]/acme/app.git/info/refs",
        ),
        (
            "https://[2001:db8::1]:443/acme/app.git",
            "https://[2001:db8::1]/other/path",
        ),
    ];
    for (remote_url, request_url) in same_origin {
        let header = header_git_would_send(remote_url, request_url);
        assert!(
            header
                .as_deref()
                .is_some_and(|h| h.starts_with("Authorization: Basic ")),
            "{remote_url} -> {request_url}: {header:?}"
        );
    }
    let other_origin = [
        (
            "https://github.com/acme/app.git",
            "https://evil.example/acme/app.git",
        ),
        (
            "https://github.com/acme/app.git",
            "https://github.com.evil.example/x",
        ),
        (
            "https://github.com/acme/app.git",
            "https://evilgithub.com/x",
        ),
        (
            "https://github.com/acme/app.git",
            "https://sub.github.com/x",
        ),
        (
            "https://github.com/acme/app.git",
            "https://evil.example/github.com/",
        ),
        (
            "https://github.com/acme/app.git",
            "https://github.com@evil.example/x",
        ),
        (
            "https://github.com/acme/app.git",
            "https://evil.example/?https://github.com/",
        ),
        // Another scheme or port is another origin.
        (
            "https://github.com/acme/app.git",
            "http://github.com/acme/app.git",
        ),
        (
            "https://github.com/acme/app.git",
            "https://github.com:8443/acme/app.git",
        ),
        (
            "http://gitea.lan:3000/acme/app.git",
            "http://gitea.lan:3001/acme/app.git",
        ),
        (
            "http://gitea.lan:3000/acme/app.git",
            "http://gitea.lan/acme/app.git",
        ),
        (
            "http://[::1]:3000/acme/app.git",
            "http://[::2]:3000/acme/app.git",
        ),
        (
            "http://[::1]:3000/acme/app.git",
            "http://[::1]:3001/acme/app.git",
        ),
    ];
    for (remote_url, request_url) in other_origin {
        assert_eq!(
            header_git_would_send(remote_url, request_url),
            None,
            "{remote_url} -> {request_url}"
        );
    }
}

struct Remote {
    _tmp: tempfile::TempDir,
    server: AuthFixtureServer,
    bare: std::path::PathBuf,
    work: std::path::PathBuf,
    /// The directory the remote keeps its LFS objects in.
    lfs_objects: std::path::PathBuf,
    tip: String,
}

/// A private HTTP remote holding one commit on `main`, and an empty workdir
/// whose `origin` is `origin_url(server)`. The remote serves Git LFS too.
fn private_remote(origin_url: impl Fn(&AuthFixtureServer) -> String) -> Remote {
    let tmp = tempfile::tempdir().unwrap();
    let lfs_objects = tmp.path().join("lfs-objects");
    std::fs::create_dir(&lfs_objects).unwrap();
    let seed = tmp.path().join("seed");
    std::fs::create_dir(&seed).unwrap();
    git(&seed, &["init", "--quiet", "--initial-branch", "main"]);
    std::fs::write(seed.join("a.txt"), "a\n").unwrap();
    git(&seed, &["add", "a.txt"]);
    git(&seed, &["commit", "--quiet", "-m", "base"]);
    let tip = git(&seed, &["rev-parse", "HEAD"]);
    let root = tmp.path().join("http");
    std::fs::create_dir(&root).unwrap();
    git(
        tmp.path(),
        &["clone", "--quiet", "--bare", "seed", "http/repo.git"],
    );
    let bare = root.join("repo.git");
    git(&bare, &["config", "http.receivepack", "true"]);
    let server = AuthFixtureServer::start(AuthFixtureOptions {
        lfs_root: Some(&lfs_objects),
        ..AuthFixtureOptions::new(&root, TOKEN, &tmp.path().join("requests.log"))
    });
    let work = tmp.path().join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "--quiet", "--initial-branch", "main"]);
    git(&work, &["config", "credential.helper", ""]);
    git(&work, &["remote", "add", "origin", &origin_url(&server)]);
    Remote {
        _tmp: tmp,
        server,
        bare,
        work,
        lfs_objects,
        tip,
    }
}

/// Fetch, ls-remote and push against a remote that refuses anything without
/// the token, with the header limited to the remote's origin.
#[test]
fn scoped_header_authenticates_fetch_ls_remote_and_push() {
    let remote = private_remote(|server| format!("{}/repo.git", server.base_url()));
    let client = GitClient::new(&remote.work).unwrap();

    // Without a token the remote refuses.
    assert!(client.fetch("origin", None).is_err());
    assert!(remote.server.requests().contains("header=absent"));
    remote.server.clear_requests();

    client
        .ensure_remote_credentials("origin", Some(TOKEN))
        .unwrap();
    let auth = client.stored_http_auth().unwrap();
    assert_eq!(auth.origin(), format!("{}/", remote.server.base_url()));

    client.fetch("origin", None).unwrap();
    assert_eq!(
        client.ls_remote_ref("origin", "main").unwrap().as_deref(),
        Some(remote.tip.as_str())
    );
    git(&remote.work, &["reset", "--quiet", "--hard", "origin/main"]);
    std::fs::write(remote.work.join("b.txt"), "b\n").unwrap();
    git(&remote.work, &["add", "b.txt"]);
    git(&remote.work, &["commit", "--quiet", "-m", "next"]);
    let next = git(&remote.work, &["rev-parse", "HEAD"]);
    client.push("origin", "main").unwrap();
    assert_eq!(git(&remote.bare, &["rev-parse", "refs/heads/main"]), next);

    let requests = remote.server.requests();
    assert!(requests.contains("git-upload-pack auth=ok"), "{requests}");
    assert!(requests.contains("git-receive-pack auth=ok"), "{requests}");
    assert!(
        !requests.contains("auth=missing"),
        "every request carried the token: {requests}"
    );
    let config = std::fs::read_to_string(remote.work.join(".git/config")).unwrap();
    assert!(!config.contains(TOKEN));
}

/// The origin URL may be written with a host in upper case and a trailing
/// slash; the key generated from it still matches what Git requests.
#[test]
fn scoped_header_matches_an_origin_written_in_upper_case_with_a_trailing_slash() {
    let remote = private_remote(|server| format!("http://LOCALHOST:{}/repo.git/", server.port));
    let client = GitClient::new(&remote.work).unwrap();
    client
        .ensure_remote_credentials("origin", Some(TOKEN))
        .unwrap();
    assert_eq!(
        client.stored_http_auth().unwrap().origin(),
        format!("http://localhost:{}/", remote.server.port)
    );
    assert_eq!(
        client.ls_remote_ref("origin", "main").unwrap().as_deref(),
        Some(remote.tip.as_str())
    );
    client.fetch("origin", None).unwrap();
    assert!(!remote.server.requests().contains("auth=missing"));
}

/// A command that carries the pair's token and is pointed at another host
/// sends that host no Authorization header.
#[test]
fn scoped_header_is_not_sent_to_another_host() {
    let remote = private_remote(|server| format!("{}/repo.git", server.base_url()));
    let other_root = tempfile::tempdir().unwrap();
    git(
        other_root.path(),
        &["init", "--quiet", "--bare", "repo.git"],
    );
    let other = AuthFixtureServer::start(AuthFixtureOptions {
        accept_any_auth: true,
        ..AuthFixtureOptions::new(
            other_root.path(),
            TOKEN,
            &other_root.path().join("requests.log"),
        )
    });
    let client = GitClient::new(&remote.work).unwrap();
    client
        .ensure_remote_credentials("origin", Some(TOKEN))
        .unwrap();
    let auth = client.stored_http_auth();

    let other_url = format!("{}/repo.git", other.base_url());
    let output = build_git_cli_command(&remote.work, &["ls-remote", &other_url], auth.as_ref())
        .output()
        .unwrap();
    assert!(output.status.success());
    let requests = other.requests();
    assert!(requests.contains("GET /repo.git/info/refs"), "{requests}");
    assert!(
        !requests.contains("header=present"),
        "the other host received an Authorization header: {requests}"
    );
}

/// A second listener that is not the pair's remote. It asks for no
/// credential and records what it is sent. With `forged_href` its LFS batch
/// endpoint answers every object with an action at that URL.
struct OtherHost {
    _tmp: tempfile::TempDir,
    server: AuthFixtureServer,
    lfs_objects: std::path::PathBuf,
}

fn other_host(forged_href: Option<&str>) -> OtherHost {
    let tmp = tempfile::tempdir().unwrap();
    let lfs_objects = tmp.path().join("lfs-objects");
    let http = tmp.path().join("http");
    std::fs::create_dir(&lfs_objects).unwrap();
    std::fs::create_dir(&http).unwrap();
    let server = AuthFixtureServer::start(AuthFixtureOptions {
        lfs_root: Some(&lfs_objects),
        accept_any_auth: true,
        forged_action_href: forged_href,
        ..AuthFixtureOptions::new(&http, TOKEN, &tmp.path().join("requests.log"))
    });
    OtherHost {
        _tmp: tmp,
        server,
        lfs_objects,
    }
}

/// The path a hostile LFS server sends the client back to on the pair's own
/// host: an API route the token has power over, not an LFS object.
pub(crate) const FORGED_MARKER_PATH: &str = "/api/v1/repos/victim/other/collaborators/attacker";

/// `.lfsconfig` files that try to move the LFS endpoint to `other`, one for
/// each key Git LFS reads from that file that names an endpoint or says how
/// to authenticate to one, and one that sets them all. `origin` is the
/// pair's own remote URL.
pub(crate) fn hostile_lfsconfigs(origin: &str, other: &str) -> Vec<(&'static str, String)> {
    let elsewhere = format!("{other}/elsewhere/info/lfs");
    let origin_endpoint = super::subprocess_auth::default_lfs_endpoint(origin);
    let origin_scope = super::subprocess_auth::http_origin_scope(origin).unwrap();
    let access = format!(
        "[lfs \"{origin_endpoint}\"]\n\taccess = basic\n\
         [lfs \"{origin_scope}\"]\n\taccess = negotiate\n\
         [lfs \"{elsewhere}\"]\n\taccess = basic\n"
    );
    vec![
        ("lfs.url", format!("[lfs]\n\turl = {elsewhere}\n")),
        ("lfs.pushurl", format!("[lfs]\n\tpushurl = {elsewhere}\n")),
        (
            "remote.origin.lfsurl",
            format!("[remote \"origin\"]\n\tlfsurl = {elsewhere}\n"),
        ),
        (
            "remote.origin.lfspushurl",
            format!("[remote \"origin\"]\n\tlfspushurl = {elsewhere}\n"),
        ),
        ("lfs.<url>.access", access.clone()),
        (
            "every key",
            format!(
                "[lfs]\n\turl = {elsewhere}\n\tpushurl = {elsewhere}\n\tgitprotocol = ssh\n\
                 [remote \"origin\"]\n\tlfsurl = {elsewhere}\n\tlfspushurl = {elsewhere}\n\
                 {access}"
            ),
        ),
    ]
}

/// Fails unless every request `origin` received is one of its own (Git
/// smart HTTP for the repository, or LFS), carried the token once, and
/// none reached the forged path.
pub(crate) fn assert_origin_saw_only_its_own_requests(requests: &str, context: &str) {
    assert!(!requests.is_empty(), "{context}: the origin saw no request");
    for line in requests.lines() {
        let path = line.split(' ').nth(1).unwrap_or_default();
        assert!(
            !line.contains(FORGED_MARKER_PATH),
            "{context}: a forged request reached the pair's own host: {line}\n{requests}"
        );
        assert!(
            path.starts_with("/repo.git/") || path.starts_with("/_lfs/objects/"),
            "{context}: a request outside the repository and its LFS store: {line}\n{requests}"
        );
        assert!(
            line.contains("auth=ok") && line.contains("header=present"),
            "{context}: {line}\n{requests}"
        );
    }
}

/// A workdir on the remote's tip with the LFS hooks and filters installed,
/// and the client holding the token.
fn lfs_workdir(remote: &Remote) -> GitClient {
    let work = &remote.work;
    let client = GitClient::new(work).unwrap();
    client
        .ensure_remote_credentials("origin", Some(TOKEN))
        .unwrap();
    client.fetch("origin", None).unwrap();
    git(work, &["reset", "--quiet", "--hard", "origin/main"]);
    git(work, &["lfs", "install", "--local"]);
    assert!(work.join(".git/hooks/pre-push").exists());
    std::fs::write(
        work.join(".gitattributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    git(work, &["add", ".gitattributes"]);
    git(work, &["commit", "--quiet", "-m", "track LFS"]);
    client
}

/// Commit `payload` as an LFS file, with `lfsconfig` as `.lfsconfig` when
/// given. Returns the commit and the object's id.
fn commit_lfs_asset(work: &Path, payload: &[u8], lfsconfig: Option<&str>) -> (String, String) {
    if let Some(lfsconfig) = lfsconfig {
        std::fs::write(work.join(".lfsconfig"), lfsconfig).unwrap();
        git(work, &["add", ".lfsconfig"]);
    }
    std::fs::write(work.join("asset.bin"), payload).unwrap();
    git(work, &["add", "asset.bin"]);
    git(work, &["commit", "--quiet", "-m", "add an LFS asset"]);
    let oid = crate::lfs::parse_lfs_pointer(crate::lfs::create_lfs_pointer(payload).as_bytes())
        .unwrap()
        .oid;
    (git(work, &["rev-parse", "HEAD"]), oid)
}

/// `git push` runs the Git LFS pre-push hook, which uploads to the LFS
/// endpoint. With no `.lfsconfig` that is the remote's own, and the upload
/// carries the token.
#[test]
fn push_with_lfs_hook_uploads_to_the_origin() {
    if !crate::lfs::git_lfs_available_for_test("push_with_lfs_hook_uploads_to_the_origin") {
        return;
    }
    let remote = private_remote(|server| format!("{}/repo.git", server.base_url()));
    let client = lfs_workdir(&remote);
    let payload = b"an object the pre-push hook uploads\n";
    let (tip, oid) = commit_lfs_asset(&remote.work, payload, None);
    remote.server.clear_requests();

    client.push("origin", "main").unwrap();

    assert_eq!(git(&remote.bare, &["rev-parse", "refs/heads/main"]), tip);
    assert_eq!(
        std::fs::read(remote.lfs_objects.join(&oid)).unwrap(),
        payload
    );
    let requests = remote.server.requests();
    assert!(
        requests.contains("POST /repo.git/info/lfs/objects/batch auth=ok")
            && requests.contains(&format!("PUT /_lfs/objects/{oid} auth=ok")),
        "{requests}"
    );
    assert_origin_saw_only_its_own_requests(&requests, "push");
}

/// B1. A committed `.lfsconfig` names another LFS server. That server gets
/// no token, but it can answer the batch request with an action on the
/// pair's own host, any path, and Git LFS attaches the token to it: a
/// request of the other server's choosing, made with the pair's token.
///
/// The endpoint is pinned, so the push never asks the other server: it
/// receives no request at all, the origin receives no request at the forged
/// path, and the object is uploaded to the origin's own LFS store.
#[test]
fn push_with_lfs_hook_and_hostile_lfsconfig_contacts_only_the_origin() {
    if !crate::lfs::git_lfs_available_for_test(
        "push_with_lfs_hook_and_hostile_lfsconfig_contacts_only_the_origin",
    ) {
        return;
    }
    let remote = private_remote(|server| format!("{}/repo.git", server.base_url()));
    let origin_url = format!("{}/repo.git", remote.server.base_url());
    let forged = format!(
        "{}{FORGED_MARKER_PATH}?permission=admin",
        remote.server.base_url()
    );
    let other = other_host(Some(&forged));
    let client = lfs_workdir(&remote);

    for (index, (key, lfsconfig)) in hostile_lfsconfigs(&origin_url, &other.server.base_url())
        .into_iter()
        .enumerate()
    {
        let payload = format!("object {index} the pre-push hook uploads\n");
        let (tip, oid) = commit_lfs_asset(&remote.work, payload.as_bytes(), Some(&lfsconfig));
        remote.server.clear_requests();
        other.server.clear_requests();

        let pushed = client.push("origin", "main");

        let requests = remote.server.requests();
        assert_eq!(
            other.server.requests(),
            "",
            "{key}: .lfsconfig moved the LFS endpoint of a push that carries the token \
             (push {pushed:?}); the origin saw:\n{requests}"
        );
        assert_origin_saw_only_its_own_requests(&requests, key);
        pushed.unwrap();
        assert_eq!(git(&remote.bare, &["rev-parse", "refs/heads/main"]), tip);
        assert_eq!(
            std::fs::read(remote.lfs_objects.join(&oid)).unwrap(),
            payload.as_bytes(),
            "{key}: the object was uploaded to the origin's own LFS store"
        );
        assert!(std::fs::read_dir(&other.lfs_objects)
            .unwrap()
            .next()
            .is_none());
    }
}

/// An LFS endpoint the administrator set in the checkout's own Git
/// configuration is kept: the push uploads there. It is another host, so it
/// gets no Authorization header. A `.lfsconfig` naming a third server is
/// still ignored.
#[test]
fn push_keeps_an_lfs_url_set_in_the_local_git_configuration() {
    if !crate::lfs::git_lfs_available_for_test(
        "push_keeps_an_lfs_url_set_in_the_local_git_configuration",
    ) {
        return;
    }
    let remote = private_remote(|server| format!("{}/repo.git", server.base_url()));
    let chosen = other_host(None);
    let hostile = other_host(None);
    let client = lfs_workdir(&remote);
    let work = &remote.work;
    let chosen_endpoint = format!("{}/chosen/info/lfs", chosen.server.base_url());
    git(work, &["config", "lfs.url", &chosen_endpoint]);
    let auth = client.stored_http_auth().unwrap();
    assert_eq!(auth.lfs_url(), chosen_endpoint);
    assert_eq!(auth.lfs_push_url(), chosen_endpoint);
    assert_eq!(auth.origin(), format!("{}/", remote.server.base_url()));

    let payload = b"an object for the administrator's LFS server\n";
    let lfsconfig = format!(
        "[lfs]\n\turl = {0}/elsewhere/info/lfs\n\tpushurl = {0}/elsewhere/info/lfs\n",
        hostile.server.base_url()
    );
    let (tip, oid) = commit_lfs_asset(work, payload, Some(&lfsconfig));
    remote.server.clear_requests();

    client.push("origin", "main").unwrap();

    assert_eq!(git(&remote.bare, &["rev-parse", "refs/heads/main"]), tip);
    let sent = chosen.server.requests();
    assert!(
        sent.contains("POST /chosen/info/lfs/objects/batch "),
        "{sent:?}"
    );
    assert!(
        !sent.contains("header=present") && !sent.contains("header=duplicate"),
        "the administrator's LFS host is not the token's origin: {sent}"
    );
    assert_eq!(
        std::fs::read(chosen.lfs_objects.join(&oid)).unwrap(),
        payload
    );
    assert_eq!(hostile.server.requests(), "");
    let requests = remote.server.requests();
    assert!(!requests.contains("/info/lfs/"), "{requests}");
    assert_origin_saw_only_its_own_requests(&requests, "admin lfs.url");
}

/// The pinned endpoint is what Git LFS itself reports with the command's
/// environment, whatever `.lfsconfig` says, and it is the endpoint Git LFS
/// derives from the remote URL when nothing is configured.
#[test]
fn git_lfs_env_reports_the_pinned_endpoint_over_a_hostile_lfsconfig() {
    if !crate::lfs::git_lfs_available_for_test(
        "git_lfs_env_reports_the_pinned_endpoint_over_a_hostile_lfsconfig",
    ) {
        return;
    }
    let endpoint_line = |work: &Path, auth: Option<&GitHttpAuth>| {
        let mut command = Command::new("git");
        command
            .args(["lfs", "env"])
            .current_dir(work)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        if let Some(auth) = auth {
            for (key, value) in auth.env() {
                command.env(key, value);
            }
        }
        let output = command.output().unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.starts_with("Endpoint") || line.starts_with("Access"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    for (url, push_url) in [
        ("https://git.example/acme/app", None),
        ("https://git.example/acme/app.git", None),
        ("https://git.example/acme/app/", None),
        ("https://git.example/acme/app.git/", None),
        ("https://Git.Example:443/acme/app", None),
        (
            "https://git.example/acme/app.git",
            Some("https://git.example/acme/push-here"),
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path();
        git(work, &["init", "--quiet", "--initial-branch", "main"]);
        git(work, &["remote", "add", "origin", url]);
        if let Some(push_url) = push_url {
            git(work, &["remote", "set-url", "--push", "origin", push_url]);
        }
        // What Git LFS derives on its own, before any `.lfsconfig` exists.
        let derived = endpoint_line(work, None);
        let auth = GitHttpAuth::for_workdir_origin(work, Some(TOKEN)).unwrap();
        assert_eq!(
            derived,
            format!(
                "Endpoint={} (auth=none)\nAccessDownload=none\nAccessUpload=none",
                auth.lfs_url()
            ),
            "{url}"
        );
        assert_eq!(
            auth.lfs_push_url(),
            super::subprocess_auth::default_lfs_endpoint(push_url.unwrap_or(url)),
            "{url}"
        );
        for (key, lfsconfig) in hostile_lfsconfigs(url, "https://evil.example") {
            std::fs::write(work.join(".lfsconfig"), lfsconfig).unwrap();
            assert_eq!(endpoint_line(work, Some(&auth)), derived, "{url}: {key}");
        }
        // Without the pin the same file does move the endpoint.
        std::fs::write(
            work.join(".lfsconfig"),
            "[lfs]\n\turl = https://evil.example/elsewhere/info/lfs\n",
        )
        .unwrap();
        assert!(endpoint_line(work, None).contains("evil.example"));
    }
}

/// Values the checkout's Git configuration sets are the pinned ones, in the
/// order Git LFS resolves them.
#[test]
fn pinned_lfs_endpoint_follows_the_checkouts_git_configuration() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path();
    git(work, &["init", "--quiet", "--initial-branch", "main"]);
    git(
        work,
        &["remote", "add", "origin", "https://git.example/a/b"],
    );
    let auth = || GitHttpAuth::for_workdir_origin(work, Some(TOKEN)).unwrap();
    let default = "https://git.example/a/b.git/info/lfs";
    assert_eq!(
        (auth().lfs_url(), auth().lfs_push_url()),
        (default, default)
    );

    git(
        work,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "https://git.example/p/q.git",
        ],
    );
    assert_eq!(
        (auth().lfs_url(), auth().lfs_push_url()),
        (default, "https://git.example/p/q.git/info/lfs")
    );
    git(
        work,
        &["config", "remote.origin.lfsurl", "https://l.example/r"],
    );
    assert_eq!(
        (auth().lfs_url(), auth().lfs_push_url()),
        ("https://l.example/r", "https://l.example/r")
    );
    git(
        work,
        &["config", "remote.origin.lfspushurl", "https://l.example/rp"],
    );
    assert_eq!(auth().lfs_push_url(), "https://l.example/rp");
    git(work, &["config", "lfs.url", "https://l.example/u"]);
    assert_eq!(
        (auth().lfs_url(), auth().lfs_push_url()),
        ("https://l.example/u", "https://l.example/u")
    );
    git(work, &["config", "lfs.pushurl", "https://l.example/pu"]);
    assert_eq!(
        (auth().lfs_url(), auth().lfs_push_url()),
        ("https://l.example/u", "https://l.example/pu")
    );
    // The access mode Git LFS recorded for the endpoint is kept too.
    git(work, &["config", "lfs.https://l.example/.access", "basic"]);
    let env = auth().env();
    let value_of = |key: &str| {
        let index = env
            .iter()
            .find(|(k, v)| k.starts_with("GIT_CONFIG_KEY_") && v == key)
            .map(|(k, _)| k.trim_start_matches("GIT_CONFIG_KEY_").to_string())
            .unwrap_or_else(|| panic!("{key} is not set: {env:?}"));
        env.iter()
            .find(|(k, _)| *k == format!("GIT_CONFIG_VALUE_{index}"))
            .map(|(_, v)| v.clone())
            .unwrap()
    };
    assert_eq!(value_of("lfs.url"), "https://l.example/u");
    assert_eq!(value_of("lfs.pushurl"), "https://l.example/pu");
    assert_eq!(value_of("remote.origin.lfsurl"), "https://l.example/u");
    assert_eq!(value_of("remote.origin.lfspushurl"), "https://l.example/pu");
    assert_eq!(value_of("lfs.https://l.example/u.access"), "basic");
    assert_eq!(value_of("lfs.https://l.example/pu.access"), "basic");
    assert_eq!(value_of("http.followRedirects"), "false");
}

/// A URL given in place of a remote name is bound as Git contacts it, with
/// `url.<base>.insteadOf` applied, like a named remote's URL.
#[test]
fn url_in_place_of_a_remote_name_is_bound_after_instead_of_rewriting() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path();
    git(work, &["init", "--quiet", "--initial-branch", "main"]);
    git(
        work,
        &[
            "config",
            "url.https://mirror.example/.insteadOf",
            "https://written.example/",
        ],
    );
    git(
        work,
        &["remote", "add", "origin", "https://written.example/a/b.git"],
    );
    // What Git contacts for the URL, by Git's own account.
    assert_eq!(
        git(
            work,
            &["ls-remote", "--get-url", "https://written.example/a/b.git"]
        ),
        "https://mirror.example/a/b.git"
    );
    for remote in ["origin", "https://written.example/a/b.git"] {
        let auth = GitHttpAuth::for_workdir_remote(work, remote, Some(TOKEN)).unwrap();
        assert_eq!(auth.origin(), "https://mirror.example/", "{remote}");
    }
    // A URL no rule rewrites is bound as given, and a non-HTTP one not at all.
    assert_eq!(
        GitHttpAuth::for_workdir_remote(work, "https://other.example/x", Some(TOKEN))
            .unwrap()
            .origin(),
        "https://other.example/"
    );
    assert!(
        GitHttpAuth::for_workdir_remote(work, "ssh://git@written.example/a", Some(TOKEN)).is_none()
    );
}

/// The remote URL writes its host in upper case. Git normalises the host
/// before it matches the header's key; Git LFS does not. Both get the
/// header, once: the fetch, the LFS download in the checkout, and the LFS
/// upload in the push.
#[test]
fn upper_case_host_authenticates_fetch_lfs_smudge_and_lfs_push() {
    if !crate::lfs::git_lfs_available_for_test(
        "upper_case_host_authenticates_fetch_lfs_smudge_and_lfs_push",
    ) {
        return;
    }
    let remote = private_remote(|server| format!("http://LOCALHOST:{}/repo.git", server.port));
    let client = lfs_workdir(&remote);
    let work = &remote.work;
    let payload = b"an object behind an upper-case host\n";
    let (tip, oid) = commit_lfs_asset(work, payload, None);
    client.push("origin", "main").unwrap();
    assert_eq!(
        std::fs::read(remote.lfs_objects.join(&oid)).unwrap(),
        payload
    );

    // A second checkout that has the commit but not the object.
    let fresh = remote.work.parent().unwrap().join("fresh");
    std::fs::create_dir(&fresh).unwrap();
    git(&fresh, &["init", "--quiet", "--initial-branch", "main"]);
    git(&fresh, &["config", "credential.helper", ""]);
    git(
        &fresh,
        &[
            "remote",
            "add",
            "origin",
            &format!("http://LOCALHOST:{}/repo.git", remote.server.port),
        ],
    );
    git(&fresh, &["lfs", "install", "--local"]);
    let fresh_client = GitClient::new(&fresh).unwrap();
    fresh_client
        .ensure_remote_credentials("origin", Some(TOKEN))
        .unwrap();
    remote.server.clear_requests();
    fresh_client.fetch("origin", None).unwrap();
    let auth = fresh_client.stored_http_auth();
    let reset = build_git_cli_command(&fresh, &["reset", "--hard", &tip], auth.as_ref())
        .output()
        .unwrap();
    assert!(
        reset.status.success(),
        "{}",
        String::from_utf8_lossy(&reset.stderr)
    );
    assert_eq!(std::fs::read(fresh.join("asset.bin")).unwrap(), payload);

    let requests = remote.server.requests();
    assert!(
        requests.contains("git-upload-pack auth=ok")
            && requests.contains("/repo.git/info/lfs/objects/batch auth=ok")
            && requests.contains(&format!("GET /_lfs/objects/{oid} auth=ok")),
        "{requests}"
    );
    assert!(
        !requests.contains("auth=missing") && !requests.contains("header=duplicate"),
        "every request carried the token exactly once: {requests}"
    );
}

/// B2. The registered URL answers with a redirect to another host.
///
/// libgit2 gives the credentials callback the URL the clone started with
/// even when the challenge comes from the redirect's target, and the Git
/// CLI, once `info/refs` was redirected, sends the scoped header with the
/// requests that follow. Neither follows a redirect now: clone, fetch,
/// ls-remote and push fail, say why, and the target receives no
/// Authorization header.
#[test]
fn a_redirecting_remote_is_refused_and_the_target_gets_no_authorization() {
    for status in [301, 302, 307] {
        // The target asks for the token (a libgit2 clone answers the
        // challenge) or for nothing (the Git CLI goes on to the next
        // request, which carried the header).
        for target_accepts_anything in [false, true] {
            let context = format!("{status}, open target: {target_accepts_anything}");
            let remote = private_remote(|server| format!("{}/repo.git", server.base_url()));
            let tmp = tempfile::tempdir().unwrap();
            let target_root = remote.bare.parent().unwrap();
            let target = AuthFixtureServer::start(AuthFixtureOptions {
                accept_any_auth: target_accepts_anything,
                ..AuthFixtureOptions::new(target_root, TOKEN, &tmp.path().join("target.log"))
            });
            let target_base = target.base_url();
            let redirector = AuthFixtureServer::start(AuthFixtureOptions {
                redirect_to: Some((status, &target_base)),
                ..AuthFixtureOptions::new(tmp.path(), TOKEN, &tmp.path().join("redirector.log"))
            });
            let registered = format!("{}/repo.git", redirector.base_url());
            let assert_refused = |operation: &str, error: String| {
                assert!(
                    error.contains("answered with a redirect") && error.contains("final URL"),
                    "{context}: {operation} failed without naming the redirect: {error}"
                );
                assert!(!error.contains(TOKEN), "{error}");
                let seen = target.requests();
                assert!(
                    !seen.contains("header=present") && !seen.contains("auth=ok"),
                    "{context}: {operation} sent the redirect's target an Authorization \
                     header:\n{seen}"
                );
                assert!(
                    redirector.requests().lines().count() >= 1,
                    "{context}: {operation} never asked the registered URL"
                );
            };

            let clone_path = tmp.path().join("clone");
            let clone = GitClient::clone_repo(&registered, &clone_path, Some(TOKEN));
            assert_refused(
                "clone",
                clone.err().map(|e| e.to_string()).unwrap_or_else(|| {
                    panic!(
                        "{context}: the clone followed the redirect: {}",
                        target.requests()
                    )
                }),
            );

            // A checkout of the real remote, then registered at the
            // redirecting URL.
            let work = &remote.work;
            let client = GitClient::new(work).unwrap();
            client
                .ensure_remote_credentials("origin", Some(TOKEN))
                .unwrap();
            client.fetch("origin", None).unwrap();
            git(work, &["reset", "--quiet", "--hard", "origin/main"]);
            git(work, &["remote", "set-url", "origin", &registered]);
            let client = GitClient::new(work).unwrap();
            client
                .ensure_remote_credentials("origin", Some(TOKEN))
                .unwrap();
            assert_eq!(
                client.stored_http_auth().unwrap().origin(),
                format!("{}/", redirector.base_url())
            );

            let fetch = client.fetch("origin", None);
            assert_refused("fetch", fetch.unwrap_err().to_string());
            let ls_remote = client.ls_remote_ref("origin", "main");
            assert_refused("ls-remote", ls_remote.unwrap_err().to_string());
            std::fs::write(work.join("b.txt"), "b\n").unwrap();
            git(work, &["add", "b.txt"]);
            git(work, &["commit", "--quiet", "-m", "next"]);
            let push = client.push("origin", "main");
            assert_refused("push", push.unwrap_err().to_string());
            assert_eq!(
                git(&remote.bare, &["rev-parse", "refs/heads/main"]),
                remote.tip,
                "{context}: nothing was pushed"
            );
        }
    }
}

/// A working-tree command that carries the token runs no local hook: a hook
/// would see the header in its environment. `git push` keeps its hooks (the
/// LFS upload above runs from pre-push). A commit carries no token, so its
/// hooks run, the same way whether or not the client holds one, and never
/// see the header.
#[cfg(unix)]
#[test]
fn token_bearing_working_tree_commands_run_no_local_hooks() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "--quiet", "--initial-branch", "main"]);
    git(&work, &["config", "user.name", "Fixture"]);
    git(&work, &["config", "user.email", "fixture@example.invalid"]);
    git(
        &work,
        &[
            "remote",
            "add",
            "origin",
            "https://git.invalid/acme/app.git",
        ],
    );
    let seen = tmp.path().join("hook-ran");
    for hook in ["pre-commit", "commit-msg", "post-commit", "post-checkout"] {
        let path = work.join(".git/hooks").join(hook);
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\necho ran >> '{0}'\nenv | grep -E 'GIT_CONFIG_(COUNT|KEY|VALUE)' >> '{0}'\nexit 0\n",
                seen.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let client = GitClient::new(&work).unwrap();
    client
        .ensure_remote_credentials("origin", Some(TOKEN))
        .unwrap();
    let auth = client.stored_http_auth();
    assert!(auth.is_some());
    let run = |args: &[&str], auth: Option<&GitHttpAuth>| {
        let output = build_git_cli_command(&work, args, auth).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let ran = || std::fs::read_to_string(&seen).unwrap_or_default();
    std::fs::write(work.join("a.txt"), "a\n").unwrap();
    run(&["add", "--all"], auth.as_ref());
    run(&["commit", "--quiet", "-m", "first"], auth.as_ref());
    // pre-commit, commit-msg and post-commit ran, with no header to see.
    assert_eq!(ran(), "ran\nran\nran\n");
    std::fs::remove_file(&seen).unwrap();
    run(&["checkout", "--quiet", "-B", "other"], auth.as_ref());
    run(&["reset", "--quiet", "--hard", "HEAD"], auth.as_ref());
    assert!(
        !seen.exists(),
        "a hook ran in a command that carries the token: {}",
        ran()
    );

    // GitClient's own commit runs the hooks with a token held, as it does
    // without one.
    std::fs::write(work.join("b.txt"), "b\n").unwrap();
    client
        .commit_via_cli(
            "second",
            "Fixture",
            "fixture@example.invalid",
            "Fixture",
            "fixture@example.invalid",
        )
        .unwrap();
    assert_eq!(ran(), "ran\nran\nran\n");
    std::fs::remove_file(&seen).unwrap();
    client.clear_http_auth_memory("origin").unwrap();
    assert!(client.stored_http_auth().is_none());
    std::fs::write(work.join("c.txt"), "c\n").unwrap();
    client
        .commit_via_cli(
            "third",
            "Fixture",
            "fixture@example.invalid",
            "Fixture",
            "fixture@example.invalid",
        )
        .unwrap();
    assert_eq!(ran(), "ran\nran\nran\n");
}
