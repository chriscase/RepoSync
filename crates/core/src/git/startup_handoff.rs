//! Process-local HTTP auth handoff after startup `clone_repo` (never persisted in `.git`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

static STARTUP_HTTP_AUTH: LazyLock<Mutex<HashMap<PathBuf, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn workdir_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Remember a clean HTTP token for `workdir` until credentials are cleared or re-resolved.
pub fn remember_startup_http_auth(workdir: &Path, token: &str) {
    if token.is_empty() {
        return;
    }
    STARTUP_HTTP_AUTH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(workdir_key(workdir), token.to_string());
}

/// Peek the startup handoff for `workdir` without consuming it.
pub fn peek_startup_http_auth(workdir: &Path) -> Option<String> {
    STARTUP_HTTP_AUTH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&workdir_key(workdir))
        .cloned()
}

/// Drop any startup handoff for `workdir`.
pub fn forget_startup_http_auth(workdir: &Path) {
    STARTUP_HTTP_AUTH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&workdir_key(workdir));
}

/// Drop every startup handoff for a workdir at or below `dir`.
///
/// For a pair's managed directory that is about to be deleted: the token
/// remembered for a checkout inside it must not outlive the pair, and a later
/// pair created at the same path must not inherit it. Call this while `dir`
/// still exists, so the path resolves the way the entries were recorded.
pub fn forget_startup_http_auth_under(dir: &Path) {
    let root = workdir_key(dir);
    STARTUP_HTTP_AUTH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|workdir, _| !workdir.starts_with(&root));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgetting_a_directory_drops_the_workdirs_inside_it_only() {
        let tmp = tempfile::tempdir().unwrap();
        let pair = tmp.path().join("repos/pair-1");
        let inside = pair.join("git-repo");
        let sibling = tmp.path().join("repos/pair-10/git-repo");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        remember_startup_http_auth(&inside, "inside-token");
        remember_startup_http_auth(&pair, "pair-token");
        remember_startup_http_auth(&sibling, "sibling-token");

        forget_startup_http_auth_under(&pair);

        assert!(peek_startup_http_auth(&inside).is_none());
        assert!(peek_startup_http_auth(&pair).is_none());
        assert_eq!(
            peek_startup_http_auth(&sibling).as_deref(),
            Some("sibling-token")
        );
        forget_startup_http_auth(&sibling);
    }
}
