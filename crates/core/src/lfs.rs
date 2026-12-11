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

fn smudge_lfs_pointer(repo_root: &Path, pointer_content: &[u8]) -> Result<Vec<u8>, String> {
    let mut command = Command::new("git");
    command
        .args(["lfs", "smudge"])
        .current_dir(repo_root)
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
/// Returns `Ok(content_bytes)` on success, `Err(message)` on failure.
pub fn resolve_lfs_pointer(repo_root: &Path, pointer_content: &[u8]) -> Result<Vec<u8>, String> {
    let pointer = parse_lfs_pointer(pointer_content)
        .ok_or_else(|| "content is not a valid LFS pointer".to_string())?;

    if local_lfs_object_available(repo_root, &pointer.oid) {
        return read_local_lfs_object(repo_root, &pointer.oid);
    }

    let smudged = smudge_lfs_pointer(repo_root, pointer_content)?;

    if smudged == pointer_content && !local_lfs_object_available(repo_root, &pointer.oid) {
        return Err(
            "git lfs smudge could not resolve LFS object (pointer unchanged and object missing)"
                .to_string(),
        );
    }

    Ok(smudged)
}

/// Whether this clone uses Git LFS: its own configuration carries the LFS
/// filter, or it already stores LFS objects.
pub fn clone_uses_lfs(repo_root: &Path) -> bool {
    let Ok(repository) = git2::Repository::open(repo_root) else {
        return false;
    };
    // A linked worktree keeps LFS objects in the common directory, which its
    // own Git directory names in a `commondir` file.
    let git_dir = repository.path();
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .map(|relative| git_dir.join(relative.trim()))
        .unwrap_or_else(|_| git_dir.to_path_buf());
    if common.join("lfs/objects").is_dir() {
        return true;
    }
    repository
        .config()
        .and_then(|config| config.open_level(git2::ConfigLevel::Local))
        .is_ok_and(|local| {
            ["filter.lfs.process", "filter.lfs.clean"]
                .iter()
                .any(|key| local.get_entry(key).is_ok())
        })
}

/// Builds the command that uploads the LFS objects reachable from `target` (a
/// branch or commit) to `remote`, or `None` for a clone that does not use LFS.
///
/// `git lfs install` leaves this upload to a pre-push hook. Git skips a hook it
/// cannot execute, for example on a data directory mounted `noexec`, and the
/// push then succeeds without its objects. Every publication therefore runs
/// this upload itself, before the Git push, and treats its failure as a failed
/// publication. The caller applies its own credentials, timeout and
/// cancellation.
pub fn lfs_upload_command(repo_root: &Path, remote: &str, target: &str) -> Option<Command> {
    if !clone_uses_lfs(repo_root) {
        return None;
    }
    let mut command = Command::new("git");
    command
        .args(["lfs", "push", remote, target])
        .current_dir(repo_root);
    Some(command)
}

/// Runs [`lfs_upload_command`] to completion with the given HTTP token.
pub fn upload_lfs_objects(
    repo_root: &Path,
    remote: &str,
    target: &str,
    token: Option<&str>,
) -> Result<(), String> {
    let Some(mut command) = lfs_upload_command(repo_root, remote, target) else {
        return Ok(());
    };
    crate::git::subprocess_auth::apply_git_http_auth_optional(&mut command, token);
    let output = command
        .output()
        .map_err(|error| format!("failed to run git lfs push: {error}"))?;
    if output.status.success() {
        info!(path = %repo_root.display(), remote, target, "LFS objects uploaded before push");
        return Ok(());
    }
    Err(format!(
        "Git LFS upload failed (exit {:?}): {}",
        output.status.code(),
        crate::errors::redact_vcs_error_detail(String::from_utf8_lossy(&output.stderr).trim())
    ))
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
        let result = resolve_lfs_pointer(dir.path(), pointer);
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

    fn upload_git(workdir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(workdir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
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
    }

    /// A clone with one committed LFS object and a bare `origin`, with the
    /// pre-push hook removed: what Git sees when it cannot execute the hook.
    fn clone_without_runnable_hook(root: &Path) -> (PathBuf, PathBuf, String) {
        use sha2::{Digest, Sha256};
        let bare = root.join("origin.git");
        let work = root.join("work");
        upload_git(root, &["init", "--bare", bare.to_str().unwrap()]);
        upload_git(root, &["init", "-b", "main", work.to_str().unwrap()]);
        install_lfs_hooks(&work).unwrap();
        upload_git(&work, &["lfs", "track", "*.bin"]);
        let bytes: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(work.join("asset.bin"), &bytes).unwrap();
        upload_git(&work, &["add", "-A"]);
        upload_git(&work, &["commit", "-m", "asset"]);
        let url = format!("file://{}", bare.display());
        upload_git(&work, &["remote", "add", "origin", &url]);
        std::fs::remove_file(work.join(".git/hooks/pre-push")).unwrap();
        (work, bare, hex::encode(Sha256::digest(&bytes)))
    }

    fn remote_has_object(bare: &Path, oid: &str) -> bool {
        bare.join("lfs/objects")
            .join(&oid[0..2])
            .join(&oid[2..4])
            .join(oid)
            .is_file()
    }

    #[test]
    fn push_without_a_runnable_hook_leaves_the_remote_without_objects() {
        // The defect the explicit upload exists for: Git reports success.
        let dir = tempfile::tempdir().unwrap();
        let (work, bare, oid) = clone_without_runnable_hook(dir.path());
        upload_git(&work, &["push", "origin", "main"]);
        assert!(!remote_has_object(&bare, &oid));
    }

    #[test]
    fn explicit_upload_delivers_objects_without_the_hook() {
        let dir = tempfile::tempdir().unwrap();
        let (work, bare, oid) = clone_without_runnable_hook(dir.path());
        assert!(clone_uses_lfs(&work));
        upload_lfs_objects(&work, "origin", "main", None).unwrap();
        assert!(remote_has_object(&bare, &oid));
        // A commit id is accepted as well as a branch.
        let head = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&work)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        upload_lfs_objects(&work, "origin", head.trim(), None).unwrap();
    }

    #[test]
    fn explicit_upload_is_skipped_for_a_clone_without_lfs() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("plain");
        upload_git(dir.path(), &["init", "-b", "main", work.to_str().unwrap()]);
        assert!(!clone_uses_lfs(&work));
        assert!(lfs_upload_command(&work, "origin", "main").is_none());
        // No remote exists, so anything but a skip would fail.
        upload_lfs_objects(&work, "origin", "main", None).unwrap();
    }

    #[test]
    fn explicit_upload_failure_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (work, bare, oid) = clone_without_runnable_hook(dir.path());
        std::fs::remove_dir_all(&bare).unwrap();
        let error = upload_lfs_objects(&work, "origin", "main", None).unwrap_err();
        assert!(error.starts_with("Git LFS upload failed"), "{error}");
        assert!(!remote_has_object(&bare, &oid));
    }

    #[test]
    fn git_client_push_uploads_objects_without_the_hook() {
        let dir = tempfile::tempdir().unwrap();
        let (work, bare, oid) = clone_without_runnable_hook(dir.path());
        let client = crate::git::GitClient::new(&work).unwrap();
        client.push("origin", "main").unwrap();
        assert!(remote_has_object(&bare, &oid));
        let pushed = git2::Repository::open_bare(&bare)
            .unwrap()
            .refname_to_id("refs/heads/main")
            .unwrap();
        assert_eq!(pushed.to_string(), client.get_head_sha().unwrap());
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
