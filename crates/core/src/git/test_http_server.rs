//! Test support: the smart-HTTP Git fixture server
//! (`tests/fixtures/git_http_auth_server.py`), started on a port the server
//! picks itself.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// A running fixture server. Stopped when dropped.
pub(crate) struct AuthFixtureServer {
    child: Child,
    pub(crate) port: u16,
    pub(crate) request_log: PathBuf,
}

pub(crate) struct AuthFixtureOptions<'a> {
    /// Directory holding the bare repositories served.
    pub(crate) project_root: &'a Path,
    /// The token the server expects.
    pub(crate) token: &'a str,
    /// Directory of LFS objects, to serve Git LFS as well.
    pub(crate) lfs_root: Option<&'a Path>,
    /// One line per request is appended here.
    pub(crate) request_log: &'a Path,
    /// Ask for no credential: a host that is not the pair's remote and only
    /// records what it is sent.
    pub(crate) accept_any_auth: bool,
}

impl AuthFixtureServer {
    pub(crate) fn start(options: AuthFixtureOptions<'_>) -> Self {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/git_http_auth_server.py");
        let mut command = Command::new("python3");
        command
            .arg(script)
            .env("GIT_PROJECT_ROOT", options.project_root)
            .env("GIT_HTTP_REQUEST_LOG", options.request_log)
            .env("GIT_TEST_TOKEN", options.token)
            .env_remove("GIT_HTTP_PORT")
            .env_remove("GIT_LFS_OBJECT_ROOT")
            .env_remove("GIT_HTTP_ACCEPT_ANY_AUTH")
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(lfs_root) = options.lfs_root {
            command.env("GIT_LFS_OBJECT_ROOT", lfs_root);
        }
        if options.accept_any_auth {
            command.env("GIT_HTTP_ACCEPT_ANY_AUTH", "1");
        }
        let mut child = command.spawn().expect("spawn git http-auth server");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        // "listening on 127.0.0.1:<port> root=..."
        let port = line
            .strip_prefix("listening on 127.0.0.1:")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|port| port.parse::<u16>().ok());
        let Some(port) = port else {
            let _ = child.kill();
            let _ = child.wait();
            panic!("git http-auth server did not report its port: {line:?}");
        };
        Self {
            child,
            port,
            request_log: options.request_log.to_path_buf(),
        }
    }

    /// `http://127.0.0.1:<port>`
    pub(crate) fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The request log so far: one line per request,
    /// `<METHOD> <path> auth=<ok|missing> header=<present|absent> port=<port>`.
    pub(crate) fn requests(&self) -> String {
        std::fs::read_to_string(&self.request_log).unwrap_or_default()
    }

    pub(crate) fn clear_requests(&self) {
        std::fs::write(&self.request_log, "").unwrap();
    }
}

impl Drop for AuthFixtureServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
