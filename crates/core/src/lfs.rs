//! Git LFS utilities for personal branch mode.
//!
//! Provides:
//! - LFS pointer detection and parsing
//! - LFS pointer creation (for SVN→Git when files exceed the LFS threshold)
//! - `.gitattributes` management for LFS-tracked patterns
//! - Preflight check that `git lfs` CLI is available
//! - LFS pointer resolution via `git lfs smudge` (for Git→SVN)

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use tracing::{debug, info};

// ---------------------------------------------------------------------------
// LFS pointer format
// ---------------------------------------------------------------------------

/// Magic prefix of every Git LFS pointer file.
const LFS_POINTER_PREFIX: &str = "version https://git-lfs.github.com/spec/v1\n";

/// Parsed content of a Git LFS pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LfsPointer {
    /// The SHA-256 OID of the blob in LFS storage.
    pub oid: String,
    /// Size in bytes of the actual file content.
    pub size: u64,
}

/// Check whether `content` is a Git LFS pointer file.
///
/// A pointer file is a small text file (typically under 200 bytes) starting
/// with `version https://git-lfs.github.com/spec/v1`.
pub fn is_lfs_pointer(content: &[u8]) -> bool {
    // LFS pointers are always small text files.
    if content.len() > 512 {
        return false;
    }
    match std::str::from_utf8(content) {
        Ok(text) => text.starts_with(LFS_POINTER_PREFIX),
        Err(_) => false,
    }
}

/// Parse a Git LFS pointer from bytes.
///
/// Returns `None` if the content is not a valid pointer.
pub fn parse_lfs_pointer(content: &[u8]) -> Option<LfsPointer> {
    let text = std::str::from_utf8(content).ok()?;
    if !text.starts_with(LFS_POINTER_PREFIX) {
        return None;
    }

    let mut oid = None;
    let mut size = None;

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("oid sha256:") {
            oid = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("size ") {
            size = rest.trim().parse::<u64>().ok();
        }
    }

    Some(LfsPointer {
        oid: oid?,
        size: size?,
    })
}

/// Create a Git LFS pointer file for a blob of the given size.
///
/// The OID is computed as the SHA-256 of the content.
pub fn create_lfs_pointer(content: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(content);
    let hash = hasher.finalize();
    let oid = hex::encode(hash);

    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        oid,
        content.len()
    )
}

// ---------------------------------------------------------------------------
// Preflight
// ---------------------------------------------------------------------------

/// Check whether `git lfs` is installed and available on PATH.
///
/// Returns `Ok(version_string)` on success, `Err(message)` on failure.
pub fn preflight_check() -> Result<String, String> {
    match Command::new("git").args(["lfs", "version"]).output() {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
            debug!(version = %version, "git-lfs preflight passed");
            Ok(version)
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            Err(format!(
                "git lfs version failed (exit code {}): {}",
                output.status.code().unwrap_or(-1),
                stderr.trim()
            ))
        }
        Err(e) => Err(format!(
            "git lfs not found on PATH. Install git-lfs: https://git-lfs.com — {}",
            e
        )),
    }
}

// ---------------------------------------------------------------------------
// .gitattributes management
// ---------------------------------------------------------------------------

/// Marker under the destination `.git/` directory listing LFS patterns this
/// engine has applied. Copy and stale-remove both skip reserved `.git/`, so
/// an SVN export cannot plant the marker. Absent from the export, root
/// `.gitattributes` is rewritten to exactly these patterns.
pub(crate) const ENGINE_LFS_PATTERN_MARKER: &str = "reposync-lfs-patterns";

/// Canonical attribute text for one engine LFS pattern.
pub(crate) fn lfs_tracking_line(pattern: &str) -> String {
    format!("{pattern} filter=lfs diff=lfs merge=lfs -text")
}

fn is_single_line_pattern(pattern: &str) -> bool {
    !pattern.is_empty() && !pattern.contains(['\n', '\r', '\0'])
}

pub(crate) fn unlink_gitattributes_symlink(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::remove_file(path),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn git_metadata_dir(repo_root: &Path) -> Option<std::path::PathBuf> {
    let git_dir = repo_root.join(".git");
    let meta = std::fs::symlink_metadata(&git_dir).ok()?;
    if meta.is_dir() {
        Some(git_dir)
    } else {
        None
    }
}

fn read_engine_lfs_patterns(path: &Path) -> std::io::Result<Vec<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    }
    let text = std::fs::read_to_string(path)?;
    let mut patterns = Vec::new();
    for line in text.lines() {
        if !is_single_line_pattern(line) {
            continue;
        }
        if !patterns.iter().any(|existing| existing == line) {
            patterns.push(line.to_string());
        }
    }
    Ok(patterns)
}

fn record_engine_lfs_pattern(repo_root: &Path, pattern: &str) -> std::io::Result<()> {
    let Some(git_dir) = git_metadata_dir(repo_root) else {
        return Ok(());
    };
    let path = git_dir.join(ENGINE_LFS_PATTERN_MARKER);
    let mut patterns = read_engine_lfs_patterns(&path)?;
    if patterns.iter().any(|existing| existing == pattern) {
        return Ok(());
    }
    patterns.push(pattern.to_string());
    let mut body = String::new();
    for recorded in &patterns {
        body.push_str(recorded);
        body.push('\n');
    }
    if std::fs::symlink_metadata(&path)
        .map(|meta| !meta.file_type().is_file())
        .unwrap_or(false)
    {
        std::fs::remove_file(&path)?;
    }
    std::fs::write(path, body)
}

fn gitattributes_line_attributes(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let rest = if let Some(after_quotes) = quoted_attribute_pattern_rest(trimmed) {
        after_quotes
    } else {
        let idx = trimmed.find(|c: char| c.is_whitespace())?;
        &trimmed[idx..]
    };
    let attrs = rest.trim_start();
    if attrs.is_empty() {
        None
    } else {
        Some(attrs)
    }
}

/// Text after a leading C-style quoted pattern, not including the closing quote.
///
/// Git attributes splits an unquoted pattern at whitespace. A quoted pattern
/// may contain spaces, so the attribute list starts after the closing quote.
fn quoted_attribute_pattern_rest(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut index = 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => {
                index += 2;
                if index > bytes.len() {
                    return None;
                }
            }
            b'"' => return Some(&line[index + 1..]),
            _ => index += 1,
        }
    }
    None
}

fn gitattributes_line_has_exact_attribute(line: &str, attribute: &str) -> bool {
    gitattributes_line_attributes(line)
        .is_some_and(|attrs| attrs.split_whitespace().any(|token| token == attribute))
}

fn gitattributes_line_is_planted_filter(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return false;
    }
    gitattributes_line_attributes(trimmed).is_some_and(|attrs| {
        attrs
            .split_whitespace()
            .any(|token| token.starts_with("filter=") && token != "filter=lfs")
    })
}

/// Engine-owned LFS lines always carry the full tracking attribute set.
fn gitattributes_line_is_full_engine_lfs(line: &str) -> bool {
    let trimmed = line.trim();
    gitattributes_line_has_exact_attribute(trimmed, "filter=lfs")
        && gitattributes_line_has_exact_attribute(trimmed, "diff=lfs")
        && gitattributes_line_has_exact_attribute(trimmed, "merge=lfs")
        && gitattributes_line_has_exact_attribute(trimmed, "-text")
}

fn export_body_contains_line(export_body: &str, line: &str) -> bool {
    let trimmed = line.trim();
    export_body
        .lines()
        .any(|candidate| candidate.trim() == trimmed)
}

/// Destination-only bare `filter=lfs` rules (for example `* filter=lfs` without
/// the engine's `diff=lfs merge=lfs -text` bundle) are planted filter rules.
fn gitattributes_line_is_planted_dest_lfs(line: &str, export_body: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return false;
    }
    if !gitattributes_line_has_exact_attribute(trimmed, "filter=lfs") {
        return false;
    }
    if gitattributes_line_is_full_engine_lfs(trimmed) {
        return false;
    }
    !export_body_contains_line(export_body, trimmed)
}

fn push_gitattributes_line(lines: &mut Vec<String>, line: &str) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    if !lines.iter().any(|existing| existing == trimmed) {
        lines.push(trimmed.to_string());
    }
}

/// Merge export-shipped `.gitattributes` with engine LFS lines already on the
/// destination and, when `strip_planted` is set, lines recorded in
/// [`engine_gitattributes_body`].
///
/// Fail-closed rules when `strip_planted` is true:
/// - export lines always survive;
/// - destination-only planted `filter=` rules (including bare `* filter=lfs`)
///   are dropped;
/// - engine-recorded LFS lines from [`engine_gitattributes_body`] are merged in.
///
/// When `strip_planted` is false, legitimate destination engine LFS lines with
/// the full tracking attribute bundle may be kept alongside export lines.
pub(crate) fn merge_export_present_gitattributes(
    export_body: &str,
    dest_body: Option<&str>,
    engine_body: Option<&str>,
    strip_planted: bool,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in export_body.lines() {
        push_gitattributes_line(&mut lines, line);
    }

    if !strip_planted {
        if let Some(body) = dest_body {
            for line in body.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if gitattributes_line_has_exact_attribute(trimmed, "filter=lfs") {
                    push_gitattributes_line(&mut lines, trimmed);
                }
            }
        }
    }

    if strip_planted {
        if let Some(engine) = engine_body {
            for line in engine.lines() {
                push_gitattributes_line(&mut lines, line);
            }
        }
    }

    let mut body = String::new();
    for line in lines {
        body.push_str(&line);
        body.push('\n');
    }
    body
}

pub(crate) fn export_present_gitattributes_needs_strip(
    dest_was_symlink: bool,
    dest_body: Option<&str>,
    export_body: &str,
) -> bool {
    dest_was_symlink
        || dest_body
            .map(|body| {
                body.lines().any(|line| {
                    gitattributes_line_is_planted_filter(line)
                        || gitattributes_line_is_planted_dest_lfs(line, export_body)
                })
            })
            .unwrap_or(false)
}

/// `.gitattributes` body for LFS patterns recorded by [`ensure_lfs_tracked`].
///
/// `None` when this destination has no engine marker (no `.git/` directory,
/// or no patterns recorded). Callers must not treat an untracked
/// `.gitattributes` as engine-owned.
pub(crate) fn engine_gitattributes_body(repo_root: &Path) -> std::io::Result<Option<String>> {
    let Some(git_dir) = git_metadata_dir(repo_root) else {
        return Ok(None);
    };
    let patterns = read_engine_lfs_patterns(&git_dir.join(ENGINE_LFS_PATTERN_MARKER))?;
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut body = String::new();
    for pattern in patterns {
        body.push_str(&lfs_tracking_line(&pattern));
        body.push('\n');
    }
    Ok(Some(body))
}

/// Ensure that the given file extension or glob pattern is tracked by LFS
/// in the `.gitattributes` file at `repo_root`.
///
/// If the pattern is already present, this is a no-op. Otherwise, appends
/// the appropriate line. Returns `true` if a new line was added.
///
/// When `repo_root/.git` is a directory, the pattern is also recorded in
/// `.git/reposync-lfs-patterns`. Stale-remove uses that marker to keep only
/// engine-written LFS lines and to drop planted filter rules when the export
/// omits `.gitattributes`.
pub fn ensure_lfs_tracked(repo_root: &Path, pattern: &str) -> std::io::Result<bool> {
    if !is_single_line_pattern(pattern) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to record a .gitattributes LFS pattern that is empty or contains a newline",
        ));
    }
    record_engine_lfs_pattern(repo_root, pattern)?;

    let gitattr_path = repo_root.join(".gitattributes");
    let expected_line = lfs_tracking_line(pattern);

    // A planted symlink must not be followed: appending would write the LFS
    // line through to the target and leave the symlink in the work tree.
    unlink_gitattributes_symlink(&gitattr_path)?;

    // Read existing content through an O_NOFOLLOW fd so a swapped-in symlink is not followed.
    let existing = read_gitattributes_existing_nofollow(repo_root)?;

    // Check if already tracked. The pattern must end at the attribute
    // separator so `/model.bin` does not count as `/model.binary`.
    for line in existing.lines() {
        if attributes_line_tracks_pattern(line, pattern) {
            debug!(pattern, "LFS pattern already tracked in .gitattributes");
            return Ok(false);
        }
    }

    let mut body = existing;
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&expected_line);
    body.push('\n');
    crate::import::publish_repo_root_gitattributes(repo_root, &body)
        .map_err(|e| std::io::Error::other(format!("failed to publish .gitattributes: {e:#}")))?;

    info!(pattern, path = %gitattr_path.display(), "added LFS tracking to .gitattributes");
    Ok(true)
}

#[cfg(unix)]
fn open_repo_root_nofollow(repo_root: &Path) -> std::io::Result<std::os::unix::io::OwnedFd> {
    use std::ffi::CString;
    use std::os::unix::io::FromRawFd;
    use std::os::unix::prelude::OsStrExt;

    let root_c = CString::new(repo_root.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination path contains interior NUL byte",
        )
    })?;
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::os::unix::io::OwnedFd::from_raw_fd(root_fd) })
}

#[cfg(unix)]
fn gitattributes_stat_is_reg(st: &libc::stat) -> bool {
    (st.st_mode as libc::mode_t & libc::S_IFMT) == libc::S_IFREG
}

#[cfg(unix)]
fn read_gitattributes_existing_nofollow(repo_root: &Path) -> std::io::Result<String> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd};

    let root_owned = open_repo_root_nofollow(repo_root)?;
    let name = CString::new(".gitattributes").map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            ".gitattributes contains interior NUL byte",
        )
    })?;
    let read_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe {
        libc::openat(
            root_owned.as_raw_fd(),
            name.as_ptr(),
            read_flags,
            0 as libc::c_uint,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(String::new());
        }
        return Err(err);
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(fd);
        }
        return Err(err);
    }
    if !gitattributes_stat_is_reg(&st) {
        unsafe {
            libc::close(fd);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "refusing to read non-regular root .gitattributes",
        ));
    }
    if st.st_nlink > 1 {
        unsafe {
            libc::close(fd);
        }
        return Ok(String::new());
    }
    let current = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if current >= 0 && (current & libc::O_NONBLOCK) != 0 {
        let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, current & !libc::O_NONBLOCK) };
    }
    let owned = unsafe { std::os::unix::io::OwnedFd::from_raw_fd(fd) };
    let mut file = unsafe { std::fs::File::from_raw_fd(owned.into_raw_fd()) };
    let mut body = String::new();
    file.read_to_string(&mut body)?;
    Ok(body)
}

#[cfg(not(unix))]
fn read_gitattributes_existing_nofollow(repo_root: &Path) -> std::io::Result<String> {
    let gitattr_path = repo_root.join(".gitattributes");
    match std::fs::symlink_metadata(&gitattr_path) {
        Ok(meta) if meta.file_type().is_file() => std::fs::read_to_string(&gitattr_path),
        Ok(_) => Ok(String::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// Derive a `.gitattributes` pattern for a file path.
///
/// For example, `assets/model.bin` produces `*.bin` (extension-based).
/// If the file has no extension, the exact path is used.
///
/// Personal Mode does not use this for new tracking. The clean filter would
/// then convert every file of that extension. Use [`exact_lfs_pattern`].
pub fn pattern_for_path(rel_path: &str) -> String {
    if let Some(ext) = Path::new(rel_path).extension() {
        format!("*.{}", ext.to_string_lossy())
    } else {
        rel_path.to_string()
    }
}

/// Anchor one repository path so the LFS clean filter matches only that file.
///
/// The leading slash keeps a root file from matching the same name in a
/// subdirectory. Glob metacharacters are escaped for Git's pattern matcher.
/// A path that contains whitespace or a double quote is then wrapped in Git's
/// C-style double quotes. A backslash before a space is not a quoted pattern,
/// and Git would still split the line at that space.
pub fn exact_lfs_pattern(rel_path: &str) -> String {
    let mut pattern = String::from("/");
    for ch in rel_path.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    if pattern.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        quote_gitattributes_pattern(&pattern)
    } else {
        pattern
    }
}

/// C-style quoting used by Git attributes when a pattern contains whitespace
/// or a double quote. Glob escapes already in `pattern` are escaped again so
/// they survive unquoting.
fn quote_gitattributes_pattern(pattern: &str) -> String {
    let mut quoted = String::from("\"");
    for ch in pattern.chars() {
        match ch {
            '\\' | '"' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            '\t' => quoted.push_str("\\t"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

fn attributes_line_tracks_pattern(line: &str, pattern: &str) -> bool {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix(pattern) else {
        return false;
    };
    rest.starts_with(|ch: char| ch.is_whitespace()) && trimmed.contains("filter=lfs")
}

/// Replace the engine LFS marker with exactly the patterns selected by this copy.
///
/// Passing an empty list removes the marker. Stale-remove then drops engine
/// rules that no longer qualify, including after a file shrinks under the
/// threshold or LFS is disabled.
pub(crate) fn replace_engine_lfs_patterns(
    repo_root: &Path,
    patterns: &[String],
) -> std::io::Result<()> {
    for pattern in patterns {
        if !is_single_line_pattern(pattern) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to record a .gitattributes LFS pattern that is empty or contains a newline",
            ));
        }
    }
    let Some(git_dir) = git_metadata_dir(repo_root) else {
        return Ok(());
    };
    let path = git_dir.join(ENGINE_LFS_PATTERN_MARKER);
    if patterns.is_empty() {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() || meta.file_type().is_symlink() => {
                std::fs::remove_file(&path)?;
            }
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "engine LFS pattern marker is not a file",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        return Ok(());
    }
    let mut seen = Vec::new();
    let mut body = String::new();
    for pattern in patterns {
        if seen.iter().any(|existing| existing == pattern) {
            continue;
        }
        seen.push(pattern.clone());
        body.push_str(pattern);
        body.push('\n');
    }
    if std::fs::symlink_metadata(&path)
        .map(|meta| !meta.file_type().is_file())
        .unwrap_or(false)
    {
        std::fs::remove_file(&path)?;
    }
    std::fs::write(path, body)
}

// ---------------------------------------------------------------------------
// LFS pointer resolution (smudge)
// ---------------------------------------------------------------------------

/// Path to a locally stored LFS object for the given OID.
pub fn local_lfs_object_path(repo_root: &Path, oid: &str) -> PathBuf {
    repo_root
        .join(".git")
        .join("lfs")
        .join("objects")
        .join(&oid[..2.min(oid.len())])
        .join(&oid[2..4.min(oid.len())])
        .join(oid)
}

/// True when the OID is present in `.git/lfs/objects`.
pub fn local_lfs_object_available(repo_root: &Path, oid: &str) -> bool {
    if oid.len() != 64 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    local_lfs_object_path(repo_root, oid).is_file()
}

fn read_local_lfs_object(repo_root: &Path, oid: &str) -> Result<Vec<u8>, String> {
    let path = local_lfs_object_path(repo_root, oid);
    std::fs::read(&path).map_err(|e| {
        format!(
            "failed to read local LFS object {} at {}: {}",
            oid,
            path.display(),
            e
        )
    })
}

fn smudge_lfs_pointer(
    repo_root: &Path,
    pointer_content: &[u8],
    http_auth_token: Option<&str>,
    hooks: bool,
) -> Result<Vec<u8>, String> {
    // The smudge downloads the object from the remote, so it carries the
    // credential a fetch uses; the origin URL holds none. The header is
    // limited to the origin of the checkout's `origin` remote, and the LFS
    // endpoint is pinned to the one the checkout's Git configuration gives
    // (by default the origin's own): a committed `.lfsconfig` cannot move it.
    // Git LFS writes its hooks when it runs; a Team pair's checkout gets none
    // (see [`NO_HOOKS_GIT_OPTIONS`]).
    let args: Vec<&str> = if hooks {
        vec!["lfs", "smudge"]
    } else {
        git_args_without_hooks(&["lfs", "smudge"])
    };
    let mut command = crate::git::subprocess_auth::build_git_cli_command(
        repo_root,
        &args,
        crate::git::subprocess_auth::GitHttpAuth::for_workdir_origin(repo_root, http_auth_token)
            .as_ref(),
    );
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    command.env_remove("GIT_LFS_SKIP_SMUDGE");

    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to spawn git lfs smudge: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(pointer_content)
            .map_err(|e| format!("failed to write to git lfs smudge stdin: {}", e))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed to wait for git lfs smudge: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git lfs smudge failed (exit {}): {}",
            output.status.code().unwrap_or(-1),
            stderr.trim()
        ));
    }

    Ok(output.stdout)
}

/// Resolve an LFS pointer to the actual file content.
///
/// Prefers a locally cached object in `.git/lfs/objects`. Otherwise shells out
/// to `git lfs smudge` with `GIT_LFS_SKIP_SMUDGE` removed so smudge can run.
///
/// `http_auth_token` is the HTTP(S) Git token held for this checkout, if any;
/// the download is refused by a private remote without it.
///
/// Returns `Ok(content_bytes)` on success, `Err(message)` on failure.
pub fn resolve_lfs_pointer(
    repo_root: &Path,
    pointer_content: &[u8],
    http_auth_token: Option<&str>,
) -> Result<Vec<u8>, String> {
    let pointer = parse_lfs_pointer(pointer_content)
        .ok_or_else(|| "content is not a valid LFS pointer".to_string())?;

    if local_lfs_object_available(repo_root, &pointer.oid) {
        return read_local_lfs_object(repo_root, &pointer.oid);
    }

    let smudged = smudge_lfs_pointer(repo_root, pointer_content, http_auth_token, true)?;

    if smudged == pointer_content && !local_lfs_object_available(repo_root, &pointer.oid) {
        return Err(
            "git lfs smudge could not resolve LFS object (pointer unchanged and object missing)"
                .to_string(),
        );
    }

    Ok(smudged)
}

/// For tests that need the `git lfs` command: whether it is installed.
///
/// Without it the test is skipped, loudly: `SKIPPED` is printed and `false`
/// returned. Where the `CI` environment variable is set the test fails
/// instead, because CI installs git-lfs and a skip there would hide a test
/// that is meant to run.
#[doc(hidden)]
pub fn git_lfs_available_for_test(test: &str) -> bool {
    let installed = Command::new("git")
        .args(["lfs", "version"])
        .output()
        .is_ok_and(|output| output.status.success());
    if installed {
        return true;
    }
    if std::env::var_os("CI").is_some_and(|value| !value.is_empty()) {
        panic!(
            "{test}: `git lfs` is not installed, and CI is set. This test must run in CI: \
             install git-lfs (.github/workflows/ci.yml does) instead of skipping it."
        );
    }
    eprintln!("SKIPPED: {test}: `git lfs` is not installed, so the test cannot be run");
    false
}

/// Run `git lfs install` in a repository to set up the LFS hooks.
pub fn install_lfs_hooks(repo_root: &Path) -> Result<(), String> {
    let output = Command::new("git")
        .args(["lfs", "install", "--local"])
        .current_dir(repo_root)
        .output()
        .map_err(|e| format!("failed to run git lfs install: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git lfs install failed: {}", stderr.trim()));
    }

    info!(path = %repo_root.display(), "git lfs install completed");
    Ok(())
}

/// The repository has local Git LFS clean/smudge filters.
pub fn repo_lfs_ready(repo_root: &Path) -> Result<String, String> {
    if !repo_root.join(".git").exists() {
        return Err("git repository is not initialized".to_string());
    }
    let output = Command::new("git")
        .args(["config", "--local", "--get", "filter.lfs.clean"])
        .current_dir(repo_root)
        .output()
        .map_err(|e| format!("failed to read Git LFS filter config: {e}"))?;
    if !output.status.success() {
        return Err(
            "Git LFS filters are not installed in this repository. Run: git lfs install --local"
                .to_string(),
        );
    }
    let clean = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if clean.is_empty() {
        return Err("Git LFS clean filter is empty. Run: git lfs install --local".to_string());
    }
    Ok(clean)
}

/// The named commit stores each path as an LFS pointer with a local object.
pub fn require_committed_lfs_pointers(
    repo_root: &Path,
    sha: &str,
    paths: &[String],
) -> Result<(), String> {
    for path in paths {
        let spec = format!("{sha}:{path}");
        let output = Command::new("git")
            .args(["cat-file", "-p", &spec])
            .current_dir(repo_root)
            .output()
            .map_err(|e| format!("failed to read committed blob {spec}: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "committed blob {spec} is missing: {}",
                stderr.trim()
            ));
        }
        let pointer = parse_lfs_pointer(&output.stdout).ok_or_else(|| {
            format!("{path} was committed as a regular blob, not a Git LFS pointer")
        })?;
        if !local_lfs_object_available(repo_root, &pointer.oid) {
            return Err(format!(
                "LFS object {} for {path} is missing from local storage",
                pointer.oid
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Team mode: readiness, verified hydration, upload
// ---------------------------------------------------------------------------

/// The largest LFS object a Team pair carries from Git to SVN.
///
/// The object is held in memory while its revision is prepared, as every
/// other file of the commit is. A pointer that declares more is held with
/// `lfs_object_too_large` before anything is downloaded.
pub const TEAM_LFS_OBJECT_MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// What the operator is told when the `git lfs` command cannot be run.
pub const LFS_UNAVAILABLE_ADVICE: &str = "Install git-lfs on the RepoSync host (Debian or Ubuntu: `apt-get install git-lfs`; other systems: https://git-lfs.com) so that `git lfs version` works for the user RepoSync runs as. The pair retries on its next cycle";

/// Git options that switch the Git LFS filter off for one command.
///
/// THE INVARIANT OF A TEAM PAIR'S CHECKOUT. No Git command the engine runs
/// in the pair's checkout (the "bridge") turns a Git LFS pointer into its
/// object. Every engine command that writes working-tree files (`git reset`,
/// and any `git checkout` added later) is built with these options, so that:
///
/// * the command never contacts the LFS server, never downloads anything and
///   cannot fail or stop half way because of an object, whatever the blob
///   holds and whatever Git LFS itself would make of it;
/// * a file under an LFS rule is written as the exact bytes of its blob. The
///   working tree then holds, for such a path, either those bytes (after an
///   engine reset or the library's clone) or the object's own bytes (after an
///   SVN revision was written there, or after an import that smudged);
/// * the bytes SVN receives never come from the working tree. They are read
///   from the commit's blob, and a pointer is replaced by its object only by
///   [`hydrate_verified_lfs_pointer`], explicitly, bounded by the size cap
///   and proven against the pointer's `oid` and `size`.
///
/// Commands that only read the working tree or stage from it (`git status`,
/// `git add`) run with the checkout's own filters: `git add` must turn an SVN
/// file under an LFS rule into its pointer, and the clean filter only hashes
/// and stores locally. `git status` reports both working-tree forms above as
/// unchanged, because the clean filter returns pointer text as it is and
/// turns the object's bytes into the pointer. Where the clean filter would
/// rewrite the blob itself (a file stored whole under an LFS rule, or pointer
/// text padded beyond what Git LFS reads), Git may report the untouched file
/// as modified; [`status_is_only_stored_bytes`] recognises that, as it does
/// for a line-ending rule over a file stored with other line endings, without
/// running any filter.
///
/// Why these three settings and not `GIT_LFS_SKIP_SMUDGE` or Git LFS's
/// `--skip` filters: in skip mode Git LFS writes the pointer re-encoded in
/// its own form, which differs from a blob that holds any other form, and
/// the outcome would depend on the installed Git LFS. An empty
/// `filter.lfs.process` makes Git run neither direction of the filter for
/// the command, so the bytes written are the blob's. `filter.lfs.required`
/// must then be false, or Git refuses to write the file at all.
pub const NO_LFS_SMUDGE_GIT_OPTIONS: [&str; 6] = [
    "-c",
    "filter.lfs.smudge=",
    "-c",
    "filter.lfs.process=",
    "-c",
    "filter.lfs.required=false",
];

/// Git options with which no local hook runs and Git LFS writes none.
///
/// Git LFS installs its four hooks (pre-push, post-checkout, post-commit,
/// post-merge) whenever it runs in a repository, also as the clean filter of a
/// `git add` or a `git status`, and writes them to `core.hooksPath` when that
/// is set: a directory that may be shared by every pair on the host. A Team
/// pair needs none of them (it uploads its objects itself and its push runs no
/// hook), so every engine command in the pair's checkout that can start Git LFS
/// carries these options: with a hooks path under which no file can exist, Git
/// LFS writes nothing and Git runs nothing.
pub const NO_HOOKS_GIT_OPTIONS: [&str; 2] = [
    "-c",
    if cfg!(windows) {
        "core.hooksPath=NUL"
    } else {
        "core.hooksPath=/dev/null"
    },
];

/// `args` for `git`, preceded by [`NO_HOOKS_GIT_OPTIONS`].
pub fn git_args_without_hooks<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut all: Vec<&'a str> = NO_HOOKS_GIT_OPTIONS.to_vec();
    all.extend_from_slice(args);
    all
}

/// `args` for `git`, preceded by [`NO_LFS_SMUDGE_GIT_OPTIONS`].
pub fn git_args_without_lfs_smudge<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut all: Vec<&'a str> = NO_LFS_SMUDGE_GIT_OPTIONS.to_vec();
    all.extend_from_slice(args);
    all
}

/// Whether the `git lfs` command runs: `git lfs version` answers. `Err` carries
/// the reason in words. `search_path`, when given, replaces `PATH` for the probe.
fn git_lfs_runs(repo_root: &Path, search_path: Option<&std::ffi::OsStr>) -> Result<(), String> {
    let mut probe = Command::new("git");
    probe.args(["lfs", "version"]).current_dir(repo_root);
    if let Some(path) = search_path {
        probe.env("PATH", path);
    }
    match probe.output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(format!(
            "`git lfs version` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(error) => Err(format!("`git lfs version` could not be run: {error}")),
    }
}

/// Make sure Git LFS can be used in the checkout at `repo_root`.
///
/// `git lfs version` must run, and the checkout must have its own LFS
/// clean and smudge filters, which are added when they are missing. Only the
/// filters are configured (`git lfs install --local --skip-repo`, or the same
/// four settings written directly when that fails): no hook is written, here
/// or in a shared `core.hooksPath` directory. A Team pair uploads its objects
/// itself before each push and pushes without hooks. `Err` carries the reason
/// in words. Nothing else is changed.
///
/// `search_path`, when given, replaces `PATH` for the `git lfs version`
/// probe alone.
pub fn ensure_bridge_lfs(
    repo_root: &Path,
    search_path: Option<&std::ffi::OsStr>,
) -> Result<(), String> {
    git_lfs_runs(repo_root, search_path)?;
    if repo_lfs_ready(repo_root).is_ok() {
        return Ok(());
    }
    // `--skip-repo` leaves the repository's hooks alone: plain `git lfs
    // install --local` writes four hooks, into a shared `core.hooksPath`
    // directory when one is configured, where they would run for every pair.
    let installed = Command::new("git")
        .args(NO_HOOKS_GIT_OPTIONS)
        .args(["lfs", "install", "--local", "--skip-repo"])
        .current_dir(repo_root)
        .output()
        .map_err(|error| format!("git lfs install could not be run: {error}"))
        .and_then(|output| {
            if output.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "git lfs install failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ))
            }
        });
    if installed.is_err() || repo_lfs_ready(repo_root).is_err() {
        let install = installed
            .err()
            .unwrap_or_else(|| "git lfs install left the checkout without filters".to_string());
        info!(path = %repo_root.display(), reason = %install, "git lfs install did not configure the filters; writing them directly");
        for (key, value) in [
            ("filter.lfs.clean", "git-lfs clean -- %f"),
            ("filter.lfs.smudge", "git-lfs smudge -- %f"),
            ("filter.lfs.process", "git-lfs filter-process"),
            ("filter.lfs.required", "true"),
        ] {
            let output = Command::new("git")
                .args(["config", "--local", key, value])
                .current_dir(repo_root)
                .output()
                .map_err(|error| format!("{install}; git config could not be run: {error}"))?;
            if !output.status.success() {
                return Err(format!(
                    "{install}; the Git LFS filters could not be configured either: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
        }
    }
    repo_lfs_ready(repo_root).map(|_| ())
}

/// The three `version` lines Git LFS accepts at the head of a pointer: the
/// current one and the two from before its public release.
const LFS_POINTER_VERSION_LINES: [&[u8]; 3] = [
    b"version https://git-lfs.github.com/spec/v1",
    b"version https://hawser.github.com/spec/v1",
    b"version http://git-media.io/v/2",
];

/// How many leading bytes of a blob Git LFS reads to decide whether the blob
/// is a pointer.
const LFS_POINTER_DECISION_BYTES: usize = 1024;

/// Whether `content` begins with one of the `version` lines of a Git LFS
/// pointer. Text that does is never written to SVN from a path with a filter
/// unless it is a complete pointer whose object was proven.
pub fn begins_like_lfs_pointer(content: &[u8]) -> bool {
    LFS_POINTER_VERSION_LINES
        .iter()
        .any(|line| content.starts_with(line))
}

/// Whether Git LFS could read `content` as a pointer at all.
///
/// This is the first test Git LFS itself applies, and nothing more: one of
/// the words `git-media`, `hawser` or `git-lfs` appears in the bytes it reads.
/// `false` means Git LFS passes the blob through unchanged under any rule.
/// `true` decides nothing: [`git_lfs_reads_as_pointer`] asks Git LFS.
pub fn may_be_lfs_pointer(content: &[u8]) -> bool {
    let head = &content[..content.len().min(LFS_POINTER_DECISION_BYTES)];
    [&b"git-media"[..], b"hawser", b"git-lfs"]
        .iter()
        .any(|word| head.windows(word.len()).any(|window| window == *word))
}

/// Whether Git LFS itself reads `content` as a pointer, that is, whether its
/// smudge filter would replace a blob with these bytes by an object.
///
/// The answer is Git LFS's own (`git lfs pointer --check`), not a copy of its
/// parser: it accepts forms this crate does not treat as pointers (the
/// pre-release `version` lines, a missing final newline, carriage returns,
/// blank lines, a size written with leading zeros, extension lines). The same
/// leading bytes Git LFS's filter reads are given to it. An empty blob is not
/// a pointer to anything.
///
/// Nothing is installed or changed in the repository. `Err` when Git LFS
/// cannot be asked; `search_path`, when given, replaces `PATH` for the probe
/// that finds that out.
pub fn git_lfs_reads_as_pointer(
    repo_root: &Path,
    content: &[u8],
    search_path: Option<&std::ffi::OsStr>,
) -> Result<bool, String> {
    if content.is_empty() || !may_be_lfs_pointer(content) {
        return Ok(false);
    }
    // Without the command, `git lfs pointer` exits 1 like "not a pointer".
    git_lfs_runs(repo_root, search_path)?;
    let head = &content[..content.len().min(LFS_POINTER_DECISION_BYTES)];
    let mut file = tempfile::NamedTempFile::new()
        .map_err(|error| format!("a temporary file could not be created: {error}"))?;
    file.write_all(head)
        .and_then(|()| file.flush())
        .map_err(|error| format!("a temporary file could not be written: {error}"))?;
    let output = Command::new("git")
        .args(NO_HOOKS_GIT_OPTIONS)
        .args(["lfs", "pointer", "--check", "--file"])
        .arg(file.path())
        .current_dir(repo_root)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("`git lfs pointer --check` could not be run: {error}"))?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        other => Err(format!(
            "`git lfs pointer --check` ended with {other:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// The pointer `content` is, when it is exactly the text Git LFS writes for an
/// object: the version line, a lower-case SHA-256 `oid` and a `size`, and
/// nothing else. A pointer that is cut short, carries other lines or names an
/// `oid` of another form is not one.
pub fn canonical_lfs_pointer(content: &[u8]) -> Option<LfsPointer> {
    if content.len() > 512 {
        return None;
    }
    let pointer = parse_lfs_pointer(content)?;
    if pointer.oid.len() != 64
        || !pointer
            .oid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let canonical = format!(
        "{LFS_POINTER_PREFIX}oid sha256:{}\nsize {}\n",
        pointer.oid, pointer.size
    );
    (content == canonical.as_bytes()).then_some(pointer)
}

/// Why the object of an LFS pointer could not be given to SVN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LfsHydrateError {
    /// The object could not be obtained from the local store or the remote.
    Missing(String),
    /// Bytes were obtained and are not the ones the pointer names.
    Mismatch(String),
    /// The pointer declares more than [`TEAM_LFS_OBJECT_MAX_BYTES`].
    TooLarge { size: u64, max: u64 },
}

fn object_matches_pointer(bytes: &[u8], pointer: &LfsPointer) -> Result<(), String> {
    use sha2::Digest;
    if bytes.len() as u64 != pointer.size {
        return Err(format!(
            "the object is {} bytes and the pointer says {}",
            bytes.len(),
            pointer.size
        ));
    }
    let oid = hex::encode(sha2::Sha256::digest(bytes));
    if oid != pointer.oid {
        return Err(format!(
            "the object's SHA-256 is {oid} and the pointer says {}",
            pointer.oid
        ));
    }
    Ok(())
}

/// The bytes an LFS pointer stands for, proven against the pointer.
///
/// The object is read from the checkout's local store or downloaded from the
/// remote with `git lfs smudge`. Either way its length and SHA-256 must be
/// the pointer's `size` and `oid` before it is returned: a local copy is not
/// trusted unread, and one that does not match is removed and fetched again.
/// The remote and the Git history are only read.
pub fn hydrate_verified_lfs_pointer(
    repo_root: &Path,
    pointer_content: &[u8],
    http_auth_token: Option<&str>,
    max_bytes: u64,
) -> Result<Vec<u8>, LfsHydrateError> {
    let pointer = canonical_lfs_pointer(pointer_content).ok_or_else(|| {
        LfsHydrateError::Mismatch("the blob is not a complete Git LFS pointer".to_string())
    })?;
    if pointer.size > max_bytes {
        return Err(LfsHydrateError::TooLarge {
            size: pointer.size,
            max: max_bytes,
        });
    }
    if local_lfs_object_available(repo_root, &pointer.oid) {
        let path = local_lfs_object_path(repo_root, &pointer.oid);
        let usable = std::fs::metadata(&path).is_ok_and(|meta| meta.len() == pointer.size);
        if usable {
            if let Ok(bytes) = std::fs::read(&path) {
                if object_matches_pointer(&bytes, &pointer).is_ok() {
                    return Ok(bytes);
                }
            }
        }
        // A damaged cache entry would be served again by the smudge below.
        info!(oid = %pointer.oid, "removing a local LFS object that does not match its name");
        std::fs::remove_file(&path).map_err(|error| {
            LfsHydrateError::Mismatch(format!(
                "the local copy of the object is damaged and could not be removed: {error}"
            ))
        })?;
    }
    let smudged = smudge_lfs_pointer(repo_root, pointer_content, http_auth_token, false)
        .map_err(LfsHydrateError::Missing)?;
    if smudged == pointer_content {
        return Err(LfsHydrateError::Missing(
            "git lfs smudge returned the pointer itself: the object was not downloaded".to_string(),
        ));
    }
    object_matches_pointer(&smudged, &pointer).map_err(LfsHydrateError::Mismatch)?;
    Ok(smudged)
}

/// Upload the named LFS objects from the checkout's local store to `remote`.
///
/// Runs `git lfs push --object-id`, which asks the server which of the
/// objects it lacks and uploads those. Repeating it uploads nothing. The
/// command carries the pair's token, limited to the remote's origin, with the
/// LFS endpoint pinned as for every other command.
pub fn push_lfs_objects(
    repo_root: &Path,
    remote: &str,
    oids: &[String],
    http_auth_token: Option<&str>,
) -> Result<(), String> {
    if oids.is_empty() {
        return Ok(());
    }
    let mut args = git_args_without_hooks(&["lfs", "push", "--object-id", remote]);
    args.extend(oids.iter().map(String::as_str));
    let mut command = crate::git::subprocess_auth::build_git_cli_command(
        repo_root,
        &args,
        crate::git::subprocess_auth::GitHttpAuth::for_workdir_push_remote(
            repo_root,
            remote,
            http_auth_token,
        )
        .as_ref(),
    );
    let output = command
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("git lfs push could not be run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git lfs push failed (exit {}): {}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// The value of the `filter` attribute for each path, read from the checkout
/// at `repo_root` (its working-tree attribute files). A path with no such
/// attribute is left out.
pub fn checkout_filter_attributes(
    repo_root: &Path,
    paths: &[String],
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let mut filters = std::collections::BTreeMap::new();
    if paths.is_empty() {
        return Ok(filters);
    }
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let mut stdin = tempfile::tempfile().map_err(|error| error.to_string())?;
    stdin
        .write_all(&input)
        .and_then(|()| std::io::Seek::rewind(&mut stdin))
        .map_err(|error| error.to_string())?;
    let output = Command::new("git")
        .args(["check-attr", "-z", "--stdin", "filter"])
        .current_dir(repo_root)
        .stdin(std::process::Stdio::from(stdin))
        .output()
        .map_err(|error| format!("git check-attr could not be run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git check-attr failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let fields: Vec<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
    if fields.len() % 3 != 1 || fields.len() / 3 != paths.len() {
        return Err("git check-attr gave an incomplete answer".to_string());
    }
    for (record, path) in fields.as_chunks::<3>().0.iter().zip(paths) {
        if record[0] != path.as_bytes() || record[1] != b"filter" {
            return Err("git check-attr answered for another path".to_string());
        }
        let value = String::from_utf8_lossy(record[2]).into_owned();
        if value != "unspecified" {
            filters.insert(path.clone(), value);
        }
    }
    Ok(filters)
}

/// Whether everything `git status --porcelain -z` reports in the checkout at
/// `repo_root` is a tracked file that holds exactly its committed bytes.
///
/// `git status` compares a working file with its blob through the
/// conversions the path's attributes ask for (a Git LFS or other clean
/// filter, a `text` or `eol` rule, `core.autocrlf`). When a rule comes into
/// force over a file that was stored without it, the conversion's output is
/// not the blob: a file Git stores whole under an LFS rule, pointer text of a
/// form the clean filter rewrites, a file stored with CRLF under a later
/// `eol=lf` rule. Git then reports the file as modified in every checkout,
/// although nobody changed it, and whether it does so in this checkout
/// depends on what its stat cache happens to hold (an entry written in the
/// same second as the index is compared by content, an older one is not).
///
/// Such an entry is not a local change, and this is decided from the bytes
/// alone, without running any filter and whatever the stat cache holds: the
/// entry is ` M` (the index holds what `HEAD` holds), and the working file is
/// a regular file holding exactly the bytes of the committed blob with the
/// committed executable bit. A file with any other byte, another executable
/// bit, a staged change, an untracked file, a deletion or a type change
/// makes this `false`.
pub fn status_is_only_stored_bytes(repo_root: &Path, status_z: &[u8]) -> bool {
    let mut paths = Vec::new();
    for entry in status_z.split(|byte| *byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let Some(path) = entry.strip_prefix(b" M ") else {
            return false;
        };
        let Ok(path) = std::str::from_utf8(path) else {
            return false;
        };
        paths.push(path.to_string());
    }
    if paths.is_empty() {
        return false;
    }
    let Ok(repo) = git2::Repository::open(repo_root) else {
        return false;
    };
    let Ok(tree) = repo.head().and_then(|head| head.peel_to_tree()) else {
        return false;
    };
    // Where the checkout cannot hold the executable bit Git does not compare it.
    let compares_mode = repo
        .config()
        .and_then(|config| config.get_bool("core.fileMode"))
        .unwrap_or(true);
    paths.iter().all(|path| {
        let Ok(entry) = tree.get_path(Path::new(path)) else {
            return false;
        };
        if !matches!(entry.filemode(), 0o100644 | 0o100755) {
            return false;
        }
        let Ok(blob) = repo.find_blob(entry.id()) else {
            return false;
        };
        let file = repo_root.join(path);
        let Ok(meta) = std::fs::symlink_metadata(&file) else {
            return false;
        };
        if !meta.is_file() || meta.len() != blob.content().len() as u64 {
            return false;
        }
        #[cfg(unix)]
        if compares_mode {
            use std::os::unix::fs::PermissionsExt;
            let executable = meta.permissions().mode() & 0o100 != 0;
            if executable != (entry.filemode() == 0o100755) {
                return false;
            }
        }
        #[cfg(not(unix))]
        let _ = compares_mode;
        std::fs::read(&file).is_ok_and(|bytes| bytes == blob.content())
    })
}

/// Store a large file as an LFS object and return the pointer content.
///
/// Uses `git lfs clean` to convert file content into an LFS pointer and
/// store the object locally.
pub fn store_lfs_object(repo_root: &Path, content: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = Command::new("git")
        .args(["lfs", "clean"])
        .current_dir(repo_root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git lfs clean: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(content)
            .map_err(|e| format!("failed to write to git lfs clean stdin: {}", e))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed to wait for git lfs clean: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git lfs clean failed: {}", stderr.trim()));
    }

    Ok(output.stdout)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_lfs_pointer_valid() {
        let pointer =
            b"version https://git-lfs.github.com/spec/v1\noid sha256:abc123def456\nsize 12345\n";
        assert!(is_lfs_pointer(pointer));
    }

    #[test]
    fn test_is_lfs_pointer_too_large() {
        let mut large = Vec::from(&b"version https://git-lfs.github.com/spec/v1\n"[..]);
        large.extend(vec![b'x'; 600]);
        assert!(!is_lfs_pointer(&large));
    }

    #[test]
    fn test_is_lfs_pointer_binary() {
        let binary = vec![0xFF, 0xFE, 0x00, 0x01];
        assert!(!is_lfs_pointer(&binary));
    }

    #[test]
    fn test_is_lfs_pointer_regular_file() {
        let content = b"fn main() { println!(\"hello\"); }";
        assert!(!is_lfs_pointer(content));
    }

    #[test]
    fn test_parse_lfs_pointer_valid() {
        let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";
        let parsed = parse_lfs_pointer(pointer.as_bytes()).unwrap();
        assert_eq!(
            parsed.oid,
            "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393"
        );
        assert_eq!(parsed.size, 12345);
    }

    #[test]
    fn test_parse_lfs_pointer_invalid() {
        let content = b"not a pointer";
        assert!(parse_lfs_pointer(content).is_none());
    }

    #[test]
    fn test_parse_lfs_pointer_incomplete() {
        let pointer = b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\n";
        // Missing size line.
        assert!(parse_lfs_pointer(pointer).is_none());
    }

    #[test]
    fn test_create_lfs_pointer() {
        let content = b"hello world";
        let pointer = create_lfs_pointer(content);
        assert!(pointer.starts_with("version https://git-lfs.github.com/spec/v1\n"));
        assert!(pointer.contains("oid sha256:"));
        assert!(pointer.contains(&format!("size {}", content.len())));

        // Parse it back.
        let parsed = parse_lfs_pointer(pointer.as_bytes()).unwrap();
        assert_eq!(parsed.size, content.len() as u64);
    }

    #[test]
    fn test_create_and_parse_roundtrip() {
        let content = b"some binary data \x00\x01\x02\x03";
        let pointer = create_lfs_pointer(content);
        let parsed = parse_lfs_pointer(pointer.as_bytes()).unwrap();
        assert_eq!(parsed.size, content.len() as u64);
        // OID should be deterministic.
        let pointer2 = create_lfs_pointer(content);
        assert_eq!(pointer, pointer2);
    }

    #[test]
    fn test_pattern_for_path_with_extension() {
        assert_eq!(pattern_for_path("assets/model.bin"), "*.bin");
        assert_eq!(pattern_for_path("images/photo.png"), "*.png");
        assert_eq!(pattern_for_path("deep/nested/file.tar.gz"), "*.gz");
    }

    #[test]
    fn test_pattern_for_path_without_extension() {
        assert_eq!(pattern_for_path("Makefile"), "Makefile");
        assert_eq!(pattern_for_path("scripts/build"), "scripts/build");
    }

    #[test]
    fn test_exact_lfs_pattern_does_not_broaden_by_extension() {
        assert_eq!(exact_lfs_pattern("large.bin"), "/large.bin");
        assert_eq!(exact_lfs_pattern("models/large.bin"), "/models/large.bin");
        assert_eq!(exact_lfs_pattern("my file.bin"), "\"/my file.bin\"");
        assert_eq!(exact_lfs_pattern("glob*.bin"), "/glob\\*.bin");
        assert_eq!(exact_lfs_pattern("both *.bin"), "\"/both \\\\*.bin\"");
        assert_ne!(
            exact_lfs_pattern("large.bin"),
            pattern_for_path("large.bin")
        );
    }

    #[test]
    fn test_quoted_engine_line_is_still_a_full_lfs_rule() {
        let line = "\"/my file.bin\" filter=lfs diff=lfs merge=lfs -text";
        assert!(gitattributes_line_is_full_engine_lfs(line));
    }

    #[test]
    fn test_exact_lfs_pattern_matches_only_the_selected_path() {
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", dir.path().to_str().unwrap()])
            .status()
            .unwrap();
        let selected = [
            "my file.bin",
            "tab\tname.bin",
            "quote\"name.bin",
            "back\\slash.bin",
            "glob*.bin",
        ];
        let nearby = [
            "near file.bin",
            "tab\tother.bin",
            "quoteXname.bin",
            "backXslash.bin",
            "globX.bin",
        ];
        for name in selected.iter().chain(nearby.iter()) {
            let path = dir.path().join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, b"x").unwrap();
        }
        let mut body = String::new();
        for name in &selected {
            body.push_str(&lfs_tracking_line(&exact_lfs_pattern(name)));
            body.push('\n');
        }
        std::fs::write(dir.path().join(".gitattributes"), body).unwrap();
        for name in &selected {
            let value = git_check_attr_filter(dir.path(), name);
            assert_eq!(value, "lfs", "{name} must be selected, got {value}");
        }
        for name in &nearby {
            let value = git_check_attr_filter(dir.path(), name);
            assert_eq!(
                value, "unspecified",
                "{name} must stay unselected, got {value}"
            );
        }
    }

    fn git_check_attr_filter(repo: &std::path::Path, path: &str) -> String {
        let output = std::process::Command::new("git")
            .args(["check-attr", "filter", "--", path])
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git check-attr failed for {path}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        text.rsplit(':').next().unwrap_or("").trim().to_string()
    }

    #[test]
    fn test_replace_engine_lfs_patterns_drops_previous_rules() {
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", dir.path().to_str().unwrap()])
            .status()
            .unwrap();
        ensure_lfs_tracked(dir.path(), "*.bin").unwrap();
        replace_engine_lfs_patterns(dir.path(), &["/large.bin".to_string()]).unwrap();
        let marker =
            std::fs::read_to_string(dir.path().join(".git").join(ENGINE_LFS_PATTERN_MARKER))
                .unwrap();
        assert_eq!(marker, "/large.bin\n");
        replace_engine_lfs_patterns(dir.path(), &[]).unwrap();
        assert!(!dir
            .path()
            .join(".git")
            .join(ENGINE_LFS_PATTERN_MARKER)
            .exists());
    }

    #[test]
    fn test_ensure_lfs_tracked_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let added = ensure_lfs_tracked(dir.path(), "*.bin").unwrap();
        assert!(added);

        let content = std::fs::read_to_string(dir.path().join(".gitattributes")).unwrap();
        assert!(content.contains("*.bin filter=lfs diff=lfs merge=lfs -text"));
    }

    #[test]
    fn test_ensure_lfs_tracked_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ensure_lfs_tracked(dir.path(), "*.bin").unwrap());
        assert!(!ensure_lfs_tracked(dir.path(), "*.bin").unwrap());

        let content = std::fs::read_to_string(dir.path().join(".gitattributes")).unwrap();
        // Should only appear once.
        assert_eq!(content.matches("*.bin filter=lfs").count(), 1);
    }

    #[test]
    fn test_ensure_lfs_tracked_multiple_patterns() {
        let dir = tempfile::tempdir().unwrap();
        ensure_lfs_tracked(dir.path(), "*.bin").unwrap();
        ensure_lfs_tracked(dir.path(), "*.psd").unwrap();

        let content = std::fs::read_to_string(dir.path().join(".gitattributes")).unwrap();
        assert!(content.contains("*.bin filter=lfs"));
        assert!(content.contains("*.psd filter=lfs"));
    }

    #[test]
    fn test_ensure_lfs_tracked_records_pattern_in_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert!(ensure_lfs_tracked(dir.path(), "*.bin").unwrap());
        assert!(!ensure_lfs_tracked(dir.path(), "*.bin").unwrap());
        let marker =
            std::fs::read_to_string(dir.path().join(".git").join(ENGINE_LFS_PATTERN_MARKER))
                .unwrap();
        assert_eq!(marker, "*.bin\n");
        let body = engine_gitattributes_body(dir.path()).unwrap().unwrap();
        assert_eq!(body, "*.bin filter=lfs diff=lfs merge=lfs -text\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".gitattributes")).unwrap(),
            body
        );
    }

    #[test]
    fn test_ensure_lfs_tracked_skips_marker_without_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        ensure_lfs_tracked(dir.path(), "*.bin").unwrap();
        assert!(engine_gitattributes_body(dir.path()).unwrap().is_none());
        assert!(!dir.path().join(".git").exists());
    }

    #[test]
    fn test_ensure_lfs_tracked_replaces_hardlink_without_mutating_alias() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let outside = dir.path().join("outside-attrs");
        std::fs::write(&outside, "* filter=evil\n").unwrap();
        std::fs::hard_link(&outside, dir.path().join(".gitattributes")).unwrap();

        assert!(ensure_lfs_tracked(dir.path(), "*.bin").unwrap());

        let meta = std::fs::symlink_metadata(dir.path().join(".gitattributes")).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".gitattributes")).unwrap(),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n"
        );
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "* filter=evil\n",
            "must not append through a planted destination hardlink"
        );
    }

    #[test]
    fn test_ensure_lfs_tracked_replaces_symlink_without_following() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let outside = dir.path().join("outside-attrs");
        std::fs::write(&outside, "* filter=evil\n").unwrap();
        std::os::unix::fs::symlink(&outside, dir.path().join(".gitattributes")).unwrap();

        assert!(ensure_lfs_tracked(dir.path(), "*.bin").unwrap());

        let meta = std::fs::symlink_metadata(dir.path().join(".gitattributes")).unwrap();
        assert!(
            meta.file_type().is_file(),
            "engine .gitattributes must be a regular file"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".gitattributes")).unwrap(),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n"
        );
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "* filter=evil\n",
            "must not append through the planted symlink"
        );
    }

    #[test]
    fn test_merge_export_present_gitattributes_keeps_export_and_dest_engine_lfs() {
        let merged = merge_export_present_gitattributes(
            "* text=auto\n",
            Some("* text=auto\n*.bin filter=lfs diff=lfs merge=lfs -text\n"),
            None,
            false,
        );
        assert_eq!(
            merged,
            "* text=auto\n*.bin filter=lfs diff=lfs merge=lfs -text\n"
        );
    }

    #[test]
    fn test_merge_export_present_gitattributes_adds_marker_when_stripping_planted_filters() {
        let merged = merge_export_present_gitattributes(
            "* text=auto\n",
            Some("* filter=evil\n*.c filter=evil\n"),
            Some("*.bin filter=lfs diff=lfs merge=lfs -text\n"),
            true,
        );
        assert_eq!(
            merged,
            "* text=auto\n*.bin filter=lfs diff=lfs merge=lfs -text\n"
        );
    }

    #[test]
    fn test_merge_export_present_gitattributes_ignores_marker_without_planted_filters() {
        let merged = merge_export_present_gitattributes(
            "* text=auto\n",
            Some("* text=auto\n"),
            Some("*.bin filter=lfs diff=lfs merge=lfs -text\n"),
            false,
        );
        assert_eq!(merged, "* text=auto\n");
    }

    #[test]
    fn test_merge_export_present_gitattributes_treats_filter_lfsevil_as_planted() {
        let merged = merge_export_present_gitattributes(
            "* text=auto\n",
            Some("* filter=lfs\n*.evil filter=lfsevil\n* filter=evil\n"),
            Some("*.bin filter=lfs diff=lfs merge=lfs -text\n"),
            true,
        );
        assert_eq!(
            merged,
            "* text=auto\n*.bin filter=lfs diff=lfs merge=lfs -text\n"
        );
        assert!(
            !merged.contains("lfsevil"),
            "filter=lfsevil must not be treated as engine LFS: {merged}"
        );
        assert!(!merged.contains("filter=evil"), "{merged}");
        assert!(
            !merged.contains("* filter=lfs\n"),
            "destination-only bare filter=lfs must not survive: {merged}"
        );
    }

    #[test]
    fn test_merge_export_present_gitattributes_strips_dest_only_bare_filter_lfs() {
        let merged = merge_export_present_gitattributes(
            "* text=auto\n",
            Some("* filter=lfs\n"),
            Some("*.bin filter=lfs diff=lfs merge=lfs -text\n"),
            true,
        );
        assert_eq!(
            merged,
            "* text=auto\n*.bin filter=lfs diff=lfs merge=lfs -text\n"
        );
    }

    #[test]
    fn test_export_present_gitattributes_needs_strip_ignores_commented_filter() {
        assert!(!export_present_gitattributes_needs_strip(
            false,
            Some("# don't use filter=ident here\n* text=auto\n"),
            "* text=auto\n"
        ));
    }

    #[test]
    fn test_gitattributes_line_is_full_engine_lfs_requires_text_attribute_token() {
        assert!(export_present_gitattributes_needs_strip(
            false,
            Some("*-text filter=lfs diff=lfs merge=lfs\n"),
            "* text=auto\n"
        ));
        assert!(!export_present_gitattributes_needs_strip(
            false,
            Some("*.bin filter=lfs diff=lfs merge=lfs -text\n"),
            "* text=auto\n"
        ));
    }

    #[test]
    fn test_export_present_gitattributes_needs_strip_detects_dest_only_bare_filter_lfs() {
        assert!(export_present_gitattributes_needs_strip(
            false,
            Some("* filter=lfs\n"),
            "* text=auto\n"
        ));
        assert!(!export_present_gitattributes_needs_strip(
            false,
            Some("*.bin filter=lfs diff=lfs merge=lfs -text\n"),
            "* text=auto\n"
        ));
    }

    #[test]
    fn test_ensure_lfs_tracked_rejects_multiline_pattern() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let err = ensure_lfs_tracked(dir.path(), "*.bin\n* filter=evil").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(engine_gitattributes_body(dir.path()).unwrap().is_none());
        assert!(!dir.path().join(".gitattributes").exists());
    }

    #[test]
    fn test_resolve_lfs_pointer_rejects_smudge_passthrough() {
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(dir.path())
            .status()
            .expect("git init");
        let pointer = b"version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";
        let result = resolve_lfs_pointer(dir.path(), pointer, None);
        assert!(
            result.is_err(),
            "unresolved smudge passthrough must not count as success: {:?}",
            result
        );
    }

    #[test]
    fn test_local_lfs_object_path_layout() {
        let dir = tempfile::tempdir().unwrap();
        let oid = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
        let path = local_lfs_object_path(dir.path(), oid);
        assert!(path
            .ends_with("4d/7a/4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393"));
        assert!(!local_lfs_object_available(dir.path(), oid));
    }

    #[test]
    fn test_repo_lfs_ready_requires_local_filters() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        std::process::Command::new("git")
            .args(["init", repo.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(repo_lfs_ready(repo).is_err());
        install_lfs_hooks(repo).unwrap();
        let clean = repo_lfs_ready(repo).unwrap();
        assert!(clean.contains("git-lfs"), "{clean}");
    }

    #[test]
    fn test_canonical_lfs_pointer_accepts_only_the_exact_text() {
        let pointer = create_lfs_pointer(b"payload");
        let parsed = canonical_lfs_pointer(pointer.as_bytes()).unwrap();
        assert_eq!(parsed.size, 7);
        // Cut short, extended, or with an oid in another form: not a pointer.
        assert!(canonical_lfs_pointer(&pointer.as_bytes()[..pointer.len() - 1]).is_none());
        assert!(canonical_lfs_pointer(format!("{pointer}ext-0 x\n").as_bytes()).is_none());
        assert!(canonical_lfs_pointer(pointer.to_uppercase().as_bytes()).is_none());
        assert!(canonical_lfs_pointer(
            b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 1\n"
        )
        .is_none());
    }

    #[test]
    fn test_hydrate_verifies_the_local_object_and_refuses_an_oversized_pointer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        let payload = b"verified payload";
        let pointer = create_lfs_pointer(payload);
        let oid = parse_lfs_pointer(pointer.as_bytes()).unwrap().oid;
        let object = local_lfs_object_path(dir.path(), &oid);
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(&object, payload).unwrap();
        assert_eq!(
            hydrate_verified_lfs_pointer(dir.path(), pointer.as_bytes(), None, 1024).unwrap(),
            payload
        );
        assert_eq!(
            hydrate_verified_lfs_pointer(dir.path(), pointer.as_bytes(), None, 4),
            Err(LfsHydrateError::TooLarge { size: 16, max: 4 })
        );
        // A local copy with other bytes of the same length is not returned: it
        // is removed, and with no remote to ask the object is missing.
        std::fs::write(&object, b"tampered payload").unwrap();
        assert!(matches!(
            hydrate_verified_lfs_pointer(dir.path(), pointer.as_bytes(), None, 1024),
            Err(LfsHydrateError::Missing(_) | LfsHydrateError::Mismatch(_))
        ));
        assert!(!object.exists());
        assert!(matches!(
            hydrate_verified_lfs_pointer(dir.path(), b"not a pointer", None, 1024),
            Err(LfsHydrateError::Mismatch(_))
        ));
    }

    #[test]
    fn test_ensure_bridge_lfs_installs_filters_and_names_a_missing_git_lfs() {
        if !git_lfs_available_for_test("test_ensure_bridge_lfs") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success());
        // A PATH that holds nothing: `git lfs` is not a command there.
        let empty = tempfile::tempdir().unwrap();
        let git = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        std::os::unix::fs::symlink(git.trim(), empty.path().join("git")).unwrap();
        let refused = ensure_bridge_lfs(dir.path(), Some(empty.path().as_os_str())).unwrap_err();
        assert!(refused.contains("git lfs version"), "{refused}");
        assert!(repo_lfs_ready(dir.path()).is_err(), "nothing was installed");

        ensure_bridge_lfs(dir.path(), None).unwrap();
        assert!(repo_lfs_ready(dir.path()).unwrap().contains("git-lfs"));
        // A hook of another tool stops `git lfs install`; the filters still arrive.
        let other = tempfile::tempdir().unwrap();
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(other.path())
            .status()
            .unwrap()
            .success());
        std::fs::write(
            other.path().join(".git/hooks/pre-push"),
            "#!/bin/sh\nexit 0\n",
        )
        .unwrap();
        ensure_bridge_lfs(other.path(), None).unwrap();
        assert!(repo_lfs_ready(other.path()).is_ok());
        assert_eq!(
            std::fs::read_to_string(other.path().join(".git/hooks/pre-push")).unwrap(),
            "#!/bin/sh\nexit 0\n"
        );
    }

    #[test]
    fn test_git_lfs_decides_which_forms_are_pointers() {
        if !git_lfs_available_for_test("test_git_lfs_decides_which_forms_are_pointers") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let oid = "a".repeat(64);
        let v1 = "version https://git-lfs.github.com/spec/v1";
        let reads =
            |text: &str| git_lfs_reads_as_pointer(dir.path(), text.as_bytes(), None).unwrap();
        // The form Git LFS writes, and forms it accepts that this crate does
        // not treat as pointers.
        let canonical = format!("{v1}\noid sha256:{oid}\nsize 12\n");
        assert!(reads(&canonical));
        assert!(canonical_lfs_pointer(canonical.as_bytes()).is_some());
        let mut padded = canonical.clone();
        padded.push_str(&"\n".repeat(3000));
        for accepted in [
            format!("version https://hawser.github.com/spec/v1\noid sha256:{oid}\nsize 12\n"),
            format!("version http://git-media.io/v/2\noid sha256:{oid}\nsize 12\n"),
            format!("{v1}\noid sha256:{oid}\nsize 12"),
            format!("{v1}\r\noid sha256:{oid}\r\nsize 12\r\n"),
            format!("{v1}\noid sha256:{oid}\nsize 12\n\n"),
            format!("\n{v1}\noid sha256:{oid}\nsize 12\n"),
            format!("{v1}\noid sha256:{oid}\nsize 012\n"),
            format!("{v1}\next-0-other sha256:{oid}\noid sha256:{oid}\nsize 12\n"),
            padded,
        ] {
            assert!(
                reads(&accepted),
                "Git LFS reads this as a pointer: {accepted:?}"
            );
            assert!(may_be_lfs_pointer(accepted.as_bytes()));
            assert!(
                canonical_lfs_pointer(accepted.as_bytes()).is_none(),
                "{accepted:?}"
            );
        }
        // Text Git LFS passes through unchanged.
        for refused in [
            format!("{v1}\noid sha256:abc\nsize 1\n"),
            format!("{v1}\noid sha256:{oid}\n"),
            format!("{v1}\noid sha256:{oid}\nsize 12\nother line\n"),
            "install git-lfs to read this file\n".to_string(),
            "plain text\n".to_string(),
            String::new(),
        ] {
            assert!(!reads(&refused), "{refused:?}");
        }
        assert!(may_be_lfs_pointer(b"install git-lfs to read this file\n"));
        assert!(!may_be_lfs_pointer(b"plain text\n"));
        assert!(!may_be_lfs_pointer(b""));
        // Only the bytes Git LFS reads decide.
        let mut late = vec![b'x'; 2000];
        late.extend_from_slice(b"git-lfs");
        assert!(!may_be_lfs_pointer(&late));
        assert!(begins_like_lfs_pointer(canonical.as_bytes()));
        assert!(begins_like_lfs_pointer(
            b"version https://hawser.github.com/spec/v1\noid"
        ));
        assert!(!begins_like_lfs_pointer(
            b"\nversion https://git-lfs.github.com/spec/v1\n"
        ));
    }

    fn lfs_test_git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn test_ensure_bridge_lfs_writes_no_hooks_also_into_a_shared_hooks_directory() {
        if !git_lfs_available_for_test("test_ensure_bridge_lfs_writes_no_hooks") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        lfs_test_git(dir.path(), &["init", "--quiet"]);
        ensure_bridge_lfs(dir.path(), None).unwrap();
        assert!(repo_lfs_ready(dir.path()).is_ok());
        for hook in ["pre-push", "post-checkout", "post-commit", "post-merge"] {
            assert!(!dir.path().join(".git/hooks").join(hook).exists(), "{hook}");
        }
        let shared = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        lfs_test_git(other.path(), &["init", "--quiet"]);
        lfs_test_git(
            other.path(),
            &["config", "core.hooksPath", shared.path().to_str().unwrap()],
        );
        ensure_bridge_lfs(other.path(), None).unwrap();
        assert!(repo_lfs_ready(other.path()).is_ok());
        assert_eq!(std::fs::read_dir(shared.path()).unwrap().count(), 0);
    }

    /// A reset with [`NO_LFS_SMUDGE_GIT_OPTIONS`] writes each blob's own bytes
    /// whatever Git LFS would make of it and although no object exists, and
    /// `git status` stays clean.
    #[test]
    fn test_a_reset_without_the_lfs_filter_writes_blob_bytes_and_stays_clean() {
        if !git_lfs_available_for_test("test_a_reset_without_the_lfs_filter") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        lfs_test_git(repo, &["init", "--quiet"]);
        std::fs::write(repo.join(".gitattributes"), "*.bin filter=lfs -text\n").unwrap();
        lfs_test_git(repo, &["add", "."]);
        lfs_test_git(repo, &["commit", "--quiet", "-m", "rule"]);
        let oid = "b".repeat(64);
        let forms = [
            (
                "canonical.bin",
                format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 3221225472\n"),
            ),
            (
                "hawser.bin",
                format!("version https://hawser.github.com/spec/v1\noid sha256:{oid}\nsize 12\n"),
            ),
            (
                "crlf.bin",
                format!("version https://git-lfs.github.com/spec/v1\r\noid sha256:{oid}\r\nsize 12\r\n"),
            ),
            (
                "nonl.bin",
                format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 12"),
            ),
        ];
        for (name, text) in &forms {
            std::fs::write(repo.join(name), text).unwrap();
        }
        // Stored as they are: no filter yet.
        lfs_test_git(repo, &["add", "."]);
        lfs_test_git(repo, &["commit", "--quiet", "-m", "pointers"]);
        let tip = lfs_test_git(repo, &["rev-parse", "HEAD"]);
        lfs_test_git(repo, &["reset", "--quiet", "--hard", "HEAD~1"]);
        ensure_bridge_lfs(repo, None).unwrap();

        // With the filter on, the reset fails: no object can be had.
        let smudging = Command::new("git")
            .args(["reset", "--hard", tip.trim()])
            .current_dir(repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            !smudging.status.success(),
            "the fixture needs a failing smudge"
        );
        lfs_test_git(repo, &["reset", "--quiet", "--hard", "HEAD"]);
        lfs_test_git(repo, &["clean", "--quiet", "-fd"]);

        let args = git_args_without_lfs_smudge(&["reset", "--quiet", "--hard", tip.trim()]);
        lfs_test_git(repo, &args);
        for (name, text) in &forms {
            assert_eq!(
                &std::fs::read_to_string(repo.join(name)).unwrap(),
                text,
                "{name}"
            );
        }
        assert_eq!(lfs_test_git(repo, &["status", "--porcelain"]), "");
        // Also when Git compares the files' content again.
        for (name, text) in &forms {
            std::fs::write(repo.join(name), text).unwrap();
        }
        assert_eq!(lfs_test_git(repo, &["status", "--porcelain"]), "");
    }

    #[cfg(unix)]
    #[test]
    fn test_stored_bytes_status_compares_bytes_and_the_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        if !git_lfs_available_for_test("test_stored_bytes_status") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        lfs_test_git(repo, &["init", "--quiet"]);
        std::fs::write(repo.join("whole.bin"), b"stored whole\n").unwrap();
        std::fs::write(repo.join("plain.txt"), b"plain\n").unwrap();
        lfs_test_git(repo, &["add", "."]);
        lfs_test_git(repo, &["commit", "--quiet", "-m", "files"]);
        ensure_bridge_lfs(repo, None).unwrap();
        std::fs::write(repo.join(".gitattributes"), "*.bin filter=lfs -text\n").unwrap();
        lfs_test_git(repo, &["add", ".gitattributes"]);
        lfs_test_git(repo, &["commit", "--quiet", "-m", "rule"]);
        // Written again so that Git compares it: the clean filter makes a
        // pointer of it, which is not the blob.
        std::fs::write(repo.join("whole.bin"), b"stored whole\n").unwrap();
        let status = || {
            Command::new("git")
                .args(["status", "--porcelain", "-z", "--untracked-files=all"])
                .current_dir(repo)
                .output()
                .unwrap()
                .stdout
        };
        assert_eq!(status(), b" M whole.bin\0");
        assert!(status_is_only_stored_bytes(repo, &status()));
        // The same bytes with another executable bit are a change.
        std::fs::set_permissions(
            repo.join("whole.bin"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(status(), b" M whole.bin\0");
        assert!(!status_is_only_stored_bytes(repo, &status()));
        std::fs::set_permissions(
            repo.join("whole.bin"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(status_is_only_stored_bytes(repo, &status()));
        // Other bytes, or any other entry, are local work.
        std::fs::write(repo.join("whole.bin"), b"stored whale\n").unwrap();
        assert!(!status_is_only_stored_bytes(repo, &status()));
        std::fs::write(repo.join("whole.bin"), b"stored whole\n").unwrap();
        std::fs::write(repo.join("plain.txt"), b"edited\n").unwrap();
        assert!(!status_is_only_stored_bytes(repo, &status()));
        assert!(!status_is_only_stored_bytes(repo, b""));
    }

    /// A line-ending rule over a file stored with other line endings: Git
    /// reports the untouched file as modified, and only its bytes decide.
    #[test]
    fn test_stored_bytes_status_under_a_line_ending_rule() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        lfs_test_git(repo, &["init", "--quiet"]);
        lfs_test_git(repo, &["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("windows.txt"), b"one\r\ntwo\r\n").unwrap();
        std::fs::write(repo.join("unix.txt"), b"one\ntwo\n").unwrap();
        lfs_test_git(repo, &["add", "."]);
        lfs_test_git(repo, &["commit", "--quiet", "-m", "files"]);
        std::fs::write(repo.join(".gitattributes"), "*.txt text eol=lf\n").unwrap();
        lfs_test_git(repo, &["add", ".gitattributes"]);
        lfs_test_git(repo, &["commit", "--quiet", "-m", "rule"]);
        let status = || {
            Command::new("git")
                .args(["status", "--porcelain", "-z", "--untracked-files=all"])
                .current_dir(repo)
                .output()
                .unwrap()
                .stdout
        };
        // Written again so that Git compares the content whatever its stat
        // cache held: staged under the rule the file would lose its CRs.
        std::fs::write(repo.join("windows.txt"), b"one\r\ntwo\r\n").unwrap();
        assert_eq!(status(), b" M windows.txt\0");
        assert!(status_is_only_stored_bytes(repo, &status()));
        // The form the rule asks for is not what is committed: a change.
        std::fs::write(repo.join("windows.txt"), b"one\ntwo\n").unwrap();
        assert_eq!(status(), b" M windows.txt\0");
        assert!(!status_is_only_stored_bytes(repo, &status()));
        // An edit that keeps the length is a change too.
        std::fs::write(repo.join("windows.txt"), b"one\r\ntwa\r\n").unwrap();
        assert_eq!(status(), b" M windows.txt\0");
        assert!(!status_is_only_stored_bytes(repo, &status()));
        std::fs::write(repo.join("windows.txt"), b"one\r\ntwo\r\n").unwrap();
        assert!(status_is_only_stored_bytes(repo, &status()));
        // Another file really edited, a staged change, an untracked file, a
        // deletion: each is local work beside the untouched file.
        std::fs::write(repo.join("unix.txt"), b"one\nedited\n").unwrap();
        assert!(!status_is_only_stored_bytes(repo, &status()));
        lfs_test_git(repo, &["add", "unix.txt"]);
        assert!(!status_is_only_stored_bytes(repo, &status()));
        lfs_test_git(repo, &["reset", "--quiet", "--hard", "HEAD"]);
        std::fs::write(repo.join("stray.txt"), b"stray\n").unwrap();
        assert!(!status_is_only_stored_bytes(repo, &status()));
        std::fs::remove_file(repo.join("stray.txt")).unwrap();
        std::fs::remove_file(repo.join("unix.txt")).unwrap();
        assert!(!status_is_only_stored_bytes(repo, &status()));
    }

    #[test]
    fn test_preflight_check() {
        // This test depends on the host environment. If git-lfs is
        // installed, it should pass. We only verify the function doesn't
        // panic.
        let result = preflight_check();
        // Either Ok or Err — both are acceptable in CI.
        match &result {
            Ok(v) => assert!(v.contains("git-lfs"), "version: {}", v),
            Err(e) => assert!(!e.is_empty(), "error should be descriptive: {}", e),
        }
    }
}
