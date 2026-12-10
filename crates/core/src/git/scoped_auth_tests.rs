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
    tip: String,
}

/// A private HTTP remote holding one commit on `main`, and an empty workdir
/// whose `origin` is `origin_url(server)`.
fn private_remote(origin_url: impl Fn(&AuthFixtureServer) -> String) -> Remote {
    let tmp = tempfile::tempdir().unwrap();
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
        project_root: &root,
        token: TOKEN,
        lfs_root: None,
        request_log: &tmp.path().join("requests.log"),
        accept_any_auth: false,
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
        project_root: other_root.path(),
        token: TOKEN,
        lfs_root: None,
        request_log: &other_root.path().join("requests.log"),
        accept_any_auth: true,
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

/// `git push` runs the Git LFS pre-push hook, which uploads to the LFS URL.
/// A committed `.lfsconfig` can point that URL at another host. The push
/// still authenticates to the pair's remote, and the other host receives no
/// Authorization header on any request.
#[test]
fn push_with_lfs_hook_and_lfsconfig_redirect_sends_no_authorization_to_the_other_host() {
    if !crate::lfs::git_lfs_available_for_test(
        "push_with_lfs_hook_and_lfsconfig_redirect_sends_no_authorization_to_the_other_host",
    ) {
        return;
    }
    let remote = private_remote(|server| format!("{}/repo.git", server.base_url()));
    let other_root = tempfile::tempdir().unwrap();
    let other_objects = other_root.path().join("lfs-objects");
    let other_http = other_root.path().join("http");
    std::fs::create_dir(&other_objects).unwrap();
    std::fs::create_dir(&other_http).unwrap();
    let other = AuthFixtureServer::start(AuthFixtureOptions {
        project_root: &other_http,
        token: TOKEN,
        lfs_root: Some(&other_objects),
        request_log: &other_root.path().join("requests.log"),
        accept_any_auth: true,
    });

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
    std::fs::write(
        work.join(".lfsconfig"),
        format!("[lfs]\n\turl = {}/elsewhere/info/lfs\n", other.base_url()),
    )
    .unwrap();
    let payload = b"an object the pre-push hook uploads\n";
    std::fs::write(work.join("asset.bin"), payload).unwrap();
    git(work, &["add", ".gitattributes", ".lfsconfig", "asset.bin"]);
    git(work, &["commit", "--quiet", "-m", "add an LFS asset"]);
    let tip = git(work, &["rev-parse", "HEAD"]);
    let oid = crate::lfs::parse_lfs_pointer(crate::lfs::create_lfs_pointer(payload).as_bytes())
        .unwrap()
        .oid;
    remote.server.clear_requests();

    client.push("origin", "main").unwrap();

    assert_eq!(git(&remote.bare, &["rev-parse", "refs/heads/main"]), tip);
    assert!(!remote.server.requests().contains("auth=missing"));
    let redirected = other.requests();
    assert!(
        redirected.contains("POST /elsewhere/info/lfs/objects/batch "),
        "the pre-push hook followed .lfsconfig to the other host: {redirected:?}"
    );
    assert!(
        !redirected.contains("header=present"),
        "the other host received an Authorization header: {redirected}"
    );
    assert_eq!(
        std::fs::read(other_objects.join(&oid)).unwrap(),
        payload,
        "the object was uploaded where .lfsconfig said, without the token"
    );
}

/// A working-tree command that carries the token runs no local hook: a hook
/// would see the header in its environment. `git push` keeps its hooks (the
/// LFS upload above runs from pre-push).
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
                "#!/bin/sh\nenv | grep GIT_CONFIG_VALUE >> '{}'\nexit 0\n",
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
    std::fs::write(work.join("a.txt"), "a\n").unwrap();
    run(&["add", "--all"], auth.as_ref());
    run(&["commit", "--quiet", "-m", "first"], auth.as_ref());
    run(&["checkout", "--quiet", "-B", "other"], auth.as_ref());
    assert!(
        !seen.exists(),
        "a hook ran with the token in its environment: {}",
        std::fs::read_to_string(&seen).unwrap_or_default()
    );

    // Without a token the hooks are left alone.
    std::fs::write(work.join("b.txt"), "b\n").unwrap();
    run(&["add", "--all"], None);
    run(&["commit", "--quiet", "-m", "second"], None);
    assert!(
        seen.exists(),
        "hooks still run for a command without the token"
    );
    assert_eq!(std::fs::read_to_string(&seen).unwrap().trim(), "");
}
